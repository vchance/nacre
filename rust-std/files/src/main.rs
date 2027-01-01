//! An ordinary program: nothing in it is Nacre's. `x86-full-std-files`
//! (scripts/test-matrix.py) runs it with `--read /in --write /out` and reads what it
//! says. Files only through `std::fs`: what the run handed over is there, what it
//! did not is not, and what Nacre cannot do says `Unsupported`.

#![feature(random)]

use std::fmt::Debug;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};

/// `ok`, or the kind of the error.
fn kind<T>(result: io::Result<T>) -> String {
    match result {
        Ok(_) => "ok".into(),
        Err(error) => format!("{:?}", error.kind()),
    }
}

fn show<T: Debug>(label: &str, result: io::Result<T>) {
    match result {
        Ok(value) => println!("{label}: {value:?}"),
        Err(error) => println!("{label}: error {:?}", error.kind()),
    }
}

/// The names in a folder, sorted, a folder's with a `/`.
fn list(path: &str) -> io::Result<String> {
    let mut names = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let folder = entry.file_type()?.is_dir();
        names.push(format!("{}{}", entry.file_name().to_string_lossy(), if folder { "/" } else { "" }));
    }
    names.sort();
    Ok(names.join(" "))
}

fn stat(path: &str) -> String {
    match fs::metadata(path) {
        Ok(m) => format!("{} {} readonly={}", if m.is_dir() { "dir" } else { "file" }, if m.is_dir() { 0 } else { m.len() }, m.permissions().readonly()),
        Err(error) => format!("error {:?}", error.kind()),
    }
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        // A file removed while it is open, and the program ends with it open: the name it was hidden under
        // goes with the program, by `Files::close_all` at exit or by the shell from the notes page, not left in the folder.
        Some("hold") => {
            let mut held = OpenOptions::new().read(true).write(true).create(true).truncate(true).open("/out/held").unwrap();
            held.write_all(b"still here").unwrap();
            fs::remove_file("/out/held").unwrap();
            let mut text = String::new();
            held.seek(SeekFrom::Start(0)).unwrap();
            held.read_to_string(&mut text).unwrap();
            println!("held: {} {text}", kind(File::open("/out/held")));
            std::process::exit(0);
        }
        // The storage driver ends under a write (the test build `full-crash` does that at a write that begins `END.DRV!`).
        // The file service, the session and the program's folders survive it (docs/design-rewire.md): the write may or may
        // not have been done, a later read answers as before once the pool is open again, and `sync_all` says a loss at most
        // once. Nothing here asserts the write's own answer.
        Some("drv") => {
            let old = File::open("/out/keep").unwrap();
            let mut target = File::create("/out/d").unwrap();
            println!("drv: write {}", kind(target.write_all(b"END.DRV!\n")));
            // Root ends the driver while the write goes on; two seconds (a busy wait, as there is no sleep yet) are more
            // than it needs, so the loss is there before the first `sync_all` asks.
            let wait = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while std::time::Instant::now() < wait {}
            let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
            let mut tries = 0;
            let text = loop {
                tries += 1;
                match fs::read_to_string("/out/keep") {
                    Ok(text) => break Some(text),
                    Err(_) if std::time::Instant::now() < until => {}
                    Err(_) => break None,
                }
            };
            println!("drv: read again: {:?}", text);
            println!("drv: tries: {}", if tries > 0 { "some" } else { "none" });
            println!("drv: sync said: {}", kind(target.sync_all()));
            println!("drv: sync settled: {}", target.sync_all().is_ok());
            println!("drv: old handle: {}", kind((&old).read(&mut [0u8; 4])));
            let mut fresh = File::create("/out/e").unwrap();
            println!("drv: new file: {} {}", kind(fresh.write_all(b"after\n")), kind(fresh.sync_all()));
            show("drv: read back", fs::read_to_string("/out/e"));
            return;
        }
        // The file service ends under a write (the test build `full-crash` ends it at a write that begins `END.FS!`). What
        // the program holds answers `EIO`, and so does a new open: its folders are derived grants of the instance that
        // ended, and the new instance does not know them (docs/design-restart.md). `sync_all` says the loss once.
        Some("lost") => {
            let old = File::open("/out/keep").unwrap();
            let mut target = File::create("/out/l").unwrap();
            println!("lost: write {}", kind(target.write_all(b"END.FS!\n")));
            println!("old handle: {}", kind((&old).read(&mut [0u8; 4])));
            show("reopened", fs::read_to_string("/out/keep"));
            println!("sync after a loss: {} {}", kind(target.sync_all()), kind(target.sync_all()));
            return;
        }
        // A folder of a stick handed over with `--read VOLUME-0000:IN`: read only, through the stick's reader.
        Some("stick") => {
            const BASE: &str = "/vol/VOLUME-0000";
            show("stick small", fs::read_to_string(format!("{BASE}/IN/A.TXT")));
            show("stick below", fs::read_to_string(format!("{BASE}/IN/SUB/B.TXT")));
            let big = fs::read(format!("{BASE}/IN/BIG.BIN"));
            let want: Vec<u8> = b"0123456789abcdef".iter().copied().cycle().take(16 * 8192).collect();
            println!("stick big: {:?}", big.as_ref().map(|bytes| *bytes == want).map_err(|error| error.kind()));
            let mut file = File::open(format!("{BASE}/IN/BIG.BIN")).unwrap();
            let mut piece = [0u8; 12];
            println!("stick seek: {:?}", file.seek(SeekFrom::Start(65530)).and_then(|at| file.read_exact(&mut piece).map(|()| at)));
            println!("stick piece: {}", String::from_utf8_lossy(&piece));
            show("stick listed", list(&format!("{BASE}/IN")));
            show("stick outside", fs::read_to_string(format!("{BASE}/OUT.TXT")));
            show("stick back", fs::read_to_string(format!("{BASE}/IN/../OUT.TXT")));
            println!("stick written: {}", kind(File::create(format!("{BASE}/IN/A.TXT"))));
            println!("stick removed: {}", kind(fs::remove_file(format!("{BASE}/IN/A.TXT"))));
            return;
        }
        // The file service answers a write and then ends (the test build `full-crash`, a write that begins `END.ANS!`). Root
        // revokes the ended instance's grants, and with them the mapping of the session's buffer in this program; after
        // root's line, which the boot orders before `late: waited`, the next write starts with a copy into memory that is
        // gone. `std`'s guarded copy answers `Lost` and the write is `EIO`: a fault would have ended this program, which
        // the boot sees by the lines after it (docs/plan-rust-std.md, section 10).
        Some("late") => {
            let mut target = File::create("/out/late").unwrap();
            println!("late: first write {}", kind(target.write_all(b"END.ANS!\n")));
            let wait = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while std::time::Instant::now() < wait {}
            println!("late: waited");
            println!("late: second write {}", kind(target.write_all(b"more")));
            println!("late: still here");
            return;
        }
        // A `HashMap` works whether or not there is a seeded generator: its keys fall back to addresses (docs/plan-rust-std.md,
        // section 10).
        Some("map") => {
            use std::collections::HashMap;
            let mut map = HashMap::new();
            for i in 0..1000u32 {
                map.insert(i, i * 2);
            }
            println!("map: {} {:?}", map.len(), map.get(&999));
            return;
        }
        // Random numbers from the generator the shell lends every program: `fill_bytes` gives real bytes, or panics with a
        // sentence that says why it cannot (the generator is not seeded on a machine with no source).
        Some("random") => {
            use std::random::{Rng, SystemRng};
            let (mut a, mut b) = ([0u8; 100], [0u8; 100]);
            SystemRng.fill_bytes(&mut a);
            SystemRng.fill_bytes(&mut b);
            println!("random: draws differ: {}", a != b);
            println!("random: a draw of 100 bytes is not all zero: {}", a.iter().any(|&x| x != 0));
            // 100 bytes are three chunks of 32 and one of 4: the last is filled too.
            println!("random: the last 4 bytes are filled: {}", a[96..].iter().any(|&x| x != 0) || b[96..].iter().any(|&x| x != 0));
            return;
        }
        // Standard input: the file `run --input FILE` gave (`mib`, `text`, `cut`), or the console's lines (`console`), as a C
        // program reads them (docs/plan-rust-std.md, section 10.3).
        Some("stdin") => {
            use std::io::BufRead;
            let stdin = io::stdin();
            match std::env::args().nth(2).as_deref() {
                // 1 MiB of `i % 251`: a read of no bytes, one of one byte, the rest whole, and the end staying the end.
                Some("mib") => {
                    let mut input = stdin.lock();
                    let empty = input.read(&mut []);
                    let mut first = [0u8; 1];
                    let one = input.read(&mut first);
                    let mut rest = Vec::new();
                    let more = input.read_to_end(&mut rest);
                    let mut all = first.to_vec();
                    all.extend_from_slice(&rest);
                    println!("stdin: empty read {empty:?} one byte {one:?} rest {more:?}");
                    println!("stdin: {} bytes, as sent: {}", all.len(), all.iter().enumerate().all(|(i, &b)| b == (i % 251) as u8));
                    println!("stdin: at the end: {:?} {:?}", input.read(&mut [0u8; 8]), input.read(&mut [0u8; 8]));
                }
                // `alpha\nbeta\r\n\ngamma` (no newline at the end): `read_line`, then `lines`.
                Some("text") => {
                    let mut first = String::new();
                    println!("stdin: read_line {:?} {first:?}", stdin.read_line(&mut first).map_err(|e| e.kind()));
                    let rest: Vec<_> = stdin.lock().lines().map(|l| l.map_err(|e| e.kind())).collect();
                    println!("stdin: lines {rest:?}");
                    let mut none = String::new();
                    println!("stdin: read_line at the end {:?} {none:?}", stdin.read_line(&mut none).map_err(|e| e.kind()));
                }
                // `ok\n` and then the first byte of a two byte character: the end is in the middle of it, which is an error and
                // not the end of the text.
                Some("cut") => {
                    let mut lines = stdin.lock().lines();
                    println!("stdin: first {:?}", lines.next().map(|l| l.map_err(|e| e.kind())));
                    println!("stdin: second {:?}", lines.next().map(|l| l.map_err(|e| e.kind())));
                }
                // No input was handed over: what is typed, a line at a time; Ctrl-D on an empty line is the end.
                _ => {
                    println!("stdin: waiting");
                    let mut line = String::new();
                    println!("stdin: line {:?} {line:?}", stdin.read_line(&mut line).map_err(|e| e.kind()));
                    let mut next = String::new();
                    println!("stdin: line {:?} {next:?}", stdin.read_line(&mut next).map_err(|e| e.kind()));
                }
            }
            return;
        }
        Some("after") => {
            println!("after: {:?}", list("/out"));
            return;
        }
        _ => {}
    }
    // What was handed over, read in several ways.
    show("read", fs::read_to_string("/in/a").map(|s| s.trim().to_string()));
    show("relative", fs::read_to_string("in/sub/b").map(|s| s.trim().to_string()));
    show("dots", fs::read_to_string("/in/sub/../a").map(|s| s.trim().to_string()));
    println!("up: {}", kind(fs::read_to_string("/in/../secret/s")));
    println!("secret: {}", kind(File::open("/secret/s")));
    println!("missing: {}", kind(File::open("/in/none")));
    // `last_os_error` is the number of the last error the file layer made (ENOENT is 2, as in C).
    println!("last error: {:?}", io::Error::last_os_error().raw_os_error());
    println!("not a folder: {}", kind(File::open("/in/a/b")));
    show("listing", list("/in"));
    show("listing of a file", list("/in/a"));
    println!("stat: {} | {} | {}", stat("/in/a"), stat("/in"), stat("/out"));
    let mut file = File::open("/in/big").unwrap();
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    println!("big: {} {}", bytes.len(), bytes.iter().enumerate().all(|(i, &b)| b == (i % 251) as u8));
    println!("seek: {:?} {:?}", file.seek(SeekFrom::End(-4)), file.seek(SeekFrom::Current(-2)));
    drop(file);

    // What was not handed over to be written is not.
    println!("read only: {}", kind(File::create("/in/new")));
    println!("outside: {}", kind(File::create("/new")));
    println!("remove in: {}", kind(fs::remove_file("/in/a")));
    println!("sync read only: {}", kind(File::open("/in/a").and_then(|f| f.sync_all())));

    // What was, is written, and durable when the service says so.
    fs::write("/out/a", "one").unwrap();
    OpenOptions::new().append(true).open("/out/a").unwrap().write_all(b" two").unwrap();
    show("appended", fs::read_to_string("/out/a"));
    let mut both = OpenOptions::new().read(true).write(true).open("/out/a").unwrap();
    both.seek(SeekFrom::Start(4)).unwrap();
    both.write_all(b"TWO").unwrap();
    let mut text = String::new();
    both.seek(SeekFrom::Start(0)).unwrap();
    both.read_to_string(&mut text).unwrap();
    println!("in place: {text} at {:?}", both.stream_position());
    both.set_len(3).unwrap();
    println!("cut: {:?} {}", fs::read_to_string("/out/a"), both.metadata().unwrap().len());
    println!("synced: {}", kind(both.sync_all()));
    println!("data synced: {}", kind(both.sync_data()));
    drop(both);
    let big: Vec<u8> = (0..262_144).map(|i| (i % 251) as u8).collect();
    fs::write("/out/big", &big).unwrap();
    println!("big written: {}", fs::read("/out/big").unwrap() == big);

    // Names: made, moved, copied, removed.
    println!("mkdir: {} {}", kind(fs::create_dir("/out/d")), kind(fs::create_dir("/out/d")));
    println!("mkdir all: {}", kind(fs::create_dir_all("/out/x/y/z")));
    println!("moved: {} {:?}", kind(fs::rename("/out/a", "/out/d/a")), list("/out/d"));
    println!("not empty: {}", kind(fs::remove_dir("/out/d")));
    println!("copied: {:?} {:?}", fs::copy("/out/d/a", "/out/b").ok(), fs::read_to_string("/out/b").ok());
    println!("copy of a folder: {}", kind(fs::copy("/out/d", "/out/c")));
    println!("new twice: {}", kind(OpenOptions::new().write(true).create_new(true).open("/out/b")));
    println!("no access mode: {}", kind(OpenOptions::new().open("/out/b")));
    println!("removed: {} {}", kind(fs::remove_file("/out/b")), kind(fs::remove_file("/out/b")));
    println!("removed a tree: {} {:?}", kind(fs::remove_dir_all("/out/d")), fs::exists("/out/d").ok());
    println!("listing out: {:?}", list("/out"));

    // What Nacre cannot do says so.
    #[allow(deprecated)]
    let link = fs::soft_link("/in/a", "/out/link");
    println!("symlink: {}", kind(link));
    println!("hard link: {}", kind(fs::hard_link("/in/a", "/out/hard")));
    println!("read link: {}", kind(fs::read_link("/in/a")));
    let writable = File::open("/out/big").unwrap();
    println!("clone: {}", kind(writable.try_clone()));
    println!("lock: {}", kind(writable.lock()));
    let mut permissions = writable.metadata().unwrap().permissions();
    permissions.set_readonly(true);
    println!("permissions: {}", kind(writable.set_permissions(permissions)));
    println!("times: {} {}", kind(writable.metadata().unwrap().modified()), kind(writable.set_modified(std::time::SystemTime::UNIX_EPOCH)));
    drop(writable);

    // The folder, the names, and the descriptors.
    println!("cwd: {:?} {}", std::env::current_dir().ok(), kind(std::env::set_current_dir("/out")));
    println!("canonical: {:?} {}", fs::canonicalize("/in/sub/../a").ok(), kind(fs::canonicalize("/in/none")));
    let mut held = Vec::new();
    let error = loop {
        match File::open("/in/a") {
            Ok(file) => held.push(file),
            Err(error) => break error,
        }
    };
    println!("descriptors: {} {:?}", held.len(), error.kind());
}
