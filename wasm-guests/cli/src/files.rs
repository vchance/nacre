//! The case `fs` of the test command: what a component can do with the folders it was given, and what it cannot. Each line says
//! `fs: WHAT: ok` or the WASI error. The raw calls of `wasi:filesystem` (`wasip3`) reach the runner as they are; `std::fs` goes
//! through the C library, which makes paths its own way first.
use std::io::{Read, Write};

use wasip3::filesystem::preopens::get_directories;
use wasip3::filesystem::types::{Descriptor, DescriptorFlags, ErrorCode, NewTimestamp, OpenFlags, PathFlags};

fn name(e: &ErrorCode) -> &'static str {
    match e {
        ErrorCode::Access => "access",
        ErrorCode::BadDescriptor => "bad-descriptor",
        ErrorCode::Busy => "busy",
        ErrorCode::Exist => "exist",
        ErrorCode::FileTooLarge => "file-too-large",
        ErrorCode::Invalid => "invalid",
        ErrorCode::Io => "io",
        ErrorCode::IsDirectory => "is-directory",
        ErrorCode::NameTooLong => "name-too-long",
        ErrorCode::NoEntry => "no-entry",
        ErrorCode::InsufficientMemory => "insufficient-memory",
        ErrorCode::InsufficientSpace => "insufficient-space",
        ErrorCode::NotDirectory => "not-directory",
        ErrorCode::NotEmpty => "not-empty",
        ErrorCode::Unsupported => "unsupported",
        ErrorCode::NotPermitted => "not-permitted",
        ErrorCode::ReadOnly => "read-only",
        _ => "another error",
    }
}

fn show<T>(what: &str, r: Result<T, ErrorCode>) -> Option<T> {
    match r {
        Ok(v) => {
            println!("fs: {what}: ok");
            Some(v)
        }
        Err(e) => {
            println!("fs: {what}: {}", name(&e));
            None
        }
    }
}

const READ: DescriptorFlags = DescriptorFlags::READ;
const WRITE: DescriptorFlags = DescriptorFlags::WRITE;

async fn open(d: &Descriptor, path: &str, of: OpenFlags, flags: DescriptorFlags) -> Result<Descriptor, ErrorCode> {
    d.open_at(PathFlags::empty(), path.to_string(), of, flags).await
}

pub fn run() {
    let dirs = get_directories();
    let names: Vec<&str> = dirs.iter().map(|(_, n)| n.as_str()).collect();
    println!("fs: preopens: {} [{}]", dirs.len(), names.join(","));
    if dirs.is_empty() {
        return;
    }
    let by = |wanted: &str| dirs.iter().position(|(_, n)| n == wanted);
    let (Some(r), Some(w)) = (by("/in"), by("/out")) else {
        println!("fs: WRONG, the folders are not /in and /out");
        return;
    };
    wit_bindgen::block_on(async {
        let ro = &dirs[r].0;
        let rw = &dirs[w].0;
        let none = OpenFlags::empty();
        // A path cannot leave its folder, and some names are not names.
        for (what, path) in [("dotdot", "../secret/s"), ("absolute", "/secret/s"), ("down and out", "sub/../../secret/s"), ("dot dot at the end", "sub/..")] {
            show(&format!("in: {what}"), open(ro, path, none, READ).await);
        }
        show("in: empty path", open(ro, "", none, READ).await);
        show("in: .nacre", open(ro, ".nacre", none, READ).await);
        show("in: below .nacre", open(ro, ".nacre/x", none, READ).await);
        show("in: nul in a name", open(ro, "a\0b", none, READ).await);
        show("in: a name of 300 bytes", open(ro, &"x".repeat(300), none, READ).await);
        show("in: no such name", open(ro, "zzz", none, READ).await);
        show("in: below a file", open(ro, "a/x", none, READ).await);
        show("in: file as folder", open(ro, "a", OpenFlags::DIRECTORY, READ).await);
        show("in: the folder itself", open(ro, ".", OpenFlags::DIRECTORY, READ).await);
        // Reading is allowed; every write is not, also through what is open.
        let a = show("in: open a to read", open(ro, "a", none, READ).await);
        show("in: open a to write", open(ro, "a", none, WRITE).await);
        show("in: create new", open(ro, "new", OpenFlags::CREATE, WRITE).await);
        show("in: truncate a", open(ro, "a", OpenFlags::TRUNCATE, WRITE).await);
        if let Some(a) = &a {
            show("in: set the size of the open a", a.set_size(0).await);
        }
        show("in: make a folder", ro.create_directory_at("n".to_string()).await);
        show("in: unlink a", ro.unlink_file_at("a".to_string()).await);
        show("in: remove sub", ro.remove_directory_at("sub".to_string()).await);
        show("in: rename a", ro.rename_at("a".to_string(), ro, "b".to_string()).await);
        show("in: rename into the writable folder", ro.rename_at("a".to_string(), rw, "stolen".to_string()).await);
        // What the file service cannot do is refused, not pretended.
        show("in: set times", ro.set_times(NewTimestamp::NoChange, NewTimestamp::Now).await);
        show("in: symlink", ro.symlink_at("a".to_string(), "l".to_string()).await);
        show("in: readlink", ro.readlink_at("a".to_string()).await);
        show("in: metadata hash", ro.metadata_hash().await);
        show("in: metadata hash of a", ro.metadata_hash_at(PathFlags::empty(), "a".to_string()).await);
        show("in: metadata hash of zzz", ro.metadata_hash_at(PathFlags::empty(), "zzz".to_string()).await);
        show("in: metadata hash outside", ro.metadata_hash_at(PathFlags::empty(), "../secret".to_string()).await);
        show("in: sync", ro.sync().await);
        // A folder within a folder: the rules go down with it, and `..` still leads nowhere.
        if let Some(sb) = show("in: open sub", open(ro, "sub", OpenFlags::DIRECTORY, READ).await) {
            show("in: sub: b", open(&sb, "b", none, READ).await);
            show("in: sub: dotdot", open(&sb, "../a", none, READ).await);
            show("in: sub: create", open(&sb, "c", OpenFlags::CREATE, WRITE).await);
            show("in: sub: unlink b", sb.unlink_file_at("b".to_string()).await);
        }
        // The number of open files is bounded.
        let mut held = Vec::new();
        let mut why = "none";
        for _ in 0..40 {
            match open(ro, "a", none, READ).await {
                Ok(d) => held.push(d),
                Err(e) => {
                    why = name(&e);
                    break;
                }
            }
        }
        println!("fs: open files: {} then {why}", held.len() + usize::from(a.is_some()));
        drop(held);
        drop(a);
        // A read is bounded, whatever room it is given.
        if let Some(big) = show("in: open big", open(ro, "big", none, READ).await) {
            // Streams dropped after the first piece give their handle up: thirty of them, and the count of open files is the same.
            for _ in 0..30 {
                let (mut stream, _done) = big.read_via_stream(0);
                let _ = stream.read(Vec::with_capacity(1000)).await;
            }
            let mut held = Vec::new();
            for _ in 0..40 {
                match open(ro, "a", none, READ).await {
                    Ok(d) => held.push(d),
                    Err(_) => break,
                }
            }
            println!("fs: open files after dropped streams: {}", held.len() + 1);
            drop(held);
            let (mut stream, _done) = big.read_via_stream(0);
            let (_, got) = stream.read(Vec::with_capacity(1 << 20)).await;
            println!("fs: a read into room for 1 MiB gave {} bytes: {}", got.len(), if got.len() > 0 && got.len() <= 64 * 1024 { "bounded" } else { "WRONG" });
        }
        // The writable folder: what writing does, and what the service answers.
        show("out: dotdot into in", open(rw, "../in/a", none, READ).await);
        show("out: .nacre", open(rw, ".nacre/x", OpenFlags::CREATE, WRITE).await);
        let file = show("out: create n", open(rw, "n", OpenFlags::CREATE | OpenFlags::EXCLUSIVE, WRITE).await);
        show("out: create n again", open(rw, "n", OpenFlags::CREATE | OpenFlags::EXCLUSIVE, WRITE).await);
        show("out: open the folder to write", open(rw, "sub", none, WRITE).await);
        if let Some(file) = &file {
            show("out: set the size of n", file.set_size(5).await);
        }
        show("out: make d", rw.create_directory_at("d".to_string()).await);
        show("out: make d again", rw.create_directory_at("d".to_string()).await);
        let inner = show("out: create d/x", open(rw, "d/x", OpenFlags::CREATE, WRITE).await);
        drop(inner);
        show("out: remove d, not empty", rw.remove_directory_at("d".to_string()).await);
        show("out: unlink d as a file", rw.unlink_file_at("d".to_string()).await);
        show("out: remove n as a folder", rw.remove_directory_at("n".to_string()).await);
        show("out: unlink d/x", rw.unlink_file_at("d/x".to_string()).await);
        show("out: remove d", rw.remove_directory_at("d".to_string()).await);
        show("out: unlink none", rw.unlink_file_at("none".to_string()).await);
        // A rename over a file is whole: the old one goes, the new name is the new file's.
        show("out: rename n over old", rw.rename_at("n".to_string(), rw, "old".to_string()).await);
        if let Some(old) = show("out: open old, now n", open(rw, "old", none, READ).await) {
            match old.stat().await {
                Ok(st) => println!("fs: out: old is now n: size {}", st.size),
                Err(e) => println!("fs: out: old is now n: {}", name(&e)),
            }
        }
        show("out: rename a folder over a file", rw.rename_at("sub".to_string(), rw, "old".to_string()).await);
        show("out: rename a file over a folder", rw.rename_at("old".to_string(), rw, "sub".to_string()).await);
        show("out: make e", rw.create_directory_at("e".to_string()).await);
        show("out: rename e over sub", rw.rename_at("e".to_string(), rw, "sub".to_string()).await);
        show("out: remove e", rw.remove_directory_at("e".to_string()).await);
        show("out: make dot", rw.create_directory_at(".".to_string()).await);
        // A descriptor follows its object through a rename, and is gone with it when it is removed.
        if let Some(file) = &file {
            show("out: sync a written file", file.sync().await);
            show("out: sync data", file.sync_data().await);
            show("out: rename old to moved", rw.rename_at("old".to_string(), rw, "moved".to_string()).await);
            show("out: the descriptor after the rename: set the size", file.set_size(7).await);
            show("out: unlink moved", rw.unlink_file_at("moved".to_string()).await);
            show("out: the descriptor after the remove: stat", file.stat().await);
        }
        drop(file);
        // A folder within a folder, writable.
        if let Some(sb) = show("out: open sub", open(rw, "sub", OpenFlags::DIRECTORY, READ).await) {
            show("out: sub: dotdot", open(&sb, "../old", none, READ).await);
            show("out: sub: keep", open(&sb, "keep", none, READ).await);
            show("out: sub: create inside", open(&sb, "fresh", OpenFlags::CREATE, WRITE).await);
            show("out: sub: unlink fresh", sb.unlink_file_at("fresh".to_string()).await);
        }
        // More names than one answer of the service holds, listed and removed again.
        if show("out: make many", rw.create_directory_at("many".to_string()).await).is_some() {
            if let Some(m) = show("out: open many", open(rw, "many", OpenFlags::DIRECTORY, READ | DescriptorFlags::MUTATE_DIRECTORY).await) {
                let mut made = 0;
                for n in 0..520 {
                    if open(&m, &format!("f{n:04}"), OpenFlags::CREATE | OpenFlags::EXCLUSIVE, WRITE).await.is_ok() {
                        made += 1;
                    }
                }
                let (mut stream, _done) = m.read_directory();
                let mut listed = 0;
                loop {
                    let (_, got) = stream.read(Vec::with_capacity(100)).await;
                    if got.is_empty() {
                        break;
                    }
                    listed += got.len();
                }
                drop(stream);
                println!("fs: out: many: made {made}, listed {listed}: {}", if made == 520 && listed == 520 { "all" } else { "WRONG" });
                // Dropped after the first piece, thirty times: nothing is left held.
                for _ in 0..30 {
                    let (mut stream, _done) = m.read_directory();
                    let _ = stream.read(Vec::with_capacity(10)).await;
                }
                let mut gone = 0;
                for n in 0..520 {
                    if m.unlink_file_at(format!("f{n:04}")).await.is_ok() {
                        gone += 1;
                    }
                }
                println!("fs: out: many: removed {gone}");
            }
            show("out: remove many", rw.remove_directory_at("many".to_string()).await);
        }
    });
    // The same through `std`, which the C library maps: a folder given for reading, and one for writing.
    let say = |what: &str, r: std::io::Result<String>| match r {
        Ok(v) => println!("fs: std {what}: ok {v}"),
        Err(e) => println!("fs: std {what}: error {:?}", e.kind()),
    };
    say("read /in/a", std::fs::read_to_string("/in/a").map(|s| s.trim_end().to_string()));
    say("read /in/big", std::fs::read("/in/big").map(|v| format!("{} bytes, sum {}", v.len(), v.iter().map(|b| u64::from(*b)).sum::<u64>())));
    say(
        "list /in",
        std::fs::read_dir("/in").map(|d| {
            let mut names: Vec<String> = d.filter_map(Result::ok).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            names.sort();
            names.join(" ")
        }),
    );
    say("read /in/.nacre/x", std::fs::read_to_string("/in/.nacre/x"));
    say("write /in/a", std::fs::write("/in/a", b"x").map(|()| String::new()));
    say("create /in/new", std::fs::File::create("/in/new").map(|_| String::new()));
    say("write to a file open for reading", std::fs::File::open("/in/a").and_then(|mut f| f.write_all(b"x")).map(|()| String::new()));
    say("write /out/w", std::fs::write("/out/w", b"hello").map(|()| String::new()));
    say("read /out/w", std::fs::read_to_string("/out/w"));
    say(
        "append /out/w",
        std::fs::OpenOptions::new().append(true).open("/out/w").and_then(|mut f| f.write_all(b" world")).map(|()| String::new()),
    );
    say("read /out/w again", std::fs::read_to_string("/out/w"));
    say(
        "overwrite /out/w",
        std::fs::OpenOptions::new().write(true).truncate(true).open("/out/w").and_then(|mut f| f.write_all(b"new")).map(|()| String::new()),
    );
    say("read /out/w once more", std::fs::read_to_string("/out/w"));
    say(
        "read in two parts",
        std::fs::File::open("/out/w").and_then(|mut f| {
            let mut a = [0u8; 2];
            f.read_exact(&mut a)?;
            let mut rest = String::new();
            f.read_to_string(&mut rest)?;
            Ok(format!("{}+{rest}", String::from_utf8_lossy(&a)))
        }),
    );
    say("metadata /out/w", std::fs::metadata("/out/w").map(|m| format!("{} bytes, file {}", m.len(), m.is_file())));
    say("rename /out/w", std::fs::rename("/out/w", "/out/w2").map(|()| String::new()));
    say("make /out/target", std::fs::write("/out/target", b"t").map(|()| String::new()));
    say("rename over /out/target", std::fs::rename("/out/w2", "/out/target").map(|()| String::new()));
    say("read /out/target", std::fs::read_to_string("/out/target"));
    say("make /out/dir", std::fs::create_dir("/out/dir").map(|()| String::new()));
    say("remove /out/dir", std::fs::remove_dir("/out/dir").map(|()| String::new()));
    say("remove /out/target", std::fs::remove_file("/out/target").map(|()| String::new()));
    say("read /out/target again", std::fs::read_to_string("/out/target"));
    say("list /out", std::fs::read_dir("/out").map(|d| {
        let mut names: Vec<String> = d.filter_map(Result::ok).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names.join(" ")
    }));
}

/// The leak test: the same call 1,000 and 10,000 times, in blocks of one kind of call; after each count the line `cli: heap KIND COUNT` is
/// what the test runner answers with the heap it has mapped. Flat from one count to the next is what a runner that leaks nothing shows.
pub fn leak() {
    use std::io::Write as _;
    let dirs = get_directories();
    let Some((ro, _)) = dirs.iter().find(|(_, n)| n == "/in") else {
        println!("fs: WRONG, no /in");
        return;
    };
    let none = OpenFlags::empty();
    let said = |kind: &str, n: usize| {
        println!("cli: heap {kind} {n}");
    };
    // 100 calls to warm up; then the counts, each of them cumulative.
    for kind in ["stat", "open", "read", "stdout", "sleep"] {
        let mut done = 0;
        for target in [100usize, 1000, 10000] {
            let n = target - done;
            done = target;
            match kind {
                "stat" => wit_bindgen::block_on(async {
                    for _ in 0..n {
                        let _ = ro.stat().await;
                    }
                }),
                "open" => wit_bindgen::block_on(async {
                    for _ in 0..n {
                        let _ = open(ro, "a", none, READ).await;
                    }
                }),
                "read" => wit_bindgen::block_on(async {
                    let a = open(ro, "a", none, READ).await.expect("a");
                    for _ in 0..n {
                        let (mut stream, _done) = a.read_via_stream(0);
                        let _ = stream.read(Vec::with_capacity(64)).await;
                    }
                }),
                "stdout" => {
                    let mut out = std::io::stdout();
                    for _ in 0..n {
                        let _ = out.write_all(b".");
                        let _ = out.flush();
                    }
                    println!();
                }
                _ => {
                    for _ in 0..n {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                }
            }
            if target > 100 {
                said(kind, target);
            }
        }
    }
    println!("cli: leak test done");
}
