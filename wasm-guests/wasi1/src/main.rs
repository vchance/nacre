//! The test module of W2 (WASI 0.1): says what it is given, and does what its first argument names. Every line starts `w1: `, and says
//! an errno as a number (8 badf, 21 fault, 28 inval, 44 noent, 52 nosys, 57 notsock, 58 notsup, 69 rofs, 76 notcapable).
//! `say` (arguments, environment, exit code), `fs` (the folders: `/in` given for reading, `/out` for writing), `hostile` (pointers and
//! iovecs that are wrong), `time`, `sleep`, `stdin`, `pause`, `std` (what `std` does with the folders, and a map).
use std::io::{BufRead, Read, Write};

#[link(wasm_import_module = "wasi_snapshot_preview1")]
unsafe extern "C" {
    fn fd_write(fd: u32, iovs: *const u32, count: u32, out: *mut u32) -> u32;
    fn fd_read(fd: u32, iovs: *const u32, count: u32, out: *mut u32) -> u32;
    fn fd_close(fd: u32) -> u32;
    fn fd_renumber(from: u32, to: u32) -> u32;
    fn fd_prestat_get(fd: u32, out: *mut u32) -> u32;
    fn fd_fdstat_set_rights(fd: u32, base: u64, inheriting: u64) -> u32;
    fn fd_seek(fd: u32, offset: i64, whence: u32, out: *mut u64) -> u32;
    fn fd_readdir(fd: u32, buf: *mut u8, len: u32, cookie: u64, used: *mut u32) -> u32;
    fn path_open(fd: u32, dirflags: u32, path: *const u8, len: u32, oflags: u32, base: u64, inheriting: u64, fdflags: u32, out: *mut u32) -> u32;
    fn path_create_directory(fd: u32, path: *const u8, len: u32) -> u32;
    fn path_unlink_file(fd: u32, path: *const u8, len: u32) -> u32;
    fn path_remove_directory(fd: u32, path: *const u8, len: u32) -> u32;
    fn path_rename(fd: u32, path: *const u8, len: u32, to: u32, new: *const u8, new_len: u32) -> u32;
    fn path_symlink(old: *const u8, old_len: u32, fd: u32, new: *const u8, new_len: u32) -> u32;
    fn clock_time_get(id: u32, precision: u64, out: *mut u64) -> u32;
    fn sock_accept(fd: u32, flags: u32, out: *mut u32) -> u32;
    fn sock_recv(fd: u32, data: *const u32, len: u32, flags: u32, out: *mut u32, out_flags: *mut u32) -> u32;
    fn random_get(buf: *mut u8, len: u32) -> u32;
}

const READ: u64 = 1 << 1;
const WRITE: u64 = 1 << 6;
/// Everything a guest might ask for: the folder decides what it gets.
const ALL: u64 = !0;
const IN: u32 = 3;
const OUT: u32 = 4;

fn say(what: &str, code: u32) {
    println!("w1: {what}: {}", if code == 0 { "ok".to_string() } else { code.to_string() });
}

fn open(dir: u32, path: &str, oflags: u32, base: u64) -> Result<u32, u32> {
    let mut fd = 0u32;
    // SAFETY: the pointers are ours and the lengths are the strings'.
    let code = unsafe { path_open(dir, 0, path.as_ptr(), path.len() as u32, oflags, base, ALL, 0, &mut fd) };
    if code == 0 { Ok(fd) } else { Err(code) }
}

fn opened(what: &str, dir: u32, path: &str, oflags: u32, base: u64) -> Option<u32> {
    let r = open(dir, path, oflags, base);
    say(what, *r.as_ref().err().unwrap_or(&0));
    r.ok()
}

fn write_fd(fd: u32, bytes: &[u8]) -> Result<u32, u32> {
    let iov = [bytes.as_ptr() as u32, bytes.len() as u32];
    let mut n = 0u32;
    // SAFETY: the iovec is ours and points at `bytes`.
    let code = unsafe { fd_write(fd, iov.as_ptr(), 1, &mut n) };
    if code == 0 { Ok(n) } else { Err(code) }
}

fn read_fd(fd: u32, into: &mut [u8]) -> Result<u32, u32> {
    let iov = [into.as_mut_ptr() as u32, into.len() as u32];
    let mut n = 0u32;
    // SAFETY: the iovec is ours and points at `into`.
    let code = unsafe { fd_read(fd, iov.as_ptr(), 1, &mut n) };
    if code == 0 { Ok(n) } else { Err(code) }
}

fn path_call(what: &str, f: impl FnOnce() -> u32) {
    say(what, f());
}

fn files() {
    let mut pre = [0u32; 2];
    // SAFETY: `pre` has room for the 8 bytes.
    let (a, b, c) = unsafe { (fd_prestat_get(IN, pre.as_mut_ptr()), fd_prestat_get(OUT, pre.as_mut_ptr()), fd_prestat_get(5, pre.as_mut_ptr())) };
    println!("w1: preopens: {a} {b} {c}");
    for bad in ["..", "../secret", "a/../../secret", "/secret", "/", "./..", "a/.."] {
        let r = open(IN, bad, 0, READ);
        println!("w1: in: leave by {bad:?}: {}", r.err().unwrap_or(0));
    }
    opened("in: .nacre", IN, ".nacre", 0, READ);
    opened("in: below .nacre", IN, ".nacre/x", 0, READ);
    opened("in: nul in a name", IN, "a\0b", 0, READ);
    opened("in: a name of 300 bytes", IN, &"x".repeat(300), 0, READ);
    opened("in: no such name", IN, "zzz", 0, READ);
    opened("in: below a file", IN, "a/b", 0, READ);
    if let Some(fd) = opened("in: open a", IN, "a", 0, READ) {
        let mut buf = [0u8; 64];
        let n = read_fd(fd, &mut buf).unwrap_or(0);
        println!("w1: in: a says {:?}", String::from_utf8_lossy(&buf[..n as usize]));
        let mut at = 0u64;
        // SAFETY: `at` is ours.
        say("in: seek a", unsafe { fd_seek(fd, 0, 2, &mut at) });
        println!("w1: in: a is {at} bytes");
        say("in: write a", write_fd(fd, b"x").err().unwrap_or(0));
        // SAFETY: plain numbers.
        say("in: widen the rights of a", unsafe { fd_fdstat_set_rights(fd, !0, !0) });
        say("in: narrow the rights of a", unsafe { fd_fdstat_set_rights(fd, 0, 0) });
        say("in: read a after narrowing", read_fd(fd, &mut buf).err().unwrap_or(0));
        // SAFETY: plain number.
        say("in: close a", unsafe { fd_close(fd) });
        say("in: close a again", unsafe { fd_close(fd) });
    }
    // Asking for the right to write in a folder for reading is refused at the open: rofs (69).
    if let Some(fd) = opened("in: open a asking for all rights", IN, "a", 0, ALL) {
        say("in: write a, asked for all", write_fd(fd, b"x").err().unwrap_or(0));
    }
    opened("in: create new", IN, "new", 1, WRITE);
    opened("in: truncate a", IN, "a", 8, WRITE);
    // SAFETY: the strings are ours.
    path_call("in: make a folder", || unsafe { path_create_directory(IN, "d".as_ptr(), 1) });
    path_call("in: unlink a", || unsafe { path_unlink_file(IN, "a".as_ptr(), 1) });
    path_call("in: rename a", || unsafe { path_rename(IN, "a".as_ptr(), 1, IN, "b".as_ptr(), 1) });
    path_call("in: symlink", || unsafe { path_symlink("a".as_ptr(), 1, IN, "l".as_ptr(), 1) });
    if let Some(fd) = opened("in: open the folder", IN, ".", 0, READ) {
        let mut buf = [0u8; 512];
        let mut used = 0u32;
        // SAFETY: `buf` and `used` are ours.
        let code = unsafe { fd_readdir(fd, buf.as_mut_ptr(), 512, 0, &mut used) };
        // `.nacre` is not listed; the entries are a header of 24 bytes and a name.
        let listing = String::from_utf8_lossy(&buf[..used as usize]).to_string();
        println!("w1: in: readdir: {code} {} a {} sub {} nacre {}", used > 0, listing.contains('a'), listing.contains("sub"), listing.contains(".nacre"));
    }
    // The folder given for writing.
    opened("out: leave", OUT, "../in/a", 0, READ);
    if let Some(fd) = opened("out: create n", OUT, "n", 1, WRITE | READ) {
        println!("w1: out: wrote {:?}", write_fd(fd, b"hello"));
        let mut at = 0u64;
        // SAFETY: `at` is ours.
        unsafe { fd_seek(fd, 0, 0, &mut at) };
        let mut buf = [0u8; 16];
        let n = read_fd(fd, &mut buf).unwrap_or(0);
        println!("w1: out: read back {:?}", String::from_utf8_lossy(&buf[..n as usize]));
        // SAFETY: plain number.
        unsafe { fd_close(fd) };
    }
    opened("out: create n again, exclusive", OUT, "n", 1 | 4, WRITE);
    // SAFETY: the strings are ours.
    path_call("out: make d", || unsafe { path_create_directory(OUT, "d".as_ptr(), 1) });
    path_call("out: make d again", || unsafe { path_create_directory(OUT, "d".as_ptr(), 1) });
    path_call("out: rename n to m", || unsafe { path_rename(OUT, "n".as_ptr(), 1, OUT, "m".as_ptr(), 1) });
    path_call("out: unlink d as a file", || unsafe { path_unlink_file(OUT, "d".as_ptr(), 1) });
    path_call("out: remove m as a folder", || unsafe { path_remove_directory(OUT, "m".as_ptr(), 1) });
    path_call("out: unlink m", || unsafe { path_unlink_file(OUT, "m".as_ptr(), 1) });
    path_call("out: remove d", || unsafe { path_remove_directory(OUT, "d".as_ptr(), 1) });
    // Renumber: a descriptor is moved onto another that is open, and the old number is gone.
    if let (Some(fd), Some(fd2)) = (opened("out: open . for the renumber", OUT, ".", 0, READ), opened("out: open . again", OUT, ".", 0, READ)) {
        // SAFETY: plain numbers.
        unsafe {
            say("out: renumber to a number that is not open", fd_renumber(fd, 90));
            say("out: renumber onto another", fd_renumber(fd, fd2));
            say("out: the old number after the renumber", fd_close(fd));
            say("out: close the moved one", fd_close(fd2));
        }
    }
    println!("w1: files done");
}

fn hostile() {
    let mut n = 0u32;
    let mut buf = [0u8; 8];
    let good = [buf.as_mut_ptr() as u32, 8u32];
    let wild = 0xffff_fff0u32;
    // SAFETY: each call is given pointers that are wrong on purpose; the runner answers with an errno, and nothing here is read or
    // written through them.
    unsafe {
        say("write through a wild iovec array", fd_write(1, wild as *const u32, 1, &mut n));
        say("write with a wild count pointer", fd_write(1, good.as_ptr(), 1, wild as *mut u32));
        say("write with 2000 iovecs", fd_write(1, good.as_ptr(), 2000, &mut n));
        let wrap = [wild, 0x20u32, wild, 0x20];
        say("write iovecs that run off the end", fd_write(1, wrap.as_ptr(), 2, &mut n));
        say("read into a wild buffer", fd_read(0, [wild, 16u32].as_ptr(), 1, &mut n));
        say("a path that runs off the end", path_create_directory(OUT, wild as *const u8, 64));
        say("a path of nothing at a wild place", path_create_directory(OUT, wild as *const u8, 0));
        say("random into a wild place", random_get(wild as *mut u8, 64));
        say("random with a wrapping length", random_get(buf.as_mut_ptr(), u32::MAX));
        say("clock into a wild place", clock_time_get(1, 1, wild as *mut u64));
        say("readdir into a wild buffer", fd_readdir(IN, wild as *mut u8, 64, 0, &mut n));
        say("a descriptor that is not there", fd_close(1234));
        say("write to standard input", fd_write(0, good.as_ptr(), 1, &mut n));
        say("read from standard output", fd_read(1, good.as_ptr(), 1, &mut n));
        // A socket call on what is not a socket, and on what is not there.
        say("accept on standard input", sock_accept(0, 0, &mut n));
        say("accept on nothing", sock_accept(500, 0, &mut n));
        let mut flags = 0u32;
        say("receive on standard input", sock_recv(0, good.as_ptr(), 1, 0, &mut n, &mut flags));
    }
    println!("w1: hostile done");
}

fn time() {
    let mut t = 0u64;
    // SAFETY: `t` is ours.
    unsafe {
        say("monotonic", clock_time_get(1, 1, &mut t));
        println!("w1: monotonic moves: {}", t > 0);
        say("time of day", clock_time_get(0, 1, &mut t));
        say("time of day again", clock_time_get(0, 1, &mut t));
        say("process time", clock_time_get(2, 1, &mut t));
        say("a clock that is not one", clock_time_get(77, 1, &mut t));
    }
    // Random numbers are the real generator's (the owner's decision of 2027-01-01): two draws of 32 bytes are both given and differ, and a
    // draw of nothing is given too.
    let (mut one, mut two) = ([0u8; 32], [0u8; 32]);
    // SAFETY: `one` and `two` are ours.
    unsafe {
        say("random numbers", random_get(one.as_mut_ptr(), 32));
        say("random numbers again", random_get(two.as_mut_ptr(), 32));
        say("random numbers of nothing", random_get(one.as_mut_ptr(), 0));
    }
    println!("w1: the two draws differ: {}", one != two && two != [0u8; 32]);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("say") => {
            println!("w1: {} arguments", args.len());
            for (i, a) in args.iter().enumerate() {
                println!("w1: argument {i}: [{a}]");
            }
            println!("w1: {} variables", std::env::vars().count());
            eprintln!("w1: this line is on standard error");
            if let Some(code) = args.get(2).and_then(|n| n.parse().ok()) {
                std::process::exit(code);
            }
        }
        Some("fs") => files(),
        Some("hostile") => hostile(),
        Some("time") => time(),
        Some("sleep") => {
            let t = std::time::Instant::now();
            std::thread::sleep(std::time::Duration::from_millis(60));
            println!("w1: slept at least 60 ms: {}", t.elapsed().as_millis() >= 60);
        }
        Some("stdin") => {
            println!("w1: waiting for a line");
            let mut line = String::new();
            let n = std::io::stdin().lock().read_line(&mut line).unwrap_or(0);
            println!("w1: read {n} bytes [{}]", line.trim_end());
        }
        Some("pause") => {
            println!("w1: pausing");
            std::thread::sleep(std::time::Duration::from_secs(30));
        }
        Some("trap") => std::process::abort(),
        Some("std") => {
            // `std`'s `HashMap` draws its keys with `random_get` when it is first made; with no generator it stops the program.
            let mut map = std::collections::HashMap::new();
            map.insert("k", 1);
            println!("w1: std HashMap: {}", map.len());
            let mut a = String::new();
            println!("w1: std read /in/a: {:?}", std::fs::File::open("/in/a").and_then(|mut f| f.read_to_string(&mut a)).map(|_| a.trim_end().to_string()));
            println!("w1: std write /out/w: {:?}", std::fs::File::create("/out/w").and_then(|mut f| f.write_all(b"via std")).is_ok());
            println!("w1: std read /out/w: {:?}", std::fs::read_to_string("/out/w").unwrap_or_default());
            println!("w1: std write /in/x: {}", std::fs::File::create("/in/x").is_err());
            match std::fs::read_dir("/in") {
                Ok(dir) => {
                    let mut names = Vec::new();
                    let mut broken = 0;
                    for entry in dir {
                        match entry {
                            Ok(entry) => names.push(entry.file_name().to_string_lossy().into_owned()),
                            Err(error) => {
                                broken += 1;
                                println!("w1: std list /in: an entry failed: {error}");
                            }
                        }
                    }
                    names.sort();
                    println!("w1: std list /in: {}", names.len() + broken);
                    println!("w1: std list /in: names {names:?}");
                }
                Err(error) => println!("w1: std list /in: cannot open: {error}"),
            }
            println!("w1: std remove /out/w: {:?}", std::fs::remove_file("/out/w").is_ok());
        }
        _ => {}
    }
    println!("w1: done");
}
