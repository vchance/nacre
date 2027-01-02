//! The host tool: makes, inspects, checks and exports a pool in a file or on
//! a block device node (`docs/filesystem.md` 23.2). Everything but `mkfs`
//! and `rollback --allow-rollback` opens the pool read-only.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nacre_fs::device::{BLOCK, BlockDevice, FileDevice};
use nacre_fs::format::Label;
use nacre_fs::{Durability, Error, ExportSink, FormatOptions, Fs, Handle, Kind, Moving, OpenOptions, Retention, Stamp};

const USAGE: &str = "usage: nacre-fs <command> <image> [arguments]

  mkfs <image> <MiB> [name]    make a new pool in a new file
  info <image>                 the pool, its space and its commits
                               (a copy of a whole stick, made by `dd`, is read at
                               its Pearl partition, by the commands that only read)
  boots <image>                each commit's boot identifier and note
  check <image>                verify every invariant of the format
  scrub <image>                read and hash every block in use
  ls <image> [path] [@commit]  list a directory, now or at a commit
  cat <image> <path> [@commit] a file's bytes to standard output
  put <image> <path> <file>    a new file in the pool holding the host file's
                               bytes; folders of the path are made. The pool
                               must pass `check`, and the image must not be in
                               use. It does not look for a second label, as
                               the others do
  export <image> <directory> [@commit]   copy the tree out to a directory
  tar <image> <file.tar> [@commit]       copy the tree out to a tar archive
  rollback <image> [--allow-rollback]    when the newest root does not read:
                               say which older root does and, with the flag,
                               give up the newer ones so that the pool opens
                               for writing again. The image must not be in use
  join <image> <new> --erase   make the file <new> a part of the pool, which then
                               has its space too. All that <new> holds is lost,
                               and from then on the pool needs both
  separate <image> <part> [--give-up]    move all that <part>, one of the pool's
                               files, holds to the others, and take it out. It can
                               be stopped and started again at any time. What does
                               not read is listed, and with the flag given up
  stay <image>                 end a separation that has begun: the part stays
  parts <image>                the parts of the pool
  mkstick <target> --boot-file F [flags]   make a stick: a GPT, a boot partition
                               and a Pearl partition. A disk is named and listed
                               first and erased only after a typed line; one
                               with an EFI partition is refused. `mkstick --help`
                               lists the flags

Of a pool of several parts <image> is one, and each other follows, anywhere after
it, as `--with <image>`.

The format is experimental: a pool made today may not open tomorrow.";

fn fail<T>(what: impl std::fmt::Display) -> Result<T, String> {
    Err(what.to_string())
}

/// Opens a pool whose parts are in the files `image` and `with`.
fn open_parts(image: &str, with: &[String], options: OpenOptions) -> Result<Fs<FileDevice>, String> {
    let mut devices = Vec::new();
    for name in core::iter::once(image).chain(with.iter().map(String::as_str)) {
        devices.push(FileDevice::open(Path::new(name), options.read_only).map_err(|e| format!("{name}: {e}"))?);
    }
    Fs::open_parts(devices, options).map_err(|e| refused(image, e))
}

/// Why a pool did not open, in words where the error alone does not help.
fn refused(image: &str, error: Error) -> String {
    match error {
        Error::MissingPart(id) => format!("{image}: the pool has a part that is not here, {}: give it with `--with`", hex(&id)),
        error => format!("{image}: {error}"),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 16 bytes that differ each time: nothing here is secret.
fn identifier(of: &str) -> [u8; 16] {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let seed = [&nanos.to_le_bytes()[..], of.as_bytes(), &std::process::id().to_le_bytes()].concat();
    let mut out = [0u8; 16];
    out.copy_from_slice(&nacre_fs::blake3::hash(&seed)[..16]);
    out
}

fn print_parts(fs: &Fs<FileDevice>) {
    for part in fs.parts() {
        println!("part {}: {} blocks for data, {:?}", hex(&part.id), part.blocks, part.state);
    }
    for id in fs.aside() {
        println!("{}: has a label of this pool and is no part of it", hex(&id));
    }
}

fn open_read(image: &str, with: &[String]) -> Result<Fs<FileDevice>, String> {
    if !with.is_empty() {
        return open_parts(image, with, OpenOptions { read_only: true, ..OpenOptions::default() });
    }
    // A copy of a whole stick (`dd`): its Pearl partition is the pool.
    if let Ok(file) = std::fs::File::open(image)
        && let Some((first, bytes)) = nacre_fs::stick::pearl_partition(&file)
    {
        eprintln!("{image}: a disk: its Pearl partition is read ({bytes} bytes from byte {first})");
        let device = FileDevice::window(file, first, bytes / nacre_fs::device::BLOCK as u64, true);
        return open_searching(image, device, OpenOptions { read_only: true, ..OpenOptions::default() });
    }
    let device = FileDevice::open(Path::new(image), true).map_err(|e| format!("{image}: {e}"))?;
    open_searching(image, device, OpenOptions { read_only: true, ..OpenOptions::default() })
}

/// Opens with the search for a second label, saying when there is one: it can
/// read the whole drive.
fn open_searching(image: &str, mut device: FileDevice, options: OpenOptions) -> Result<Fs<FileDevice>, String> {
    let blocks = device.info().blocks;
    let mut block = vec![0; BLOCK];
    // As the library decides: neither place holds a label.
    let search = blocks > 0
        && [0, blocks - 1].iter().all(|&at| {
            device.read(at, &mut block).map_or(true, |()| matches!(Label::decode(&block), Err(Error::NotFormatted)))
        });
    if search {
        eprintln!("{image}: no label at its start or end; looking for the second copy of a smaller pool's, which can take long");
    }
    let fs = Fs::open(device, OpenOptions { search_for_label: true, ..options }).map_err(|e| refused(image, e))?;
    if search {
        let found = fs.info().blocks;
        eprintln!("{image}: label found in block {}: a pool of {found} blocks on a device of {blocks}", found - 1);
    }
    Ok(fs)
}

/// Says so when the pool is open at an older root than its newest.
fn warn_older_root(fs: &Fs<FileDevice>) -> bool {
    let info = fs.info();
    if let Some(newest) = info.rolled_back_from {
        println!(
            "WARNING: root {newest} is the newest and its trees do not read; this is root {}, an older state. \
             The pool opens read-only until `rollback --allow-rollback` gives up the newer roots.",
            info.sequence
        );
    }
    if let Some(why) = info.unsure {
        println!(
            "WARNING: the root records do not say for sure which is the last ({why:?}); this is root {}, the newest that reads. \
             The pool opens read-only.",
            info.sequence
        );
    }
    if let Some(id) = info.missing_part {
        println!(
            "WARNING: the newest root needs a part that is not here, {}; this is root {}, from before that part joined. \
             The pool opens read-only.",
            hex(&id),
            info.sequence
        );
    }
    info.rolled_back_from.is_some() || info.unsure.is_some() || info.missing_part.is_some()
}

/// The root now, or at `@commit` if the arguments have one.
fn start(fs: &mut Fs<FileDevice>, arguments: &[String]) -> Result<Handle, String> {
    let root = fs.root();
    match arguments.iter().find_map(|a| a.strip_prefix('@')) {
        None => Ok(root),
        Some(text) => {
            let sequence: u64 = text.parse().map_err(|_| format!("@{text}: not a commit number"))?;
            fs.open_at(&root, sequence).map_err(|e| format!("commit {sequence}: {e}"))
        }
    }
}

/// A new file at `path` holding `bytes`: an existing one is not replaced.
fn put(fs: &mut Fs<FileDevice>, path: &str, bytes: &[u8]) -> Result<(), Error> {
    let mut names: Vec<&str> = path.split('/').filter(|name| !name.is_empty()).collect();
    let name = names.pop().ok_or(Error::InvalidArgument)?;
    let mut txn = fs.begin();
    let mut dir = fs.root();
    for folder in names {
        dir = match fs.lookup(Some(&mut txn), &dir, folder) {
            Err(Error::NotFound) => fs.create_dir(&mut txn, &dir, folder)?,
            found => found?,
        };
    }
    let file = fs.create_file(&mut txn, &dir, name)?;
    fs.write(&mut txn, &file, 0, bytes)?;
    fs.commit(txn, Durability::Durable)?;
    Ok(())
}

fn now() -> Stamp {
    let wall = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    Stamp {
        boot: [0; 16],
        monotonic: 0,
        wall: Some(wall),
    }
}

/// Writes the tree into a directory of the host.
struct ToDirectory {
    base: PathBuf,
    file: Option<std::fs::File>,
    failed: Vec<String>,
}

impl ToDirectory {
    fn note<T>(&mut self, path: &str, result: std::io::Result<T>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                self.failed.push(format!("{path}: {error}"));
                None
            }
        }
    }
}

impl ExportSink for ToDirectory {
    fn dir(&mut self, path: &str) {
        let result = std::fs::create_dir_all(self.base.join(path));
        self.note(path, result);
    }
    fn file(&mut self, path: &str, _: u64) {
        let result = std::fs::File::create(self.base.join(path));
        self.file = self.note(path, result);
    }
    fn data(&mut self, bytes: &[u8]) {
        if let Some(file) = &mut self.file {
            if let Err(error) = file.write_all(bytes) {
                self.failed.push(error.to_string());
                self.file = None;
            }
        }
    }
    fn end(&mut self) {
        self.file = None;
    }
    fn attr(&mut self, _: &str, _: &str, _: &[u8]) {}
    fn error(&mut self, path: &str, error: Error) {
        self.failed.push(format!("{path}: {error}"));
    }
}

/// Writes the tree as a ustar archive. A file that cannot be read in full is
/// padded with zeros to its size and reported.
struct ToTar<W: Write> {
    out: W,
    /// Bytes of the file being written that are still to come.
    left: u64,
    /// Zeros that bring it to a whole record.
    pad: u64,
    failed: Vec<String>,
}

impl<W: Write> ToTar<W> {
    fn header(&mut self, path: &str, size: u64, kind: u8) {
        let mut name = path.to_string();
        if kind == b'5' {
            name.push('/');
        }
        let mut block = [0u8; 512];
        let bytes = name.as_bytes();
        // ustar: 100 bytes of name, 155 of prefix, split at a '/'.
        let split = if bytes.len() <= 100 {
            Some(0)
        } else {
            (1..bytes.len()).find(|&i| bytes[i] == b'/' && i <= 155 && bytes.len() - i - 1 <= 100).map(|i| i + 1)
        };
        let Some(split) = split else {
            self.failed.push(format!("{path}: the name is too long for a tar archive"));
            self.left = 0;
            return;
        };
        block[..bytes.len() - split].copy_from_slice(&bytes[split..]);
        if split > 0 {
            block[345..345 + split - 1].copy_from_slice(&bytes[..split - 1]);
        }
        let mut field = |at: usize, width: usize, value: u64| {
            let text = format!("{value:0width$o}", width = width - 1);
            block[at..at + width - 1].copy_from_slice(&text.as_bytes()[text.len() - (width - 1)..]);
        };
        field(100, 8, if kind == b'5' { 0o755 } else { 0o644 });
        field(108, 8, 0);
        field(116, 8, 0);
        field(124, 12, size);
        field(136, 12, 0);
        block[148..156].fill(b' ');
        block[156] = kind;
        block[257..263].copy_from_slice(b"ustar\0");
        block[263..265].copy_from_slice(b"00");
        let sum: u32 = block.iter().map(|&b| u32::from(b)).sum();
        block[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        self.write(&block);
        self.left = size;
    }

    fn write(&mut self, bytes: &[u8]) {
        if let Err(error) = self.out.write_all(bytes) {
            self.failed.push(error.to_string());
        }
    }
}

impl<W: Write> ExportSink for ToTar<W> {
    fn dir(&mut self, path: &str) {
        if !path.is_empty() {
            self.header(path, 0, b'5');
            self.left = 0;
        }
    }
    fn file(&mut self, path: &str, size: u64) {
        if size >= 1 << 33 {
            self.failed.push(format!("{path}: too large for a ustar archive"));
            self.left = 0;
            return;
        }
        self.header(path, size, b'0');
        if self.left == size {
            self.pad = (512 - size % 512) % 512;
        }
    }
    fn data(&mut self, bytes: &[u8]) {
        let take = (bytes.len() as u64).min(self.left) as usize;
        self.write(&bytes[..take]);
        self.left -= take as u64;
    }
    fn end(&mut self) {
        // What could not be read, as zeros; then to a whole record.
        let zeros = [0u8; 512];
        self.left += core::mem::take(&mut self.pad);
        while self.left > 0 {
            let take = self.left.min(512) as usize;
            self.write(&zeros[..take]);
            self.left -= take as u64;
        }
    }
    fn attr(&mut self, _: &str, _: &str, _: &[u8]) {}
    fn error(&mut self, path: &str, error: Error) {
        self.failed.push(format!("{path}: {error}"));
    }
}

fn run(arguments: &[String]) -> Result<bool, String> {
    let [command, image, rest @ ..] = arguments else {
        return fail(USAGE);
    };
    if command == "mkstick" {
        if image == "--help" {
            println!("{}", nacre_fs::stick::USAGE);
            return Ok(true);
        }
        return nacre_fs::stick::command(image, rest);
    }
    // The pool's other parts, and what is left.
    let (mut with, mut others) = (Vec::new(), Vec::new());
    let mut words = rest.iter();
    while let Some(word) = words.next() {
        if word == "--with" {
            with.push(words.next().ok_or(USAGE)?.clone());
        } else {
            others.push(word.clone());
        }
    }
    let rest = &others[..];
    let open = |image: &str| open_read(image, &with);
    let plain: Vec<&String> = rest.iter().filter(|a| !a.starts_with('@') && !a.starts_with("--")).collect();
    let known = |flag: &str| matches!((command.as_str(), flag), ("rollback", "--allow-rollback") | ("join", "--erase") | ("separate", "--give-up"));
    if let Some(flag) = rest.iter().find(|a| a.starts_with("--") && !known(a)) {
        return fail(format!("{flag}: not a flag of {command}\n\n{USAGE}"));
    }
    match command.as_str() {
        "mkfs" => {
            let megabytes: u64 = match plain.first().map(|s| s.parse()) {
                Some(Ok(n)) => n,
                _ => return fail(USAGE),
            };
            if Path::new(image).exists() {
                return fail(format!("{image}: exists; mkfs does not write over anything"));
            }
            let device = FileDevice::create(Path::new(image), megabytes * 256).map_err(|e| format!("{image}: {e}"))?;
            let options = FormatOptions {
                pool: identifier(image),
                name: plain.get(1).map_or_else(|| "nacre".to_string(), |s| s.to_string()),
                retention: Retention::DEFAULT,
                stamp: now(),
            };
            let fs = Fs::format(device, options).map_err(|e| format!("{image}: {e}"))?;
            let info = fs.info();
            println!("{image}: a pool of {} blocks, {} for data. EXPERIMENTAL format.", info.blocks, info.data_blocks);
            Ok(true)
        }
        "info" => {
            let mut fs = open(image)?;
            warn_older_root(&fs);
            let info = fs.info();
            let usage = fs.usage().map_err(|e| e.to_string())?;
            println!("pool {}{}", hex(&info.pool), if info.experimental { " (EXPERIMENTAL format)" } else { "" });
            if fs.parts().len() > 1 || !fs.aside().is_empty() {
                print_parts(&fs);
            }
            println!("root {} of boot {}; {} blocks of 4096 bytes, {} for data", info.sequence, info.epoch, info.blocks, info.data_blocks);
            println!(
                "free {} blocks, {} waiting to be reused, {} kept in reserve; the head holds {}, history {} ({} of it pinned)",
                info.free_blocks, info.waiting_blocks, info.reserve_blocks, usage.head_blocks, usage.history_blocks, usage.pinned_blocks
            );
            let pins = fs.pins().map_err(|e| e.to_string())?;
            for commit in fs.commits().map_err(|e| e.to_string())? {
                let names: Vec<&str> = pins.iter().filter(|p| p.1 == commit.sequence).map(|p| p.0.as_str()).collect();
                println!(
                    "commit {:>6}  time {:>12}  {}{}",
                    commit.sequence,
                    commit.stamp.wall.map_or_else(|| "-".to_string(), |w| w.to_string()),
                    commit.note,
                    if names.is_empty() { String::new() } else { format!("  pinned: {}", names.join(", ")) }
                );
            }
            Ok(true)
        }
        "boots" => {
            let mut fs = open(image)?;
            for commit in fs.commits().map_err(|e| e.to_string())? {
                println!("commit {} boot {} note {}", commit.sequence, hex(&commit.stamp.boot), commit.note.escape_debug());
            }
            Ok(true)
        }
        "separate" => {
            let [leaves] = plain[..] else { return fail(USAGE) };
            let mut block = vec![0; BLOCK];
            let mut device = FileDevice::open(Path::new(leaves), true).map_err(|e| format!("{leaves}: {e}"))?;
            let last = device.info().blocks.saturating_sub(1);
            let label = [0, last].into_iter().find_map(|at| device.read(at, &mut block).ok().and_then(|()| Label::decode(&block).ok()));
            let id = label.ok_or(format!("{leaves}: is no part of a pool"))?.part;
            let mut fs = open_parts(image, &with, OpenOptions::default())?;
            fs.set_time(now());
            if fs.separation().is_none_or(|separation| separation.part != id) {
                let report = fs.check().map_err(|e| e.to_string())?;
                if !report.ok() {
                    return fail(format!("{image}: the pool does not pass `check`; nothing was written"));
                }
                if let Ok(room) = fs.room_to_separate(&id) {
                    println!(
                        "{leaves}: {} blocks to move, and {} left for others meanwhile: if those are filled, old versions go sooner",
                        room.holds, room.for_programs
                    );
                }
                fs.separate(&id).map_err(|e| match e {
                    Error::NotFound => format!("{leaves}: is no part of this pool"),
                    Error::NotSeparated(why) => format!("{leaves}: {why}. Nothing was changed"),
                    Error::RoomMissing(blocks) => {
                        format!("{leaves}: the other parts have {blocks} free blocks too few for what it holds. Nothing was changed")
                    }
                    e => format!("{leaves}: {e}"),
                })?;
            }
            loop {
                match fs.move_some(nacre_fs::Slice { blocks: 256, pieces: 64 }).map_err(|e| format!("{leaves}: {e}"))? {
                    Moving::More => {}
                    Moving::Done => break,
                    Moving::NoRoom => return fail(format!("{leaves}: no free blocks are left to move to. Remove files or join a part, and say it again")),
                    Moving::Unread => {
                        for unread in fs.unread_files().map_err(|e| e.to_string())? {
                            println!("does not read: commit {}: {}", unread.commit, unread.path.as_deref().unwrap_or("records of files, not known which"));
                        }
                        if !rest.iter().any(|a| a == "--give-up") {
                            println!("{leaves}: everything else is moved. Remove these files, or say it again with --give-up: they then stay as files that do not read");
                            return Ok(false);
                        }
                        fs.give_up_unread().map_err(|e| format!("{leaves}: {e}"))?;
                    }
                }
            }
            println!("{leaves}: no part of the pool any more, and free");
            print_parts(&fs);
            Ok(true)
        }
        "stay" => {
            let mut fs = open_parts(image, &with, OpenOptions::default())?;
            fs.stop_separating().map_err(|e| match e {
                Error::NotFound => format!("{image}: no part is leaving"),
                Error::NotSeparated(why) => format!("{image}: {why}"),
                e => format!("{image}: {e}"),
            })?;
            print_parts(&fs);
            Ok(true)
        }
        "parts" => {
            let fs = open(image)?;
            warn_older_root(&fs);
            print_parts(&fs);
            Ok(true)
        }
        "join" => {
            let [new] = plain[..] else { return fail(USAGE) };
            // A file given twice would be a part of itself.
            let real = |name: &str| std::fs::canonicalize(name).map_err(|e| format!("{name}: {e}"));
            let joins = real(new)?;
            for name in core::iter::once(image).chain(&with) {
                if real(name)? == joins {
                    return fail(format!("{new}: is a part of the pool"));
                }
            }
            let device = FileDevice::open(Path::new(new), false).map_err(|e| format!("{new}: {e}"))?;
            if !rest.iter().any(|a| a == "--erase") {
                return fail(format!("{new}: what it holds would be lost. Nothing was changed. Say so with --erase"));
            }
            let mut fs = open_parts(image, &with, OpenOptions::default())?;
            let report = fs.check().map_err(|e| e.to_string())?;
            if !report.ok() {
                return fail(format!("{image}: the pool does not pass `check`; nothing was written"));
            }
            fs.set_time(now());
            fs.join(device, identifier(new)).map_err(|e| match e {
                Error::NotJoined(why) => format!("{new}: {why}. Nothing was changed"),
                e => format!("{new}: {e}"),
            })?;
            let info = fs.info();
            println!("{new}: a part of the pool, which has {} blocks for data now. It opens only with all its parts", info.data_blocks);
            print_parts(&fs);
            Ok(true)
        }
        "check" => {
            let mut fs = open(image)?;
            let older = warn_older_root(&fs);
            let report = fs.check().map_err(|e| e.to_string())?;
            for note in &report.notes {
                println!("note: {note}");
            }
            for error in &report.errors {
                println!("ERROR: {error}");
            }
            println!(
                "{} commits, {} nodes, {} chunks; {} blocks of volumes, {} of the pool tree, {} free, {} waiting: {}",
                report.commits,
                report.nodes,
                report.chunks,
                report.volume_blocks,
                report.pool_blocks,
                report.free_blocks,
                report.waiting_blocks,
                if report.ok() { "sound" } else { "NOT SOUND" }
            );
            Ok(report.ok() && !older)
        }
        "rollback" => {
            let fs = open(image)?;
            let info = fs.info();
            let why = match (info.rolled_back_from, info.unsure) {
                (None, None) => {
                    println!("root {} is the newest and it reads: nothing to do", info.sequence);
                    return Ok(true);
                }
                (Some(newest), None) => format!("root {newest} is the newest and its trees do not read"),
                (_, Some(why)) => format!("the root records do not say for sure which is the last ({why:?})"),
            };
            let newest = info.rolled_back_from.unwrap_or(info.sequence);
            drop(fs);
            if info.unsure == Some(nacre_fs::rings::Why::TwoNewest) {
                println!(
                    "{why}: there are two different newest ones, as when two copies of a drive were both written to and then mixed. \
                     Nothing was changed, and `rollback` cannot choose between them. The pool can be read (info, ls, export)."
                );
                return Ok(false);
            }
            if !rest.iter().any(|a| a == "--allow-rollback") {
                println!(
                    "{why}; root {} reads. Nothing was changed. \
                     Going on from root {} gives up every change made after it. Look first (info, check, ls @commit, export); \
                     then run `rollback {image} --allow-rollback`.",
                    info.sequence, info.sequence
                );
                return Ok(false);
            }
            let options = OpenOptions { allow_rollback: true, ..OpenOptions::default() };
            let fs = if with.is_empty() {
                let device = FileDevice::open(Path::new(image), false).map_err(|e| format!("{image}: {e}"))?;
                open_searching(image, device, options)?
            } else {
                open_parts(image, &with, options)?
            };
            let now = fs.info();
            if now.read_only {
                return fail(format!("{image}: the pool opens read-only; nothing was changed"));
            }
            println!("the roots after {} are given up ({newest} was the newest); the pool is at root {} and opens for writing", now.sequence, now.sequence);
            Ok(true)
        }
        "scrub" => {
            let mut fs = open(image)?;
            let report = fs.scrub().map_err(|e| e.to_string())?;
            for error in &report.errors {
                println!(
                    "ERROR: {} at {} ({} blocks), first kept by commit {}, object {}: {}",
                    error.what, error.address, error.blocks, error.commit, error.object, error.error
                );
            }
            println!("{} nodes and {} chunks, {} bytes read: {} errors", report.nodes, report.chunks, report.bytes, report.errors.len());
            Ok(report.errors.is_empty())
        }
        "put" => {
            let [path, source] = plain[..] else { return fail(USAGE) };
            let bytes = std::fs::read(source.as_str()).map_err(|e| format!("{source}: {e}"))?;
            // The same calls a program's writes come to in the file service:
            // one transaction, durable when the commit returns.
            let mut fs = open_parts(image, &with, OpenOptions::default())?;
            // Nothing is added to a pool with something wrong in it.
            let report = fs.check().map_err(|e| e.to_string())?;
            if !report.errors.is_empty() {
                return Err(format!("{image}: the pool does not pass `check`; nothing was written"));
            }
            fs.set_time(now());
            put(&mut fs, path, &bytes).map_err(|e| format!("{path}: {e}"))?;
            Ok(true)
        }
        "ls" => {
            let mut fs = open(image)?;
            let root = start(&mut fs, rest)?;
            let dir = match plain.first() {
                Some(path) if !path.is_empty() => fs.lookup(None, &root, path).map_err(|e| format!("{path}: {e}"))?,
                _ => root,
            };
            let mut after: Option<String> = None;
            loop {
                let page = fs.list(None, &dir, after.as_deref(), 256).map_err(|e| e.to_string())?;
                let Some(last) = page.last() else { break };
                after = Some(last.name.clone());
                for entry in &page {
                    let size = match fs.lookup(None, &dir, &entry.name).and_then(|h| fs.stat(None, &h)) {
                        Ok(stat) => stat.size.to_string(),
                        Err(error) => format!("({error})"),
                    };
                    println!("{} {:>12} {}", if entry.kind == Kind::Dir { 'd' } else { '-' }, size, entry.name);
                }
            }
            Ok(true)
        }
        "cat" => {
            let mut fs = open(image)?;
            let root = start(&mut fs, rest)?;
            let Some(path) = plain.first() else { return fail(USAGE) };
            let file = fs.lookup(None, &root, path).map_err(|e| format!("{path}: {e}"))?;
            let size = fs.stat(None, &file).map_err(|e| e.to_string())?.size;
            let mut out = std::io::stdout().lock();
            let mut offset = 0;
            while offset < size {
                let bytes = fs.read(None, &file, offset, 1 << 20).map_err(|e| format!("{path} at {offset}: {e}"))?;
                if bytes.is_empty() {
                    break;
                }
                out.write_all(&bytes).map_err(|e| e.to_string())?;
                offset += bytes.len() as u64;
            }
            Ok(true)
        }
        "export" | "tar" => {
            let mut fs = open(image)?;
            let root = start(&mut fs, rest)?;
            let Some(target) = plain.first() else { return fail(USAGE) };
            if Path::new(target.as_str()).exists() {
                return fail(format!("{target}: exists"));
            }
            let (counts, failed) = if command == "export" {
                std::fs::create_dir_all(target.as_str()).map_err(|e| format!("{target}: {e}"))?;
                let mut sink = ToDirectory { base: PathBuf::from(target.as_str()), file: None, failed: Vec::new() };
                (fs.export(&root, &mut sink).map_err(|e| e.to_string())?, sink.failed)
            } else {
                let out = std::io::BufWriter::new(std::fs::File::create(target.as_str()).map_err(|e| format!("{target}: {e}"))?);
                let mut sink = ToTar { out, left: 0, pad: 0, failed: Vec::new() };
                let counts = fs.export(&root, &mut sink).map_err(|e| e.to_string())?;
                sink.write(&[0u8; 1024]);
                if let Err(error) = sink.out.flush() {
                    sink.failed.push(error.to_string());
                }
                (counts, sink.failed)
            };
            for line in &failed {
                println!("ERROR: {line}");
            }
            println!("{} directories, {} files, {} bytes; {} could not be read or written", counts.dirs, counts.files, counts.bytes, failed.len());
            Ok(failed.is_empty())
        }
        _ => fail(USAGE),
    }
}

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match run(&arguments) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(message) => {
            eprintln!("{message}");
            ExitCode::from(2)
        }
    }
}
