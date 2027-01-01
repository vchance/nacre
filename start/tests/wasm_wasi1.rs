//! WASI 0.1 of the WebAssembly runner (`wasm/engine/src/wasi1.rs`), against a guest that is the attacker: wrong pointers, lengths and
//! iovecs, paths that leave, rights that widen, descriptors that are not there. The files of the runner are included, so what is tested is
//! what the runner has: they need `alloc` and nothing else (no Wasmtime). The service is a small file system in memory.
extern crate alloc;

#[path = "../../wasm/engine/src/path.rs"]
mod path;
#[path = "../../wasm/engine/src/text.rs"]
mod text;
#[path = "../../wasm/engine/src/tree.rs"]
mod tree;
#[path = "../../wasm/engine/src/volume.rs"]
mod volume;
#[path = "../../wasm/engine/src/wasi1.rs"]
mod wasi1;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

use volume::{Entry, Errno, Root, Stat, Volume};
use wasi1::{Host, Io, Mem, Polled, e, rights};

// ---- A service in memory ------------------------------------------------------------------------------------------------------

struct Node {
    parent: u64,
    name: String,
    folder: bool,
    data: Vec<u8>,
}

#[derive(Default)]
struct State {
    nodes: BTreeMap<u64, Node>,
    next: u64,
}

#[derive(Clone)]
struct Fake(Arc<Mutex<State>>);

impl Fake {
    fn new() -> Fake {
        let mut s = State { next: 2, ..State::default() };
        s.nodes.insert(1, Node { parent: 0, name: String::new(), folder: true, data: Vec::new() });
        Fake(Arc::new(Mutex::new(s)))
    }

    fn add(&self, path: &str, data: &[u8]) {
        let mut v = self.clone();
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
        let parent = if dir.is_empty() { 1 } else { v.lookup(1, dir).unwrap() };
        let h = v.create(parent, name, data.is_empty() && path.ends_with('/')).unwrap();
        v.write(h, 0, data).unwrap();
    }

    fn child(s: &State, dir: u64, name: &str) -> Option<u64> {
        s.nodes.iter().find(|(_, n)| n.parent == dir && n.name == name).map(|(id, _)| *id)
    }

    fn bytes(&self, path: &str) -> Option<Vec<u8>> {
        let mut v = self.clone();
        let h = v.lookup(1, path).ok()?;
        self.0.lock().unwrap().nodes.get(&h).map(|n| n.data.clone())
    }
}

impl Volume for Fake {
    fn lookup(&mut self, dir: u64, path: &str) -> Result<u64, Errno> {
        let s = self.0.lock().unwrap();
        let mut at = dir;
        for name in path.split('/') {
            if !s.nodes.get(&at).ok_or(Errno::BadDescriptor)?.folder {
                return Err(Errno::NotDirectory);
            }
            at = Fake::child(&s, at, name).ok_or(Errno::NoEntry)?;
        }
        Ok(at)
    }
    fn stat(&mut self, h: u64) -> Result<Stat, Errno> {
        let s = self.0.lock().unwrap();
        let n = s.nodes.get(&h).ok_or(Errno::BadDescriptor)?;
        Ok(Stat { folder: n.folder, size: n.data.len() as u64, links: 1, created: 1 })
    }
    fn create(&mut self, dir: u64, name: &str, folder: bool) -> Result<u64, Errno> {
        let mut s = self.0.lock().unwrap();
        if Fake::child(&s, dir, name).is_some() {
            return Err(Errno::Exist);
        }
        let id = s.next;
        s.next += 1;
        s.nodes.insert(id, Node { parent: dir, name: name.to_string(), folder, data: Vec::new() });
        Ok(id)
    }
    fn read(&mut self, f: u64, offset: u64, into: &mut [u8]) -> Result<usize, Errno> {
        let s = self.0.lock().unwrap();
        let d = &s.nodes.get(&f).ok_or(Errno::BadDescriptor)?.data;
        let from = (offset as usize).min(d.len());
        let n = into.len().min(d.len() - from);
        into[..n].copy_from_slice(&d[from..from + n]);
        Ok(n)
    }
    fn write(&mut self, f: u64, offset: u64, data: &[u8]) -> Result<(), Errno> {
        let mut s = self.0.lock().unwrap();
        let d = &mut s.nodes.get_mut(&f).ok_or(Errno::BadDescriptor)?.data;
        let end = offset as usize + data.len();
        if d.len() < end {
            d.resize(end, 0);
        }
        d[offset as usize..end].copy_from_slice(data);
        Ok(())
    }
    fn append(&mut self, f: u64, data: &[u8]) -> Result<(), Errno> {
        let mut s = self.0.lock().unwrap();
        s.nodes.get_mut(&f).ok_or(Errno::BadDescriptor)?.data.extend_from_slice(data);
        Ok(())
    }
    fn truncate(&mut self, f: u64, size: u64) -> Result<(), Errno> {
        let mut s = self.0.lock().unwrap();
        s.nodes.get_mut(&f).ok_or(Errno::BadDescriptor)?.data.resize(size as usize, 0);
        Ok(())
    }
    fn remove(&mut self, dir: u64, name: &str) -> Result<(), Errno> {
        let mut s = self.0.lock().unwrap();
        let id = Fake::child(&s, dir, name).ok_or(Errno::NoEntry)?;
        if s.nodes.values().any(|n| n.parent == id) {
            return Err(Errno::NotEmpty);
        }
        s.nodes.remove(&id);
        Ok(())
    }
    fn rename(&mut self, from: u64, name: &str, to: u64, new: &str) -> Result<(), Errno> {
        let mut s = self.0.lock().unwrap();
        let id = Fake::child(&s, from, name).ok_or(Errno::NoEntry)?;
        let n = s.nodes.get_mut(&id).unwrap();
        n.parent = to;
        n.name = new.to_string();
        Ok(())
    }
    fn rename_over(&mut self, from: u64, name: &str, to: u64, new: &str) -> Result<(), Errno> {
        let old = Fake::child(&self.0.lock().unwrap(), to, new);
        if let Some(old) = old {
            self.0.lock().unwrap().nodes.remove(&old);
        }
        self.rename(from, name, to, new)
    }
    fn list(&mut self, dir: u64, after: &[u8], most: usize) -> Result<(Vec<Entry>, Option<Vec<u8>>), Errno> {
        let s = self.0.lock().unwrap();
        let mut all: Vec<(&String, bool)> = s.nodes.values().filter(|n| n.parent == dir).map(|n| (&n.name, n.folder)).collect();
        all.sort();
        let rest: Vec<_> = all.into_iter().filter(|(n, _)| n.as_bytes() > after).collect();
        let more = rest.len() > most;
        let shown: Vec<Entry> = rest.into_iter().take(most).map(|(n, folder)| Entry { name: n.clone(), folder }).collect();
        let next = if more { shown.last().map(|e| e.name.clone().into_bytes()) } else { None };
        Ok((shown, next))
    }
    fn sync(&mut self) -> Result<(), Errno> {
        Ok(())
    }
    fn release(&mut self, _: u64) {}
}

// ---- The program's side -------------------------------------------------------------------------------------------------------

static OUT: Mutex<Vec<u8>> = Mutex::new(Vec::new());
static NOTICES: Mutex<Vec<String>> = Mutex::new(Vec::new());
static NOW: AtomicU64 = AtomicU64::new(1000);
/// The statics above are shared: a test that reads them holds this for its whole length.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn alone() -> std::sync::MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn out(b: &[u8]) -> bool {
    OUT.lock().unwrap().extend_from_slice(b);
    true
}
fn input(b: &mut [u8]) -> Option<usize> {
    let n = b.len().min(3);
    b[..n].copy_from_slice(&b"abc"[..n]);
    Some(n)
}
fn now() -> u64 {
    NOW.load(SeqCst)
}
/// The fake generator: what it fills is 7, and it fails while `NO_GENERATOR` is set. It counts what it was asked for.
static NO_GENERATOR: AtomicBool = AtomicBool::new(false);
static DRAWN: AtomicU64 = AtomicU64::new(0);
fn random(b: &mut [u8]) -> bool {
    if NO_GENERATOR.load(SeqCst) {
        return false;
    }
    DRAWN.fetch_add(b.len() as u64, SeqCst);
    b.fill(7);
    true
}
fn notice(line: &str) {
    NOTICES.lock().unwrap().push(line.to_string());
}

fn host(fake: &Fake, roots: &[(&str, bool)]) -> Host {
    // The service's folders 1, 2, ...: one for each root.
    {
        let mut s = fake.0.lock().unwrap();
        for id in 2..=roots.len() as u64 {
            s.nodes.entry(id).or_insert(Node { parent: 0, name: format!("root{id}"), folder: true, data: Vec::new() });
            s.next = s.next.max(id + 1);
        }
    }
    let roots = roots.iter().enumerate().map(|(n, (name, write))| Root { name: name.to_string(), handle: n as u64 + 1, write: *write }).collect();
    let io = Io { name: "t".into(), args: vec!["t".into(), "x".into()], env: vec![("A".into(), "b".into())], out, err: out, input, now, random, notice };
    Host::new(Box::new(fake.clone()), roots, io).unwrap()
}

fn text(m: &mut [u8], at: u32, s: &str) -> (u32, u32) {
    m[at as usize..at as usize + s.len()].copy_from_slice(s.as_bytes());
    (at, s.len() as u32)
}

fn u32_at(m: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(m[at..at + 4].try_into().unwrap())
}

const SIZE: usize = 65536;

/// Opens `name` below fd 3 (for reading, or writing with `write`); the new fd.
fn open(h: &mut Host, m: &mut Vec<u8>, name: &str, oflags: u32, rights_base: u64) -> Result<u32, u16> {
    let p = text(m, 4000, name);
    h.path_open(&mut Mem(m), 3, p, (oflags, 0), rights_base, 100)?;
    Ok(u32_at(m, 100))
}

/// As `open`, with the `fdflags` a program asks for.
fn open_flagged(h: &mut Host, m: &mut Vec<u8>, name: &str, oflags: u32, fdflags: u32) -> Result<u32, u16> {
    let p = text(m, 4000, name);
    h.path_open(&mut Mem(m), 3, p, (oflags, fdflags), rights::FD_READ | rights::FD_READDIR, 100)?;
    Ok(u32_at(m, 100))
}

#[test]
fn a_folder_is_opened_as_wasi_libc_opens_it_and_a_promise_about_the_disk_is_not_swallowed() {
    let _alone = alone();
    let fake = Fake::new();
    fake.add("a", b"x");
    let mut h = host(&fake, &[("/in", false)]);
    let mut v = vec![0u8; SIZE];
    // `opendir` asks for O_RDONLY | O_NONBLOCK | O_DIRECTORY: NONBLOCK changes nothing here and is reported back as set.
    let dir = open_flagged(&mut h, &mut v, ".", 2, 4).unwrap();
    assert_eq!(h.fd_fdstat_get(&mut Mem(&mut v), dir, 200), Ok(()));
    assert_eq!(u16::from_le_bytes(v[202..204].try_into().unwrap()), 4);
    assert_eq!(h.fd_readdir(&mut Mem(&mut v), dir, 1000, 200, 0, 4), Ok(()));
    assert!(u32_at(&v, 4) > 24);
    let file = open_flagged(&mut h, &mut v, "a", 0, 4).unwrap();
    assert_eq!(h.fd_fdstat_set_flags(file, 0), Ok(()));
    assert_eq!(h.fd_fdstat_get(&mut Mem(&mut v), file, 200), Ok(()));
    assert_eq!(u16::from_le_bytes(v[202..204].try_into().unwrap()), 0);
    assert_eq!(h.fd_fdstat_set_flags(file, 4), Ok(()));
    // DSYNC, RSYNC and SYNC are promises about what is on the disk: refused, at the open and at the set.
    for flag in [2u32, 8, 16] {
        assert_eq!(open_flagged(&mut h, &mut v, "a", 0, flag), Err(e::NOTSUP), "fdflags {flag}");
        assert_eq!(open_flagged(&mut h, &mut v, "a", 0, 4 | flag), Err(e::NOTSUP), "fdflags {flag} with nonblock");
        assert_eq!(h.fd_fdstat_set_flags(file, flag), Err(e::NOTSUP), "set {flag}");
    }
    // A bit that is no flag at all.
    assert_eq!(open_flagged(&mut h, &mut v, "a", 0, 32), Err(e::INVAL));
}

#[test]
fn every_pointer_is_checked() {
    let _alone = alone();
    let fake = Fake::new();
    let mut h = host(&fake, &[("/in", true)]);
    let mut v = vec![0u8; SIZE];
    let m = &mut Mem(&mut v);
    let top = SIZE as u32;
    for bad in [top, top - 3, u32::MAX, u32::MAX - 2, top + 1] {
        assert_eq!(h.args_sizes_get(m, bad, 0), Err(e::FAULT));
        assert_eq!(h.args_sizes_get(m, 0, bad), Err(e::FAULT));
        assert_eq!(h.args_get(m, bad, 0), Err(e::FAULT));
        assert_eq!(h.args_get(m, 0, bad), Err(e::FAULT));
        assert_eq!(h.environ_get(m, bad, 0), Err(e::FAULT));
        assert_eq!(h.clock_time_get(m, 1, 0, bad), Err(e::FAULT));
        assert_eq!(h.clock_res_get(m, 1, bad), Err(e::FAULT));
        assert_eq!(h.fd_fdstat_get(m, 1, bad), Err(e::FAULT));
        assert_eq!(h.fd_filestat_get(m, 1, bad), Err(e::FAULT));
        assert_eq!(h.fd_prestat_get(m, 3, bad), Err(e::FAULT));
        assert_eq!(h.fd_tell(m, 3, bad), Err(e::FAULT));
        assert_eq!(h.fd_seek(m, 3, 0, 0, bad), Err(e::FAULT));
        assert_eq!(h.random_get(m, bad, 16), Err(e::FAULT));
        assert_eq!(h.fd_write(m, 1, bad, 1, 0, None), Err(e::FAULT));
        assert_eq!(h.fd_write(m, 1, 0, 1, bad, None), Err(e::FAULT));
        assert_eq!(h.fd_read(m, 0, bad, 1, 0, None), Err(e::FAULT));
        assert_eq!(h.path_filestat_get(m, 3, 0, (bad, 8), 0), Err(e::FAULT));
        assert_eq!(h.path_create_directory(m, 3, (bad, 8)), Err(e::FAULT));
        assert_eq!(h.path_open(m, 3, (bad, 8), (0, 0), 0, 0), Err(e::FAULT));
    }
    // A length that runs off the end, or wraps.
    assert_eq!(h.random_get(m, 16, u32::MAX), Err(e::FAULT));
    assert_eq!(h.random_get(m, top - 8, 16), Err(e::FAULT));
    assert_eq!(h.fd_prestat_dir_name(m, 3, top - 2, 3), Err(e::FAULT));
    assert_eq!(h.path_create_directory(m, 3, (top - 2, 5)), Err(e::FAULT));
    assert_eq!(h.fd_readdir(m, 3, top - 8, 64, 0, 0), Err(e::FAULT));
    assert_eq!(h.fd_readdir(m, 3, 0, u32::MAX, 0, 0), Err(e::FAULT));
}

#[test]
fn iovecs_are_checked_one_by_one() {
    let _alone = alone();
    let fake = Fake::new();
    let mut h = host(&fake, &[]);
    let mut v = vec![0u8; SIZE];
    // More than the most, or an array that leaves the memory.
    assert_eq!(h.fd_write(&mut Mem(&mut v), 1, 0, 1025, 0, None), Err(e::INVAL));
    assert_eq!(h.fd_write(&mut Mem(&mut v), 1, (SIZE - 16) as u32, 3, 0, None), Err(e::FAULT));
    assert_eq!(h.fd_write(&mut Mem(&mut v), 1, u32::MAX - 7, 1, 0, None), Err(e::FAULT));
    // The second iovec runs off the memory: nothing is said of the first being written twice, the call fails.
    v[0..4].copy_from_slice(&64u32.to_le_bytes());
    v[4..8].copy_from_slice(&2u32.to_le_bytes());
    v[8..12].copy_from_slice(&(SIZE as u32 - 1).to_le_bytes());
    v[12..16].copy_from_slice(&2u32.to_le_bytes());
    assert_eq!(h.fd_write(&mut Mem(&mut v), 1, 0, 2, 100, None), Err(e::FAULT));
    // A length so large that address plus length wraps.
    v[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    v[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(h.fd_write(&mut Mem(&mut v), 1, 0, 2, 100, None), Err(e::FAULT));
    // Zero iovecs write nothing and say 0.
    assert_eq!(h.fd_write(&mut Mem(&mut v), 1, 0, 0, 100, None), Ok(()));
    assert_eq!(u32_at(&v, 100), 0);
    // A good one.
    v[64..66].copy_from_slice(b"hi");
    v[8..12].copy_from_slice(&64u32.to_le_bytes());
    v[12..16].copy_from_slice(&2u32.to_le_bytes());
    OUT.lock().unwrap().clear();
    assert_eq!(h.fd_write(&mut Mem(&mut v), 1, 0, 1, 100, None), Ok(()));
    assert_eq!(u32_at(&v, 100), 2);
    assert_eq!(&*OUT.lock().unwrap(), b"hi");
    // Reading standard input moves what it gave into the first iovec.
    assert_eq!(h.fd_read(&mut Mem(&mut v), 0, 0, 1, 100, None), Ok(()));
    assert_eq!(u32_at(&v, 100), 2);
}

#[test]
fn a_path_never_leaves_its_folder() {
    let _alone = alone();
    let fake = Fake::new();
    fake.add("a.txt", b"hello");
    fake.add(".nacre", b"secret");
    let mut h = host(&fake, &[("/in", false)]);
    let mut v = vec![0u8; SIZE];
    for leaving in ["..", "../x", "a/../b", "/etc/passwd", "/", "./..", "a/.."] {
        assert_eq!(open(&mut h, &mut v, leaving, 0, rights::FD_READ), Err(e::NOTCAPABLE), "{leaving}");
    }
    assert_eq!(open(&mut h, &mut v, ".nacre", 0, rights::FD_READ), Err(e::NOENT));
    assert_eq!(open(&mut h, &mut v, "a\0b", 0, rights::FD_READ), Err(e::INVAL));
    assert_eq!(open(&mut h, &mut v, "", 0, rights::FD_READ), Err(e::NOENT));
    assert_eq!(open(&mut h, &mut v, &"x".repeat(300), 0, rights::FD_READ), Err(e::NAMETOOLONG));
    v[4000] = 0xff;
    assert_eq!(h.path_open(&mut Mem(&mut v), 3, (4000, 1), (0, 0), rights::FD_READ, 100), Err(e::ILSEQ));
    assert_eq!(h.path_open(&mut Mem(&mut v), 3, (0, 100_000), (0, 0), rights::FD_READ, 100), Err(e::NAMETOOLONG));
    // A name that is only like a wall is a name.
    assert_eq!(open(&mut h, &mut v, "..a", 0, rights::FD_READ), Err(e::NOENT));
    // What is there opens, and the bytes are read.
    let fd = open(&mut h, &mut v, "a.txt", 0, rights::FD_READ).unwrap();
    v[0..4].copy_from_slice(&200u32.to_le_bytes());
    v[4..8].copy_from_slice(&64u32.to_le_bytes());
    assert_eq!(h.fd_read(&mut Mem(&mut v), fd, 0, 1, 300, None), Ok(()));
    assert_eq!(u32_at(&v, 300), 5);
    assert_eq!(&v[200..205], b"hello");
    // The same again at the end: 0. Then seek and pread.
    assert_eq!(h.fd_read(&mut Mem(&mut v), fd, 0, 1, 300, None), Ok(()));
    assert_eq!(u32_at(&v, 300), 0);
    assert_eq!(h.fd_seek(&mut Mem(&mut v), fd, -2, 2, 308), Ok(()));
    assert_eq!(v[308], 3);
    assert_eq!(h.fd_seek(&mut Mem(&mut v), fd, -9, 0, 308), Err(e::INVAL));
    assert_eq!(h.fd_read(&mut Mem(&mut v), fd, 0, 1, 300, Some(1)), Ok(()));
    assert_eq!(&v[200..204], b"ello");
}

#[test]
fn a_folder_given_for_reading_changes_nothing() {
    let _alone = alone();
    let fake = Fake::new();
    fake.add("a.txt", b"hello");
    let mut h = host(&fake, &[("/in", false)]);
    let mut v = vec![0u8; SIZE];
    // Asking to write in a folder given for reading is refused at the open (a program may fall back to reading on `rofs`).
    assert_eq!(open(&mut h, &mut v, "a.txt", 0, rights::FD_WRITE | rights::FD_READ), Err(e::ROFS));
    assert_eq!(open(&mut h, &mut v, "new", 1, rights::FD_WRITE), Err(e::NOTCAPABLE));
    assert_eq!(open(&mut h, &mut v, "a.txt", 8, rights::FD_WRITE), Err(e::ROFS));
    let p = text(&mut v, 4000, "d");
    assert_eq!(h.path_create_directory(&mut Mem(&mut v), 3, p), Err(e::NOTCAPABLE));
    let (a, b) = (text(&mut v, 4000, "a.txt"), text(&mut v, 4100, "b"));
    assert_eq!(h.path_unlink_file(&mut Mem(&mut v), 3, a), Err(e::NOTCAPABLE));
    assert_eq!(h.path_rename(&mut Mem(&mut v), 3, a, 3, b), Err(e::NOTCAPABLE));
    // A file opened for reading cannot be written, whatever the bits asked for were.
    let fd = open(&mut h, &mut v, "a.txt", 0, rights::FD_READ).unwrap();
    v[0..4].copy_from_slice(&200u32.to_le_bytes());
    v[4..8].copy_from_slice(&1u32.to_le_bytes());
    assert_eq!(h.fd_write(&mut Mem(&mut v), fd, 0, 1, 300, None), Err(e::NOTCAPABLE));
    assert_eq!(h.fd_filestat_set_size(fd, 0), Err(e::NOTCAPABLE));
    assert_eq!(h.fd_allocate(fd, 0, 100), Err(e::NOTCAPABLE));
    assert_eq!(fake.bytes("a.txt").unwrap(), b"hello");
}

#[test]
fn a_folder_given_for_writing_is_written_and_only_it() {
    let _alone = alone();
    let fake = Fake::new();
    let mut h = host(&fake, &[("/out", true)]);
    let mut v = vec![0u8; SIZE];
    let fd = open(&mut h, &mut v, "f", 1, rights::FD_WRITE | rights::FD_READ).unwrap();
    v[64..69].copy_from_slice(b"12345");
    v[0..4].copy_from_slice(&64u32.to_le_bytes());
    v[4..8].copy_from_slice(&5u32.to_le_bytes());
    assert_eq!(h.fd_write(&mut Mem(&mut v), fd, 0, 1, 300, None), Ok(()));
    assert_eq!(u32_at(&v, 300), 5);
    assert_eq!(h.fd_write(&mut Mem(&mut v), fd, 0, 1, 300, Some(10)), Ok(()));
    assert_eq!(fake.bytes("f").unwrap().len(), 15);
    assert_eq!(h.fd_filestat_set_size(fd, 3), Ok(()));
    assert_eq!(fake.bytes("f").unwrap(), b"123");
    assert_eq!(h.fd_allocate(fd, 0, 8), Ok(()));
    assert_eq!(fake.bytes("f").unwrap().len(), 8);
    assert_eq!(h.fd_allocate(fd, u64::MAX, 2), Err(e::FBIG));
    assert_eq!(h.fd_close(fd), Ok(()));
    assert_eq!(h.fd_close(fd), Err(e::BADF));
    // Make, rename, remove.
    let (a, b) = (text(&mut v, 4000, "d"), text(&mut v, 4100, "e"));
    assert_eq!(h.path_create_directory(&mut Mem(&mut v), 3, a), Ok(()));
    assert_eq!(h.path_create_directory(&mut Mem(&mut v), 3, a), Err(e::EXIST));
    assert_eq!(h.path_rename(&mut Mem(&mut v), 3, a, 3, b), Ok(()));
    assert_eq!(h.path_unlink_file(&mut Mem(&mut v), 3, b), Err(e::ISDIR));
    assert_eq!(h.path_remove_directory(&mut Mem(&mut v), 3, b), Ok(()));
    let f = text(&mut v, 4000, "f");
    assert_eq!(h.path_remove_directory(&mut Mem(&mut v), 3, f), Err(e::NOTDIR));
    assert_eq!(h.path_unlink_file(&mut Mem(&mut v), 3, f), Ok(()));
    // Not enough descriptors is `mfile`, and closing makes room again.
    let mut open_fds = Vec::new();
    loop {
        match open(&mut h, &mut v, ".", 0, rights::FD_READ) {
            Ok(fd) => open_fds.push(fd),
            Err(code) => {
                assert_eq!(code, e::MFILE);
                break;
            }
        }
    }
    assert_eq!(open_fds.len(), volume::MOST_OPEN);
    h.fd_close(open_fds[0]).unwrap();
    assert!(open(&mut h, &mut v, ".", 0, rights::FD_READ).is_ok());
}

#[test]
fn rights_only_narrow() {
    let _alone = alone();
    let fake = Fake::new();
    fake.add("a.txt", b"hello");
    let mut h = host(&fake, &[("/in", true)]);
    let mut v = vec![0u8; SIZE];
    let fd = open(&mut h, &mut v, "a.txt", 0, rights::FD_READ).unwrap();
    assert_eq!(h.fd_fdstat_get(&mut Mem(&mut v), fd, 0), Ok(()));
    let base = u64::from_le_bytes(v[8..16].try_into().unwrap());
    assert!(base & rights::FD_READ != 0 && base & rights::FD_WRITE == 0, "{base:#x}");
    // Widening is refused, in the base and in what is inherited.
    assert_eq!(h.fd_fdstat_set_rights(fd, base | rights::FD_WRITE, 0), Err(e::NOTCAPABLE));
    assert_eq!(h.fd_fdstat_set_rights(fd, base, 1), Err(e::NOTCAPABLE));
    assert_eq!(h.fd_fdstat_set_rights(fd, base & !rights::FD_READ, 0), Ok(()));
    // Once taken away, they do not come back.
    assert_eq!(h.fd_fdstat_set_rights(fd, base, 0), Err(e::NOTCAPABLE));
    v[0..4].copy_from_slice(&200u32.to_le_bytes());
    v[4..8].copy_from_slice(&1u32.to_le_bytes());
    assert_eq!(h.fd_read(&mut Mem(&mut v), fd, 0, 1, 300, None), Err(e::NOTCAPABLE));
    // A folder narrowed cannot open below it what it could not.
    assert_eq!(h.fd_fdstat_set_rights(3, rights::PATH_OPEN, rights::FD_READ), Ok(()));
    assert_eq!(open(&mut h, &mut v, "a.txt", 0, u64::MAX).map(|_| ()), Ok(()));
    let fd2 = u32_at(&v, 100);
    assert_eq!(h.fd_write(&mut Mem(&mut v), fd2, 0, 1, 300, None), Err(e::NOTCAPABLE));
    assert_eq!(open(&mut h, &mut v, "new", 1, rights::FD_WRITE), Err(e::NOTCAPABLE));
    // Truncating is a change: a folder narrowed to less cannot be made to empty a file.
    assert_eq!(open(&mut h, &mut v, "a.txt", 8, rights::FD_WRITE), Err(e::NOTCAPABLE));
    assert_eq!(fake.bytes("a.txt").unwrap(), b"hello");
}

#[test]
fn renumber_moves_a_descriptor_and_counts_it_once() {
    let _alone = alone();
    let fake = Fake::new();
    fake.add("a.txt", b"x");
    let mut h = host(&fake, &[("/in", false)]);
    let mut v = vec![0u8; SIZE];
    assert_eq!(h.fd_renumber(40, 41), Err(e::BADF));
    let a = open(&mut h, &mut v, "a.txt", 0, rights::FD_READ).unwrap();
    assert_eq!(h.fd_renumber(a, 77), Err(e::BADF));
    let b = open(&mut h, &mut v, "a.txt", 0, rights::FD_READ).unwrap();
    assert_eq!(h.fd_renumber(a, b), Ok(()));
    assert_eq!(h.fd_close(a), Err(e::BADF));
    assert_eq!(h.fd_renumber(b, b), Ok(()));
    // 15 more fit (16 in all: the one left is counted once), the next does not.
    let mut n = 0;
    while open(&mut h, &mut v, "a.txt", 0, rights::FD_READ).is_ok() {
        n += 1;
    }
    assert_eq!(n, volume::MOST_OPEN - 1);
    // A folder given, moved over a file's number, is no preopen any more; a closed one is gone.
    assert_eq!(h.fd_renumber(3, b), Ok(()));
    assert_eq!(h.fd_prestat_get(&mut Mem(&mut v), b, 0), Err(e::BADF));
    assert_eq!(h.fd_prestat_get(&mut Mem(&mut v), 3, 0), Err(e::BADF));
}

#[test]
fn preopens_are_the_folders_given_and_no_others() {
    let _alone = alone();
    let fake = Fake::new();
    let none = &mut host(&fake, &[]);
    let mut v = vec![0u8; SIZE];
    assert_eq!(none.fd_prestat_get(&mut Mem(&mut v), 3, 0), Err(e::BADF));
    let mut h = host(&fake, &[("/in", false), ("/out", true)]);
    assert_eq!(h.fd_prestat_get(&mut Mem(&mut v), 3, 0), Ok(()));
    assert_eq!(u32_at(&v, 4), 3);
    assert_eq!(h.fd_prestat_get(&mut Mem(&mut v), 4, 0), Ok(()));
    assert_eq!(u32_at(&v, 4), 4);
    assert_eq!(h.fd_prestat_get(&mut Mem(&mut v), 5, 0), Err(e::BADF));
    assert_eq!(h.fd_prestat_get(&mut Mem(&mut v), 1, 0), Err(e::BADF));
    assert_eq!(h.fd_prestat_dir_name(&mut Mem(&mut v), 4, 50, 2), Err(e::NAMETOOLONG));
    assert_eq!(h.fd_prestat_dir_name(&mut Mem(&mut v), 4, 50, 4), Ok(()));
    assert_eq!(&v[50..54], b"/out");
}

#[test]
fn a_listing_read_as_rust_std_reads_it_finds_every_name_from_any_buffer() {
    let _alone = alone();
    let fake = Fake::new();
    fake.add("a", b"x");
    fake.add("sub-with-a-longer-name", b"x");
    fake.add("z", b"x");
    let mut v = vec![0u8; SIZE];
    // What std does: a buffer of the size it starts with; "bytes used < buffer" is the end; a cut name is read again from the cookie of the
    // last whole entry with a buffer that holds it; the cookie of each whole entry is the next start.
    for first in 1..=140usize {
        let mut h = host(&fake, &[("/in", false)]);
        let (buf, mut len, mut start, mut names) = (1000u32, first, 0u64, Vec::new());
        'batches: for _ in 0..1000 {
            assert_eq!(h.fd_readdir(&mut Mem(&mut v), 3, buf, len as u32, start, 4), Ok(()));
            let used = u32_at(&v, 4) as usize;
            assert!(used <= len);
            let (mut at, mut cookie) = (0usize, start);
            while len - at >= 24 && at < used {
                let n = u32_at(&v, buf as usize + at + 16) as usize;
                if at + 24 + n > used {
                    // Cut: read again from the cookie of the last whole entry (std keeps it as it goes), with room for this name.
                    len = len.max(24 + n);
                    start = cookie;
                    continue 'batches;
                }
                names.push(String::from_utf8(v[buf as usize + at + 24..buf as usize + at + 24 + n].to_vec()).unwrap());
                cookie = u64::from_le_bytes(v[buf as usize + at..buf as usize + at + 8].try_into().unwrap());
                at += 24 + n;
            }
            if used < len {
                break;
            }
            start = cookie;
            if at == 0 && used == len {
                // Not even a header fitted: std would read again with the same buffer; it is a buffer that is too small for any entry.
                len += 24;
            }
        }
        assert_eq!(names, [".", "..", "a", "sub-with-a-longer-name", "z"], "a buffer of {first} bytes to begin with");
    }
}

#[test]
fn a_directory_is_listed_from_any_cookie() {
    let _alone = alone();
    let fake = Fake::new();
    for n in 0..150 {
        fake.add(&format!("f{n:03}"), b"x");
    }
    let mut h = host(&fake, &[("/in", false)]);
    let mut v = vec![0u8; SIZE];
    let mut names = Vec::new();
    let (mut cookie, buf, len) = (0u64, 1000u32, 200u32);
    loop {
        assert_eq!(h.fd_readdir(&mut Mem(&mut v), 3, buf, len, cookie, 4), Ok(()));
        let used = u32_at(&v, 4) as usize;
        let (mut at, end) = (buf as usize, buf as usize + used);
        let before = names.len();
        while at + 24 <= end {
            let next = u64::from_le_bytes(v[at..at + 8].try_into().unwrap());
            let n = u32_at(&v, at + 16) as usize;
            if at + 24 + n > end {
                break;
            }
            names.push(String::from_utf8(v[at + 24..at + 24 + n].to_vec()).unwrap());
            cookie = next;
            at += 24 + n;
        }
        if used < len as usize {
            break;
        }
        assert!(names.len() > before, "a buffer with room for none");
    }
    assert_eq!(names[..2], [".", ".."]);
    assert_eq!(names.len(), 152);
    assert!(names[2..].windows(2).all(|w| w[0] < w[1]));
    // A cookie that is not where the last call stopped is a start from the top, skipping that many (the two dots first).
    assert_eq!(h.fd_readdir(&mut Mem(&mut v), 3, buf, 24 + 4, 102, 4), Ok(()));
    assert_eq!(&v[buf as usize + 24..buf as usize + 28], b"f100");
    // A file is not a directory.
    let fd = open(&mut h, &mut v, "f001", 0, rights::FD_READ).unwrap();
    assert_eq!(h.fd_readdir(&mut Mem(&mut v), fd, buf, len, 0, 4), Err(e::NOTCAPABLE));
}

#[test]
fn the_time_of_day_and_what_is_not_given_are_said_plainly() {
    let _alone = alone();
    let fake = Fake::new();
    let mut h = host(&fake, &[]);
    let mut v = vec![0u8; SIZE];
    NOTICES.lock().unwrap().clear();
    assert_eq!(h.clock_time_get(&mut Mem(&mut v), 0, 1, 0), Err(e::NOTSUP));
    assert_eq!(h.clock_res_get(&mut Mem(&mut v), 0, 0), Err(e::NOTSUP));
    assert_eq!(h.clock_time_get(&mut Mem(&mut v), 2, 1, 0), Err(e::NOTSUP));
    assert_eq!(h.clock_time_get(&mut Mem(&mut v), 3, 1, 0), Err(e::NOTSUP));
    assert_eq!(h.clock_time_get(&mut Mem(&mut v), 9, 1, 0), Err(e::INVAL));
    assert_eq!(NOTICES.lock().unwrap().len(), 1, "one line, at the first ask");
    assert!(NOTICES.lock().unwrap()[0].contains("time of day"));
    NOW.store(12345, SeqCst);
    assert_eq!(h.clock_time_get(&mut Mem(&mut v), 1, 1, 8), Ok(()));
    assert_eq!(u64::from_le_bytes(v[8..16].try_into().unwrap()), 12345);
    assert_eq!(h.sock(1), Err(e::NOTSOCK));
    assert_eq!(h.sock(99), Err(e::BADF));
    assert_eq!(h.path_unsupported(1), Err(e::NOTSUP));
    assert_eq!(h.proc_raise(9), Err(e::NOTSUP));
    assert_eq!(h.proc_raise(99), Err(e::INVAL));
    assert_eq!(h.fd_fdstat_set_flags(1, 4), Err(e::NOTSUP));
    assert_eq!(h.fd_filestat_set_times(1, 0), Err(e::NOTSUP));
    // The flags are looked at first: a time both given and taken from the clock, or a bit that is none, is inval.
    for bad in [3u32, 12, 7, 15, 16] {
        assert_eq!(h.fd_filestat_set_times(1, bad), Err(e::INVAL), "flags {bad}");
        assert_eq!(h.path_filestat_set_times(1, bad), Err(e::INVAL), "flags {bad}");
    }
    assert_eq!(h.path_filestat_set_times(1, 5), Err(e::NOTSUP));
}

#[test]
fn polling_is_bounded() {
    let _alone = alone();
    let fake = Fake::new();
    let mut h = host(&fake, &[]);
    let mut v = vec![0u8; SIZE];
    let sub = |v: &mut Vec<u8>, i: usize, tag: u8, id_or_fd: u32, timeout: u64, flags: u16| {
        let at = i * 48;
        v[at..at + 8].copy_from_slice(&(i as u64 + 10).to_le_bytes());
        v[at + 8] = tag;
        v[at + 16..at + 20].copy_from_slice(&id_or_fd.to_le_bytes());
        v[at + 24..at + 32].copy_from_slice(&timeout.to_le_bytes());
        v[at + 40..at + 42].copy_from_slice(&flags.to_le_bytes());
    };
    // None, too many, a table that leaves the memory.
    assert_eq!(h.poll_oneoff(&mut Mem(&mut v), 0, 10_000, 0, 20_000), Err(e::INVAL));
    assert_eq!(h.poll_oneoff(&mut Mem(&mut v), 0, 10_000, 129, 20_000), Err(e::INVAL));
    assert_eq!(h.poll_oneoff(&mut Mem(&mut v), (SIZE - 40) as u32, 10_000, 1, 20_000), Err(e::FAULT));
    assert_eq!(h.poll_oneoff(&mut Mem(&mut v), 0, 10_000, 1, u32::MAX), Err(e::FAULT));
    // A tag that is nothing.
    sub(&mut v, 0, 9, 0, 0, 0);
    assert_eq!(h.poll_oneoff(&mut Mem(&mut v), 0, 10_000, 1, 20_000), Err(e::INVAL));
    // A clock a long way off, or with a time that would overflow: a sleep to that time, bounded by the clock's own range.
    NOW.store(1000, SeqCst);
    sub(&mut v, 0, 0, 1, u64::MAX, 0);
    assert_eq!(h.poll_oneoff(&mut Mem(&mut v), 0, 10_000, 1, 20_000), Ok(Polled::Sleep(u64::MAX - 1)));
    assert!(h.sleeping());
    // Woken early: it sleeps again. Then the time comes (absolute, in the past: due at once).
    assert_eq!(h.poll_resume(&mut Mem(&mut v)), Ok(Polled::Sleep(u64::MAX - 1)));
    sub(&mut v, 0, 0, 1, 500, 1);
    assert_eq!(h.poll_oneoff(&mut Mem(&mut v), 0, 10_000, 1, 20_000), Ok(Polled::Done(1)));
    assert_eq!(u32_at(&v, 20_000), 1);
    assert_eq!(u64::from_le_bytes(v[10_000..10_008].try_into().unwrap()), 10);
    // The earliest of two, and one that is ready at once (standard output, for writing) ends the wait with its event.
    sub(&mut v, 0, 0, 1, 5000, 0);
    sub(&mut v, 1, 0, 1, 2000, 0);
    assert_eq!(h.poll_oneoff(&mut Mem(&mut v), 0, 10_000, 2, 20_000), Ok(Polled::Sleep(3000)));
    NOW.store(3000, SeqCst);
    assert_eq!(h.poll_resume(&mut Mem(&mut v)), Ok(Polled::Done(1)));
    assert_eq!(u64::from_le_bytes(v[10_000..10_008].try_into().unwrap()), 11);
    sub(&mut v, 0, 2, 1, 0, 0);
    sub(&mut v, 1, 0, 1, u64::MAX, 0);
    assert_eq!(h.poll_oneoff(&mut Mem(&mut v), 0, 10_000, 2, 20_000), Ok(Polled::Done(1)));
    // A descriptor that is not there is an event with `badf`; the time of day is one with `notsup`.
    sub(&mut v, 0, 1, 99, 0, 0);
    assert_eq!(h.poll_oneoff(&mut Mem(&mut v), 0, 10_000, 1, 20_000), Ok(Polled::Done(1)));
    assert_eq!(u16::from_le_bytes(v[10_008..10_010].try_into().unwrap()), e::BADF);
    // An absolute time on the realtime clock is a time of day: notsup. A length of time on it is no time of day: it is counted by the
    // monotonic clock (wasi-libc's `sleep` and `nanosleep` ask this way).
    sub(&mut v, 0, 0, 0, 10, 1);
    assert_eq!(h.poll_oneoff(&mut Mem(&mut v), 0, 10_000, 1, 20_000), Ok(Polled::Done(1)));
    assert_eq!(u16::from_le_bytes(v[10_008..10_010].try_into().unwrap()), e::NOTSUP);
    NOW.store(3000, SeqCst);
    sub(&mut v, 0, 0, 0, 10, 0);
    assert_eq!(h.poll_oneoff(&mut Mem(&mut v), 0, 10_000, 1, 20_000), Ok(Polled::Sleep(3010)));
    NOW.store(3010, SeqCst);
    assert_eq!(h.poll_resume(&mut Mem(&mut v)), Ok(Polled::Done(1)));
    assert_eq!(u16::from_le_bytes(v[10_008..10_010].try_into().unwrap()), 0);
}

#[test]
fn random_numbers_are_the_real_generator_whole_or_an_error() {
    let _alone = alone();
    let fake = Fake::new();
    let mut h = host(&fake, &[]);
    let mut v = vec![0u8; SIZE];
    NOTICES.lock().unwrap().clear();
    NO_GENERATOR.store(false, SeqCst);
    DRAWN.store(0, SeqCst);
    assert!(wasi1::RANDOM_GIVEN);
    // Given whole, a large request too (more than a page, and all of a buffer that reaches the end of the memory).
    assert_eq!(h.random_get(&mut Mem(&mut v), 100, 4), Ok(()));
    assert_eq!(&v[100..104], &[7; 4]);
    assert_eq!(h.random_get(&mut Mem(&mut v), 0, 60_000), Ok(()));
    assert!(v[..60_000].iter().all(|b| *b == 7));
    assert_eq!(h.random_get(&mut Mem(&mut v), (SIZE - 16) as u32, 16), Ok(()));
    assert_eq!(h.random_get(&mut Mem(&mut v), 5, 0), Ok(()));
    // The pointer is checked before a byte is drawn.
    let before = DRAWN.load(SeqCst);
    assert_eq!(h.random_get(&mut Mem(&mut v), (SIZE - 8) as u32, 16), Err(e::FAULT));
    assert_eq!(h.random_get(&mut Mem(&mut v), 16, u32::MAX), Err(e::FAULT));
    assert_eq!(DRAWN.load(SeqCst), before);
    assert!(NOTICES.lock().unwrap().is_empty());
    // No generator, or one that fails: an error (never weaker numbers), the buffer holds nothing, and one line to the person, once.
    NO_GENERATOR.store(true, SeqCst);
    v[200..216].fill(9);
    assert_eq!(h.random_get(&mut Mem(&mut v), 200, 16), Err(e::IO));
    assert_eq!(&v[200..216], &[0; 16]);
    assert_eq!(h.random_get(&mut Mem(&mut v), 200, 16), Err(e::IO));
    assert_eq!(NOTICES.lock().unwrap().len(), 1);
    assert!(NOTICES.lock().unwrap()[0].contains("random numbers"));
    NO_GENERATOR.store(false, SeqCst);
    assert_eq!(h.random_get(&mut Mem(&mut v), 200, 16), Ok(()));
}

#[test]
fn arguments_and_environment_are_copied_inside_the_memory_or_refused() {
    let _alone = alone();
    let fake = Fake::new();
    let mut h = host(&fake, &[]);
    let mut v = vec![0u8; SIZE];
    assert_eq!(h.args_sizes_get(&mut Mem(&mut v), 0, 4), Ok(()));
    assert_eq!((u32_at(&v, 0), u32_at(&v, 4)), (2, 4));
    assert_eq!(h.args_get(&mut Mem(&mut v), 100, 200), Ok(()));
    assert_eq!(&v[200..204], b"t\0x\0");
    assert_eq!((u32_at(&v, 100), u32_at(&v, 104)), (200, 202));
    // Room for the strings but not for the list of pointers, and the other way.
    assert_eq!(h.args_get(&mut Mem(&mut v), (SIZE - 4) as u32, 200), Err(e::FAULT));
    assert_eq!(h.args_get(&mut Mem(&mut v), 100, (SIZE - 2) as u32), Err(e::FAULT));
    assert_eq!(h.environ_sizes_get(&mut Mem(&mut v), 0, 4), Ok(()));
    assert_eq!((u32_at(&v, 0), u32_at(&v, 4)), (1, 4));
    // A memory of nothing at all.
    let mut none: Vec<u8> = Vec::new();
    assert_eq!(h.args_sizes_get(&mut Mem(&mut none), 0, 4), Err(e::FAULT));
    assert_eq!(h.fd_write(&mut Mem(&mut none), 1, 0, 0, 0, None), Err(e::FAULT));
}

#[test]
fn a_listing_gives_the_dots_and_the_numbers_filestat_gives() {
    let _alone = alone();
    let fake = Fake::new();
    fake.add("a", b"x");
    let mut h = host(&fake, &[("/in", false)]);
    let mut v = vec![0u8; SIZE];
    let ino = |v: &[u8]| u64::from_le_bytes(v[8..16].try_into().unwrap());
    assert_eq!(h.fd_filestat_get(&mut Mem(&mut v), 3, 0), Ok(()));
    let folder = ino(&v);
    let file = open(&mut h, &mut v, "a", 0, rights::FD_READ).unwrap();
    assert_eq!(h.fd_filestat_get(&mut Mem(&mut v), file, 0), Ok(()));
    let of_file = ino(&v);
    assert_ne!(folder, of_file);
    assert_eq!(h.fd_readdir(&mut Mem(&mut v), 3, 1000, 400, 0, 4), Ok(()));
    let used = u32_at(&v, 4) as usize;
    let (mut at, mut seen) = (1000usize, Vec::new());
    while at < 1000 + used {
        let n = u32_at(&v, at + 16) as usize;
        let name = String::from_utf8(v[at + 24..at + 24 + n].to_vec()).unwrap();
        let (next, number, kind) = (u64::from_le_bytes(v[at..at + 8].try_into().unwrap()), u64::from_le_bytes(v[at + 8..at + 16].try_into().unwrap()), v[at + 20]);
        seen.push((name, next, number, kind));
        at += 24 + n;
    }
    // `..` is the folder itself: it says nothing of what is outside the folder handed over.
    assert_eq!(seen, [(".".to_string(), 1, folder, 3), ("..".to_string(), 2, folder, 3), ("a".to_string(), 3, of_file, 4)]);
    // From the cookie of `..`, the names of the folder go on; from the cookie of `.`, `..` does.
    assert_eq!(h.fd_readdir(&mut Mem(&mut v), 3, 1000, 400, 2, 4), Ok(()));
    assert_eq!(u32_at(&v, 4), 24 + 1);
    assert_eq!(h.fd_readdir(&mut Mem(&mut v), 3, 1000, 24 + 2, 1, 4), Ok(()));
    assert_eq!(&v[1024..1026], b"..");
}

#[test]
fn truncating_is_a_right_of_the_folder_given_for_writing_and_once_given_up_it_is_gone() {
    let _alone = alone();
    let fake = Fake::new();
    // The second folder is made by `host`, so the file is added after it.
    let mut h = host(&fake, &[("/in", true), ("/ro", false)]);
    fake.add("a", b"hello");
    let mut v = vec![0u8; SIZE];
    let rights_of = |h: &mut Host, v: &mut Vec<u8>, fd: u32| {
        assert_eq!(h.fd_fdstat_get(&mut Mem(v), fd, 0), Ok(()));
        (u64::from_le_bytes(v[8..16].try_into().unwrap()), u64::from_le_bytes(v[16..24].try_into().unwrap()))
    };
    let (b3, i3) = rights_of(&mut h, &mut v, 3);
    let (b4, _) = rights_of(&mut h, &mut v, 4);
    assert!(b3 & rights::PATH_FILESTAT_SET_SIZE != 0 && b4 & rights::PATH_FILESTAT_SET_SIZE == 0, "only the folder for writing has it");
    assert!(b3 & rights::FD_FILESTAT_SET_SIZE == 0, "a folder has no right to set its own size");
    let sub = text(&mut v, 4000, "sub");
    assert_eq!(h.path_create_directory(&mut Mem(&mut v), 3, sub), Ok(()));
    let truncate_through = |h: &mut Host, v: &mut Vec<u8>, fd: u32| {
        let p = text(v, 4000, "a");
        let r = h.path_open(&mut Mem(v), fd, p, (8, 0), rights::FD_WRITE, 100);
        if r.is_ok() {
            let opened = u32_at(v, 100);
            assert_eq!(h.fd_close(opened), Ok(()));
        }
        r
    };
    // Before it is given up: what is opened through the folder, `.` or a name, has it too, and truncating works through it.
    for name in [".", "sub"] {
        let again = open(&mut h, &mut v, name, 2, rights::FD_READ).unwrap();
        let (base, _) = rights_of(&mut h, &mut v, again);
        assert!(base & rights::PATH_FILESTAT_SET_SIZE != 0, "{name}");
        if name == "." {
            assert_eq!(truncate_through(&mut h, &mut v, again), Ok(()));
        }
        assert_eq!(h.fd_close(again), Ok(()));
    }
    // Giving up the right that a file inherits leaves the folder's own.
    let inherit = i3 & !rights::FD_FILESTAT_SET_SIZE;
    assert_eq!(h.fd_fdstat_set_rights(3, b3, inherit), Ok(()));
    let fd = open(&mut h, &mut v, "a", 8, rights::FD_WRITE).unwrap();
    assert_eq!(h.fd_close(fd), Ok(()));
    // Giving up the folder's own, and only it (what is inherited stays as it was): truncating fails, and the right does not come back.
    assert_eq!(h.fd_fdstat_set_rights(3, b3 & !rights::PATH_FILESTAT_SET_SIZE, inherit), Ok(()));
    assert_eq!(open(&mut h, &mut v, "a", 8, rights::FD_WRITE), Err(e::NOTCAPABLE));
    assert_eq!(h.fd_fdstat_set_rights(3, b3, inherit), Err(e::NOTCAPABLE));
    // Opening the folder again, as `.` or by a name, does not bring it back: what is opened has it only if the folder it was opened through does.
    for name in [".", "sub"] {
        let again = open(&mut h, &mut v, name, 2, rights::FD_READ).unwrap();
        let (base, inherited) = rights_of(&mut h, &mut v, again);
        assert!(base & rights::PATH_OPEN != 0 && inherited != 0, "it is a folder with rights, {name}");
        assert_eq!((base | inherited) & rights::PATH_FILESTAT_SET_SIZE, 0, "{name}");
        assert_eq!(truncate_through(&mut h, &mut v, again), Err(e::NOTCAPABLE), "{name}");
        assert_eq!(h.fd_close(again), Ok(()));
    }
}
