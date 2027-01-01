//! What a C program's calls on files do, against the file service's engine
//! through a derived grant, as on Nacre but for the kernel between them.

use std::cell::RefCell;
use std::ffi::c_int;
use std::rc::Rc;

use nacre_files::proto::{self, BUFFER, ROOT_HANDLE, kind, op, status};
use nacre_files::service::{Clock, Config, Service};
use nacre_fs::{FaultDevice, FormatOptions, Fs, Retention, Rights, Stamp, WallClock};
use nacre_posix::errno::*;
use nacre_posix::files::*;

const SHELL: u64 = 0x1_0000 | Rights::ALL.0 as u64;
const READING: u64 = 0b1_1001;
const WRITING: u64 = proto::GIVEN;

/// The service, and the shell's session with it.
struct Pool {
    service: Service<FaultDevice>,
    buffer: Vec<u8>,
    now: u64,
    shell: usize,
    /// Every request but the shell's, for the tests that count them.
    /// The session is lost instead of the write after that many more.
    lose_write: Option<u32>,
    asked: Vec<u32>,
}

impl Pool {
    fn call(&mut self, slot: usize, label: u32, words: [u64; 4], input: &[u8]) -> (u32, [u64; 4], usize) {
        self.now += 1_000_000;
        self.buffer[..input.len()].copy_from_slice(input);
        let stamp = Stamp { boot: [7; 16], monotonic: self.now, wall: None };
        let clock = Clock { monotonic: self.now, wall: WallClock::Unconfirmed, stamp, time: Default::default() };
        let reply = self.service.request(slot, label, words, &mut self.buffer, &clock);
        (reply.status, reply.words, reply.out)
    }

    fn ok(&mut self, label: u32, words: [u64; 4], input: &[u8]) -> ([u64; 4], Vec<u8>) {
        let shell = self.shell;
        let (said, words, out) = self.call(shell, label, words, input);
        assert_eq!(said, status::OK, "operation {label}");
        (words, self.buffer[..out].to_vec())
    }

    /// The folder `path` is in, and its last name.
    fn folder<'a>(&mut self, path: &'a str) -> (u64, &'a str) {
        match path.rsplit_once('/') {
            Some((folder, name)) => (self.ok(op::LOOKUP, [ROOT_HANDLE, 0, folder.len() as u64, 0], folder.as_bytes()).0[0], name),
            None => (ROOT_HANDLE, path),
        }
    }

    fn make(&mut self, path: &str, what: u64) -> u64 {
        let (folder, name) = self.folder(path);
        self.ok(op::CREATE, [folder, 0, name.len() as u64, what], name.as_bytes()).0[0]
    }

    fn put(&mut self, path: &str, content: &[u8]) {
        let file = self.make(path, kind::FILE);
        for (n, part) in content.chunks(BUFFER).enumerate() {
            self.ok(op::WRITE, [file, 0, (n * BUFFER) as u64, part.len() as u64], part);
        }
        self.ok(op::RELEASE, [file, 0, 0, 0], &[]);
    }

    /// What the shell reads at `path`, or nothing for no file there.
    fn read(&mut self, path: &str) -> Option<Vec<u8>> {
        let shell = self.shell;
        let (said, words, _) = self.call(shell, op::LOOKUP, [ROOT_HANDLE, 0, path.len() as u64, 0], path.as_bytes());
        if said != status::OK {
            return None;
        }
        let out = self.ok(op::READ, [words[0], 0, 0, BUFFER as u64], &[]).1;
        self.ok(op::RELEASE, [words[0], 0, 0, 0], &[]);
        Some(out)
    }
}

/// The program's session of the derived grant `badge`.
struct Link {
    pool: Rc<RefCell<Pool>>,
    badge: u64,
    slot: usize,
    out: Vec<u8>,
}

impl Wire for Link {
    type Stick = NoStick;

    fn stick(&mut self) -> Result<NoStick, Refused> {
        Err(Refused::Lost)
    }

    fn clock(&mut self) -> u64 {
        0
    }

    fn wait(&mut self, _: u64) {}

    fn connect(&mut self) -> Result<(), Refused> {
        let mut pool = self.pool.borrow_mut();
        let now = pool.now;
        self.slot = pool.service.open(self.badge, proto::VERSION, now).map_err(Refused::Status)?.slot;
        Ok(())
    }

    fn request(&mut self, label: u32, words: [u64; 4], input: &[u8]) -> Result<[u64; 4], Refused> {
        let mut pool = self.pool.borrow_mut();
        if label == op::WRITE
            && let Some(left) = pool.lose_write
        {
            pool.lose_write = left.checked_sub(1);
            if left == 0 {
                return Err(Refused::Lost);
            }
        }
        pool.asked.push(label);
        for _ in 0..1000 {
            let (said, words, out) = pool.call(self.slot, label, words, input);
            self.out = pool.buffer[..out].to_vec();
            match said {
                status::OK => return Ok(words),
                status::LATER => pool.now += 100_000_000,
                status::NO_SESSION => return Err(Refused::Lost),
                other => return Err(Refused::Status(other)),
            }
        }
        Err(Refused::Status(status::LATER))
    }

    fn fetch(&mut self, into: &mut [u8]) -> Result<(), Refused> {
        into.copy_from_slice(&self.out[..into.len()]);
        Ok(())
    }
}

/// These programs have no folder of a stick (`tests/stick.rs`).
struct NoStick;

impl nacre_stick::client::Link for NoStick {
    fn call(&mut self, _: u32, _: [u64; 4], _: bool) -> Result<(u32, [u64; 4]), nacre_stick::client::Failed> {
        Err(nacre_stick::client::Failed::Gone)
    }

    fn put(&mut self, _: &[u8]) {}

    fn take(&mut self, _: &mut [u8]) {}
}

type Program = Files<'static, Link>;

/// A pool of `blocks` blocks with `in/a`, `in/sub/b`, `out/`, `also/`,
/// `secret/s` and `.nacre/`, and a program that was handed `roots`, which
/// stores `space` MiB at most.
fn start_on(blocks: u64, roots: &[(&str, bool)], space: u64) -> (Program, Rc<RefCell<Pool>>) {
    let options = FormatOptions { pool: *b"file service pl!", retention: Retention::DEFAULT, ..FormatOptions::default() };
    let fs = Fs::format(FaultDevice::new(blocks), options).unwrap();
    let mut service = Service::new(fs, Config::F3);
    let shell = service.open(SHELL, proto::VERSION, 0).unwrap().slot;
    let mut pool = Pool { service, buffer: vec![0; BUFFER], now: 0, shell, asked: Vec::new(), lose_write: None };
    for folder in ["in", "in/sub", "out", "also", "secret", ".nacre"] {
        pool.make(folder, kind::DIR);
    }
    pool.put("in/a", b"first line\n");
    pool.put("in/sub/b", b"deeper\n");
    pool.put("secret/s", b"no\n");
    let mut asked = Vec::new();
    for &(path, write) in roots {
        let handle = pool.ok(op::LOOKUP, [ROOT_HANDLE, 0, path.len() as u64, 0], path.as_bytes()).0[0];
        asked.extend_from_slice(&handle.to_le_bytes());
        asked.extend_from_slice(&if write { WRITING } else { READING }.to_le_bytes());
    }
    let badge = pool.ok(op::DERIVE, [0, 0, asked.len() as u64, space], &asked).0[0];
    let pool = Rc::new(RefCell::new(pool));
    let mut files = Files::new(Link { pool: pool.clone(), badge, slot: 0, out: Vec::new() });
    for &(path, write) in roots {
        files.add_root(path.as_bytes(), write);
    }
    (files, pool)
}

/// `--write out --write also --read in`.
fn start() -> (Program, Rc<RefCell<Pool>>) {
    start_on(2048, &[("out", true), ("also", true), ("in", false)], 64)
}

fn all(files: &mut Program, path: &str) -> Result<String, c_int> {
    let fd = files.open(path.as_bytes(), 0)?;
    let mut said = Vec::new();
    let mut piece = [0; 4096];
    loop {
        let n = files.read(fd, &mut piece)?;
        if n == 0 {
            break;
        }
        said.extend_from_slice(&piece[..n]);
    }
    files.close(fd)?;
    Ok(String::from_utf8_lossy(&said).into_owned())
}

/// `fopen`'s "w", a write and `fclose`.
fn put(files: &mut Program, path: &str, content: &[u8]) -> Result<(), c_int> {
    let fd = files.open(path.as_bytes(), O_WRONLY | O_CREAT | O_TRUNC)?;
    assert_eq!(files.write(fd, content)?, content.len());
    files.close(fd)
}

fn list(files: &mut Program, path: &str) -> Result<Vec<String>, c_int> {
    let fd = files.open(path.as_bytes(), O_DIRECTORY)?;
    let (mut name, mut names) = ([0; 255], Vec::new());
    while let Some((length, folder)) = files.read_folder(fd, &mut name)? {
        names.push(format!("{}{}", String::from_utf8_lossy(&name[..length]), if folder { "/" } else { "" }));
    }
    files.close(fd)?;
    names.sort();
    Ok(names)
}

#[test]
fn what_was_handed_over_is_read_and_nothing_else() {
    let (mut files, _) = start();
    assert_eq!(all(&mut files, "/in/a").unwrap(), "first line\n");
    assert_eq!(all(&mut files, "in/sub/../a").unwrap(), "first line\n");
    for path in ["/secret/s", "/in/../secret/s", "/in/../../in/a", "/.nacre", "/in/none"] {
        assert_eq!(all(&mut files, path), Err(ENOENT), "{path}");
    }
    assert_eq!(all(&mut files, "/in/a/"), Err(ENOTDIR));
    assert_eq!(all(&mut files, "/in/a/b"), Err(ENOTDIR));
    assert_eq!(list(&mut files, "/").unwrap(), ["also/", "in/", "out/"]);
    assert_eq!(list(&mut files, "/in").unwrap(), ["a", "sub/"]);
    assert_eq!(list(&mut files, "/secret"), Err(ENOENT));
    let top = files.stat(b"/").unwrap();
    assert!(top.folder && !top.write);
    let a = files.stat(b"/in/a").unwrap();
    assert_eq!((a.folder, a.bytes, a.write), (false, 11, false));
    assert!(files.stat(b"/out").unwrap().write);
    assert_ne!(a.number, files.stat(b"/in/sub/b").unwrap().number);
    assert_eq!(files.stat(b"/in/a/"), Err(ENOTDIR));
    assert_eq!(files.access(b"/in/a", 4), Ok(()));
    assert_eq!(files.access(b"/in/a", 2), Err(EROFS));
    assert_eq!(files.access(b"/in/a", 1), Err(EACCES));
    assert_eq!(files.access(b"/out", 2 | 1), Ok(()));
}

#[test]
fn a_file_is_made_written_and_read_back() {
    let (mut files, pool) = start();
    put(&mut files, "/out/a", b"one").unwrap();
    assert_eq!(pool.borrow_mut().read("out/a").unwrap(), b"one");
    let fd = files.open(b"/out/a", O_WRONLY | O_CREAT | O_APPEND).unwrap();
    assert_eq!(files.write(fd, b" two"), Ok(4));
    assert_eq!(files.read(fd, &mut [0; 4]), Err(EBADF));
    files.close(fd).unwrap();
    assert_eq!(all(&mut files, "/out/a").unwrap(), "one two");
    put(&mut files, "/out/a", b"3").unwrap();
    assert_eq!(all(&mut files, "/out/a").unwrap(), "3");
    // Past the end, and back.
    let fd = files.open(b"/out/a", O_RDWR).unwrap();
    assert_eq!(files.seek(fd, 5, 0), Ok(5));
    assert_eq!(files.write(fd, b"end"), Ok(3));
    assert_eq!(files.seek(fd, -8, 2), Ok(0));
    let mut said = [9; 16];
    assert_eq!(files.read(fd, &mut said), Ok(8));
    assert_eq!(&said[..8], b"3\0\0\0\0end");
    assert_eq!(files.seek(fd, -1, 0), Err(EINVAL));
    assert_eq!(files.truncate(fd, 1), Ok(()));
    assert_eq!(files.truncate(fd, -1), Err(EINVAL));
    assert_eq!(files.fstat(fd).unwrap().bytes, 1);
    assert_eq!(files.sync(fd), Ok(()));
    files.close(fd).unwrap();
    assert_eq!(files.close(fd), Err(EBADF));
    assert_eq!(files.open(b"/out/a", O_CREAT | O_EXCL | O_WRONLY), Err(EEXIST));
    assert_eq!(files.open(b"/out", O_WRONLY), Err(EISDIR));
    assert_eq!(files.open(b"/out/new/", O_CREAT | O_WRONLY), Err(EISDIR));
    assert_eq!(files.open(b"/out/none/new", O_CREAT | O_WRONLY), Err(ENOENT));
    assert_eq!(files.open(b"/out/a/new", O_CREAT | O_WRONLY), Err(ENOTDIR));
    // More than one request carries: whole.
    let big = vec![b'x'; 3 * BUFFER + 17];
    put(&mut files, "/out/big", &big).unwrap();
    assert_eq!(files.stat(b"/out/big").unwrap().bytes, big.len() as u64);
    assert_eq!(all(&mut files, "/out/big").unwrap().len(), big.len());
}

/// An ordinary write must not depend on one large transaction.
#[test]
fn writing_uses_no_transaction() {
    let (mut files, pool) = start();
    put(&mut files, "/out/big", &vec![1; 4 * BUFFER]).unwrap();
    files.make_folder(b"/out/d").unwrap();
    files.rename(b"/out/big", b"/out/d/big").unwrap();
    files.remove(b"/out/d/big", None).unwrap();
    assert!(!pool.borrow().asked.contains(&op::BEGIN));
}

#[test]
fn what_was_not_handed_over_to_be_written_is_not_changed() {
    let (mut files, pool) = start();
    put(&mut files, "/out/a", b"mine").unwrap();
    assert_eq!(files.open(b"/in/a", O_WRONLY), Err(EROFS));
    assert_eq!(files.open(b"/in/a", O_TRUNC), Err(EROFS));
    assert_eq!(files.open(b"/in/new", O_CREAT | O_WRONLY), Err(EROFS));
    assert_eq!(files.open(b"/new", O_CREAT | O_WRONLY), Err(ENOENT));
    assert_eq!(files.open(b"/out/../secret/s", O_CREAT | O_WRONLY), Err(ENOENT));
    assert_eq!(files.open(b"/.nacre/shells", O_CREAT | O_WRONLY), Err(ENOENT));
    assert_eq!(files.remove(b"/in/a", None), Err(EROFS));
    assert_eq!(files.make_folder(b"/in/d"), Err(EROFS));
    assert_eq!(files.rename(b"/out/a", b"/in/a2"), Err(EROFS));
    assert_eq!(files.rename(b"/in/a", b"/out/a2"), Err(EROFS));
    assert_eq!(files.rename(b"/out/a", b"/secret/a"), Err(ENOENT));
    // The folder handed over itself.
    assert_eq!(files.remove(b"/out", Some(true)), Err(EROFS));
    assert_eq!(files.rename(b"/out", b"/also/out"), Err(EROFS));
    assert_eq!(files.rename(b"/also", b"/out/also"), Err(EROFS));
    assert_eq!(files.make_folder(b"/out"), Err(EEXIST));
    assert_eq!(files.make_folder(b"/"), Err(EEXIST));
    let fd = files.open(b"/in/a", 0).unwrap();
    assert_eq!(files.write(fd, b"x"), Err(EBADF));
    assert_eq!(files.truncate(fd, 0), Err(EBADF));
    files.close(fd).unwrap();
    let mut pool = pool.borrow_mut();
    assert_eq!(pool.read("in/a").unwrap(), b"first line\n");
    assert_eq!(pool.read("secret/s").unwrap(), b"no\n");
    assert_eq!(pool.read("out/a").unwrap(), b"mine");
}

#[test]
fn folders_and_names() {
    let (mut files, pool) = start();
    put(&mut files, "/out/a", b"one").unwrap();
    files.make_folder(b"/out/d").unwrap();
    assert_eq!(files.make_folder(b"/out/d"), Err(EEXIST));
    files.rename(b"/out/a", b"/out/d/a").unwrap();
    assert_eq!(list(&mut files, "/out/d").unwrap(), ["a"]);
    // Between two folders handed over to be written.
    files.rename(b"/out/d", b"/also/d").unwrap();
    assert_eq!(list(&mut files, "/also").unwrap(), ["d/"]);
    // Over a file that is there.
    put(&mut files, "/also/b", b"bee").unwrap();
    files.rename(b"/also/b", b"/also/d/a").unwrap();
    assert_eq!(all(&mut files, "/also/d/a").unwrap(), "bee");
    assert_eq!(all(&mut files, "/also/b"), Err(ENOENT));
    assert_eq!(files.remove(b"/also/d", Some(true)), Err(ENOTEMPTY));
    assert_eq!(files.remove(b"/also/d", Some(false)), Err(EISDIR));
    assert_eq!(files.remove(b"/also/d/a", Some(true)), Err(ENOTDIR));
    assert_eq!(files.remove(b"/also/d/a/", None), Err(ENOTDIR));
    files.make_folder(b"/out/e").unwrap();
    assert_eq!(files.rename(b"/out/e", b"/out/e/f"), Err(EINVAL));
    assert_eq!(files.rename(b"/out/e", b"/out/e"), Ok(()));
    assert_eq!(files.rename(b"/also/d/a", b"/out/e"), Err(EISDIR));
    assert_eq!(files.rename(b"/out/e", b"/also/d/a"), Err(ENOTDIR));
    assert_eq!(files.rename(b"/out/e", b"/also/d"), Err(ENOTEMPTY));
    assert_eq!(files.rename(b"/out/none", b"/out/x"), Err(ENOENT));
    files.remove(b"/also/d/a", None).unwrap();
    // Over an empty folder.
    files.rename(b"/out/e", b"/also/d").unwrap();
    assert_eq!(list(&mut files, "/out").unwrap(), Vec::<String>::new());
    files.remove(b"/also/d", None).unwrap();
    assert_eq!(files.remove(b"/also/d", None), Err(ENOENT));
    assert_eq!(pool.borrow_mut().read("also/d/a"), None);
}

#[test]
fn a_file_removed_or_replaced_while_open_is_read_until_closed() {
    let (mut files, pool) = start();
    put(&mut files, "/out/a", b"bee").unwrap();
    let first = files.open(b"/out/a", 0).unwrap();
    let second = files.open(b"/out/a", 0).unwrap();
    files.remove(b"/out/a", Some(false)).unwrap();
    assert_eq!(all(&mut files, "/out/a"), Err(ENOENT));
    assert_eq!(list(&mut files, "/out").unwrap(), [".unlinked-0"]);
    let mut said = [0; 8];
    assert_eq!(files.read(first, &mut said), Ok(3));
    files.close(first).unwrap();
    assert_eq!(list(&mut files, "/out").unwrap(), [".unlinked-0"]);
    assert_eq!(files.read(second, &mut said), Ok(3));
    files.close(second).unwrap();
    assert_eq!(list(&mut files, "/out").unwrap(), Vec::<String>::new());
    // Replaced by a rename.
    put(&mut files, "/out/x", b"old").unwrap();
    put(&mut files, "/out/y", b"new").unwrap();
    let old = files.open(b"/out/x", 0).unwrap();
    files.rename(b"/out/y", b"/out/x").unwrap();
    assert_eq!(all(&mut files, "/out/x").unwrap(), "new");
    assert_eq!(files.read(old, &mut said), Ok(3));
    assert_eq!(&said[..3], b"old");
    files.close(old).unwrap();
    assert_eq!(list(&mut files, "/out").unwrap(), ["x"]);
    // Removed while open, its folder moved, and the program ends.
    files.make_folder(b"/out/d").unwrap();
    put(&mut files, "/out/d/z", b"z").unwrap();
    files.open(b"/out/d/z", 0).unwrap();
    files.remove(b"/out/d/z", None).unwrap();
    files.rename(b"/out/d", b"/also/d").unwrap();
    files.close_all();
    assert_eq!(list(&mut files, "/also/d").unwrap(), Vec::<String>::new());
    assert_eq!(pool.borrow_mut().read("out/x").unwrap(), b"new");
}

/// A kept file is written in place, and neither removed, replaced nor moved,
/// open or not.
#[test]
fn a_kept_file_stays_under_its_name() {
    let (mut files, pool) = start();
    put(&mut files, "/out/deed", b"one").unwrap();
    put(&mut files, "/out/new", b"new").unwrap();
    {
        let mut pool = pool.borrow_mut();
        let handle = pool.ok(op::LOOKUP, [ROOT_HANDLE, 0, 8, 0], b"out/deed").0[0];
        pool.ok(op::SET_NEVER_PURGE, [handle, 0, 1, 0], &[]);
    }
    put(&mut files, "/out/deed", b"two").unwrap();
    for held in [false, true] {
        let fd = held.then(|| files.open(b"/out/deed", 0).unwrap());
        assert_eq!(files.remove(b"/out/deed", None), Err(EPERM), "held {held}");
        assert_eq!(files.rename(b"/out/new", b"/out/deed"), Err(EPERM), "held {held}");
        assert_eq!(files.rename(b"/out/deed", b"/out/aside"), Err(EPERM), "held {held}");
        if let Some(fd) = fd {
            files.close(fd).unwrap();
        }
    }
    assert_eq!(list(&mut files, "/out").unwrap(), ["deed", "new"]);
    assert_eq!(all(&mut files, "/out/deed").unwrap(), "two");
}

#[test]
fn the_descriptors_run_out_and_the_handles_go_back() {
    let (mut files, _) = start();
    for _ in 0..100 {
        assert_eq!(all(&mut files, "/in/sub/b").unwrap(), "deeper\n");
        files.stat(b"/in/a").unwrap();
        assert_eq!(files.open(b"/in/a", O_WRONLY), Err(EROFS));
        put(&mut files, "/out/a", b"x").unwrap();
        files.remove(b"/out/a", None).unwrap();
        files.make_folder(b"/out/d").unwrap();
        files.rename(b"/out/d", b"/also/d").unwrap();
        files.remove(b"/also/d", None).unwrap();
    }
    for _ in 0..OPEN {
        files.open(b"/in/a", 0).unwrap();
    }
    assert_eq!(files.open(b"/in/a", 0), Err(EMFILE));
}

/// A full drive gives `ENOSPC`, not a broken file.
#[test]
fn a_full_space_keeps_what_was_written_before() {
    let (mut files, pool) = start_on(2048, &[("out", true)], 1);
    let fd = files.open(b"/out/a", O_CREAT | O_WRONLY).unwrap();
    let piece = vec![7; BUFFER];
    let mut written = 0;
    let said = loop {
        match files.write(fd, &piece) {
            Ok(n) => written += n,
            Err(error) => break error,
        }
        assert!(written <= 2 << 20, "the space held nothing back");
    };
    assert_eq!(said, ENOSPC);
    assert!(written > 0 && written <= 1 << 20);
    assert_eq!(files.fstat(fd).unwrap().bytes, written as u64);
    assert_eq!(files.sync(fd), Ok(()));
    files.close(fd).unwrap();
    files.remove(b"/out/a", None).unwrap();
    // The shell's own writing goes on.
    pool.borrow_mut().put("out/mine", &piece);
}

/// A flush the drive refuses, after which the service opens the pool again.
fn lose_the_tail(pool: &Rc<RefCell<Pool>>) {
    let mut pool = pool.borrow_mut();
    let shell = pool.shell;
    pool.service.fs().unwrap().device_mut().fail_flushes_after = Some(0);
    assert_eq!(pool.call(shell, op::SYNC, [0; 4], &[]).0, status::FAILED);
    pool.service.fs().unwrap().device_mut().fail_flushes_after = None;
}

/// `fsync` says it if a change may have been lost, once on each descriptor
/// that is open: asked about the change, or after another has been made in the
/// pool that was opened again. A file that was written and closed is said of
/// when it is opened again; one opened afterwards that was not, is not.
#[test]
fn a_pool_opened_again_is_told_by_fsync() {
    for more in [false, true] {
        let (mut files, pool) = start();
        put(&mut files, "/out/a", b"kept").unwrap();
        put(&mut files, "/also/b", b"kept").unwrap();
        for path in ["/out/untouched", "/out/closed", "/out/tmp"] {
            put(&mut files, path, b"kept").unwrap();
        }
        let a = files.open(b"/out/a", O_RDWR).unwrap();
        let b = files.open(b"/also/b", O_RDWR).unwrap();
        assert_eq!((files.sync(a), files.sync(b)), (Ok(()), Ok(())));
        files.write(a, b"gone").unwrap();
        files.write(b, b"gone").unwrap();
        put(&mut files, "/out/closed", b"gone").unwrap();
        put(&mut files, "/out/tmp", b"gone").unwrap();
        files.rename(b"/out/tmp", b"/out/renamed").unwrap();
        let folder = files.open(b"/out", O_DIRECTORY).unwrap();
        lose_the_tail(&pool);
        if more {
            files.write(a, b"last").unwrap();
        }
        assert_eq!(files.sync(a), Err(EIO), "{more}");
        assert_eq!(files.sync(a), Ok(()), "{more}");
        assert_eq!(files.sync(b), Err(EIO), "{more}: the other file's loss was not said");
        assert_eq!(files.sync(b), Ok(()), "{more}");
        assert_eq!(files.sync(folder), Err(EIO), "{more}");
        // The rename was lost too: the file is under its old name again.
        assert_eq!(files.open(b"/out/renamed", 0), Err(ENOENT), "{more}");
        for path in [&b"/out/closed"[..], b"/out/tmp"] {
            let again = files.open(path, 0).unwrap();
            assert_eq!(files.sync(again), Err(EIO), "{more}: closed and opened again");
            assert_eq!(files.sync(again), Ok(()), "{more}");
            files.close(again).unwrap();
            // It has been said of that file.
            let third = files.open(path, 0).unwrap();
            assert_eq!(files.sync(third), Ok(()), "{more}");
            files.close(third).unwrap();
        }
        let new = files.open(b"/out/untouched", 0).unwrap();
        assert_eq!(files.sync(new), Ok(()), "{more}: nothing of it was lost");
    }
}

/// More files changed and not synced than are remembered: one opened again is
/// told rather than not.
#[test]
fn a_file_no_longer_remembered_is_told_of_a_loss() {
    let (mut files, pool) = start();
    for n in 0..100 {
        put(&mut files, &format!("/out/{n}"), b"x").unwrap();
    }
    let kept = files.open(b"/out/99", 0).unwrap();
    // On the drive, so that the files are there afterwards: by the shell, as
    // the program asked nothing.
    {
        let mut pool = pool.borrow_mut();
        pool.ok(op::SYNC, [0; 4], &[]);
    }
    put(&mut files, "/also/later", b"x").unwrap();
    lose_the_tail(&pool);
    assert_eq!(files.sync(kept), Err(EIO));
    let first = files.open(b"/out/0", 0).unwrap();
    assert_eq!(files.sync(first), Err(EIO));
    assert_eq!(files.sync(first), Ok(()));
}

#[test]
fn a_session_taken_away_is_an_error_and_not_another_file() {
    let (mut files, pool) = start();
    let fd = files.open(b"/in/a", 0).unwrap();
    {
        let mut pool = pool.borrow_mut();
        let by = SHELL;
        assert_ne!(pool.service.end_made_by(by), 0);
    }
    assert_eq!(files.read(fd, &mut [0; 4]), Err(EIO));
    assert_eq!(files.open(b"/in/a", 0), Err(EIO));
    assert_eq!(files.close(fd), Ok(()));
}

/// A file handed over as memory, as a stick's is, beside the folders.
#[test]
fn a_single_file_is_read_only() {
    let (mut files, _) = start();
    files.add_file(b"/stick/words", b"alpha\n");
    assert_eq!(all(&mut files, "/stick/words").unwrap(), "alpha\n");
    assert_eq!(files.open(b"/stick/words", O_WRONLY), Err(EROFS));
    assert_eq!(files.remove(b"/stick/words", None), Err(EROFS));
    assert_eq!(files.rename(b"/stick/words", b"/out/words"), Err(EROFS));
    // The folder that is only on the way to it takes no new name.
    assert_eq!(files.make_folder(b"/stick/d"), Err(ENOENT));
    assert_eq!(list(&mut files, "/stick").unwrap(), ["words"]);
    assert_eq!(list(&mut files, "/").unwrap(), ["also/", "in/", "out/", "stick/"]);
}

/// What is written inside what is read is written; the folder itself is not
/// renamed from outside it.
#[test]
fn a_folder_to_write_inside_one_to_read() {
    let (mut files, _) = start_on(2048, &[("in", false), ("in/sub", true)], 64);
    put(&mut files, "/in/sub/n", b"n").unwrap();
    assert_eq!(files.open(b"/in/n", O_CREAT | O_WRONLY), Err(EROFS));
    assert_eq!(files.rename(b"/in/sub/n", b"/in/n"), Err(EROFS));
    assert_eq!(files.rename(b"/in/sub", b"/in/sub2"), Err(EROFS));
    assert_eq!(files.remove(b"/in/sub", None), Err(EROFS));
}

/// More written without a sync than the pool holds of committed content that
/// is not yet on the drive: it is all there, and `fsync` answers.
#[test]
fn much_written_without_a_sync_is_all_there() {
    let (mut files, _) = start_on(8192, &[("out", true)], 16);
    let content: Vec<u8> = (0..6 << 20).map(|i| (i / 65536 + i) as u8).collect();
    let fd = files.open(b"/out/bulk", O_WRONLY | O_CREAT).unwrap();
    for piece in content.chunks(BUFFER) {
        assert_eq!(files.write(fd, piece), Ok(piece.len()));
    }
    assert_eq!(files.sync(fd), Ok(()));
    files.close(fd).unwrap();
    let fd = files.open(b"/out/bulk", 0).unwrap();
    let (mut read, mut piece) = (Vec::new(), vec![0; BUFFER]);
    loop {
        let n = files.read(fd, &mut piece).unwrap();
        if n == 0 {
            break;
        }
        read.extend_from_slice(&piece[..n]);
    }
    assert!(read == content);
}

/// A file that this `open` made has nothing lost, however many others are no
/// longer remembered.
#[test]
fn a_file_made_after_a_loss_is_not_told_of_it() {
    let (mut files, pool) = start();
    for n in 0..100 {
        put(&mut files, &format!("/out/{n}"), b"x").unwrap();
    }
    let kept = files.open(b"/out/99", 0).unwrap();
    pool.borrow_mut().ok(op::SYNC, [0; 4], &[]);
    put(&mut files, "/also/later", b"x").unwrap();
    lose_the_tail(&pool);
    assert_eq!(files.sync(kept), Err(EIO));
    let new = files.open(b"/also/journal", O_WRONLY | O_CREAT).unwrap();
    files.write(new, b"y").unwrap();
    assert_eq!(files.sync(new), Ok(()));
}

/// A write of several pieces that loses the session after the first: the file,
/// closed and opened again, is still told.
#[test]
fn a_write_cut_by_a_lost_session_is_told_when_the_file_is_opened_again() {
    let (mut files, pool) = start();
    let fd = files.open(b"/out/big", O_WRONLY | O_CREAT).unwrap();
    assert_eq!(files.sync(fd), Ok(()));
    pool.borrow_mut().lose_write = Some(1);
    assert_eq!(files.write(fd, &vec![7; 3 * BUFFER]), Ok(BUFFER));
    files.close(fd).unwrap();
    let again = files.open(b"/out/big", 0).unwrap();
    assert_eq!(files.sync(again), Err(EIO));
    assert_eq!(files.sync(again), Ok(()));
}

/// What the shell would remove if the program ended now.
fn noted(files: &Program) -> Vec<String> {
    nacre_posix::notes::read(files.notes(), &[true; 8]).iter().map(|note| note.path.to_string()).collect()
}

#[test]
fn a_hidden_file_is_noted_while_it_is_there() {
    let (mut files, _pool) = start();
    files.set_notes(Box::leak(Box::new([0; nacre_posix::notes::BYTES])));
    files.make_folder(b"/out/d").unwrap();
    // A user's file of such a name is never noted.
    put(&mut files, "/out/d/.unlinked-0", b"mine").unwrap();
    put(&mut files, "/out/d/a", b"a").unwrap();
    let a = files.open(b"/out/d/a", 0).unwrap();
    assert!(noted(&files).is_empty());
    files.remove(b"/out/d/a", Some(false)).unwrap();
    assert_eq!(noted(&files), ["d/.unlinked-1"]);
    // The note goes with a folder that is renamed, and stays when it is not.
    assert!(files.rename(b"/out/d", b"/out/d/e").is_err());
    assert_eq!(noted(&files), ["d/.unlinked-1"]);
    files.rename(b"/out/d", b"/out/e").unwrap();
    assert_eq!(noted(&files), ["e/.unlinked-1"]);
    files.close(a).unwrap();
    assert!(noted(&files).is_empty());
    assert_eq!(all(&mut files, "/out/e/.unlinked-0").unwrap(), "mine");
    // Replaced while open, and then removed by its hidden name.
    put(&mut files, "/out/b", b"old").unwrap();
    put(&mut files, "/out/c", b"new").unwrap();
    let b = files.open(b"/out/b", 0).unwrap();
    files.rename(b"/out/c", b"/out/b").unwrap();
    assert_eq!(noted(&files), [".unlinked-0"]);
    files.remove(b"/out/.unlinked-0", Some(false)).unwrap();
    assert!(noted(&files).is_empty());
    let _ = files.close(b);
}
