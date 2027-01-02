//! The host tool: makes, inspects, checks and exports a pool in a file or on
//! a block device node (`docs/filesystem.md` 23.2). Everything but `mkfs`
//! and `rollback --allow-rollback` opens the pool read-only.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nacre_fs::device::{BLOCK, BlockDevice, FileDevice};
use nacre_fs::format::Label;
use nacre_fs::{Durability, Error, ExportSink, FormatOptions, Fs, Handle, Kind, OpenOptions, Retention, Stamp};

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
  mkstick <target> --boot-file F [flags]   make a stick: a GPT, a boot partition
                               and a Pearl partition. A disk is named and listed
                               first and erased only after a typed line; one
                               with an EFI partition is refused. `mkstick --help`
                               lists the flags

The format is experimental: a pool made today may not open tomorrow.";

fn fail<T>(what: impl std::fmt::Display) -> Result<T, String> {
    Err(what.to_string())
}

fn open(image: &str) -> Result<Fs<FileDevice>, String> {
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
    let fs = Fs::open(device, OpenOptions { search_for_label: true, ..options }).map_err(|e| format!("{image}: {e}"))?;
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
    info.rolled_back_from.is_some() || info.unsure.is_some()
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
    let plain: Vec<&String> = rest.iter().filter(|a| !a.starts_with('@') && !a.starts_with("--")).collect();
    if let Some(flag) = rest.iter().find(|a| a.starts_with("--") && !(command == "rollback" && *a == "--allow-rollback")) {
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
            // The identifier: nothing here is secret, it only has to differ
            // from pool to pool.
            let stamp = now();
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let seed = [&nanos.to_le_bytes()[..], image.as_bytes(), &std::process::id().to_le_bytes()].concat();
            let mut pool = [0u8; 16];
            pool.copy_from_slice(&nacre_fs::blake3::hash(&seed)[..16]);
            let options = FormatOptions {
                pool,
                name: plain.get(1).map_or_else(|| "nacre".to_string(), |s| s.to_string()),
                retention: Retention::DEFAULT,
                stamp,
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
            let hex: String = info.pool.iter().map(|b| format!("{b:02x}")).collect();
            println!("pool {hex}{}", if info.experimental { " (EXPERIMENTAL format)" } else { "" });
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
                let boot: String = commit.stamp.boot.iter().map(|b| format!("{b:02x}")).collect();
                println!("commit {} boot {boot} note {}", commit.sequence, commit.note.escape_debug());
            }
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
            let device = FileDevice::open(Path::new(image), false).map_err(|e| format!("{image}: {e}"))?;
            let fs = open_searching(image, device, OpenOptions { allow_rollback: true, ..OpenOptions::default() })?;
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
            let device = FileDevice::open(Path::new(image), false).map_err(|e| format!("{image}: {e}"))?;
            // The same calls a program's writes come to in the file service:
            // one transaction, durable when the commit returns.
            let mut fs = Fs::open(device, OpenOptions::default()).map_err(|e| format!("{image}: {e}"))?;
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
