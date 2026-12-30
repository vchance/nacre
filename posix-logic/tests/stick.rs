//! A program's folders of a stick: the library over `usbread`'s server, on
//! volumes built by hand (`fat/tests/common`).

#[path = "../../fat/tests/common/mod.rs"]
mod common;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use common::{Build, Shape, SMALL};
use nacre_blk::op as blk;
use nacre_posix::errno::{EEXIST, EIO, EISDIR, ENOENT, ENOTDIR, EROFS};
use nacre_posix::files::{Files, Refused, Wire, O_CREAT, O_WRONLY};
use nacre_stick::client::{Client, Failed, Link};
use nacre_stick::disk::{self, Disk};
use nacre_stick::server::{Buffer, Limit, Server};
use nacre_stick::BUFFER;

/// A disk in memory, whose reads each take some time.
struct Cable {
    bytes: Vec<u8>,
    held: Vec<u8>,
    now: Rc<Cell<u64>>,
    read_ns: u64,
}

impl disk::Wire for Cable {
    fn open(&mut self) -> bool {
        true
    }

    fn call(&mut self, label: u32, words: [u64; 4]) -> Option<[u64; 4]> {
        match label {
            blk::INFO => Some([512, (self.bytes.len() / 512) as u64, 65536, 0]),
            blk::READ => {
                let (at, count) = (words[0] as usize * 512, words[1] as usize * 512);
                self.now.set(self.now.get() + self.read_ns);
                self.held = self.bytes.get(at..at + count)?.to_vec();
                Some([0; 4])
            }
            _ => panic!("usbread asked the disk for {label}"),
        }
    }

    fn copy_in(&mut self, into: &mut [u8]) {
        into.copy_from_slice(&self.held[..into.len()]);
    }

    fn unanswered(&mut self) -> bool {
        false
    }
}

#[derive(Clone)]
struct Memory(Rc<RefCell<Vec<u8>>>);

impl Memory {
    fn new() -> Memory {
        Memory(Rc::new(RefCell::new(vec![0; BUFFER])))
    }
}

impl Buffer for Memory {
    fn copy_in(&mut self, into: &mut [u8]) -> Result<(), ()> {
        into.copy_from_slice(&self.0.borrow()[..into.len()]);
        Ok(())
    }

    fn copy_out(&mut self, from: &[u8]) -> Result<(), ()> {
        self.0.borrow_mut()[..from.len()].copy_from_slice(from);
        Ok(())
    }
}

type Reader = Rc<RefCell<Server<'static, Disk<Cable>, Memory>>>;

/// One end of the stick endpoint: the badge it carries, and its buffer.
struct Line {
    server: Reader,
    badge: u64,
    memory: Memory,
}

impl Link for Line {
    fn call(&mut self, label: u32, words: [u64; 4], give: bool) -> Result<(u32, [u64; 4]), Failed> {
        let brought = give.then(|| self.memory.clone());
        let (status, words) = self.server.borrow_mut().handle(self.badge, label, words, brought);
        Ok((status as u32, words))
    }

    fn put(&mut self, from: &[u8]) {
        self.memory.0.borrow_mut()[..from.len()].copy_from_slice(from);
    }

    fn take(&mut self, into: &mut [u8]) {
        into.copy_from_slice(&self.memory.0.borrow()[..into.len()]);
    }
}

/// The program's side: no pool, one grant of the stick's.
struct Program {
    server: Reader,
    badge: u64,
    now: Rc<Cell<u64>>,
}

impl Wire for Program {
    type Stick = Line;

    fn stick(&mut self) -> Result<Line, Refused> {
        Ok(Line { server: self.server.clone(), badge: self.badge, memory: Memory::new() })
    }

    fn clock(&mut self) -> u64 {
        self.now.get()
    }

    fn wait(&mut self, ns: u64) {
        self.now.set(self.now.get() + ns);
    }

    fn connect(&mut self) -> Result<(), Refused> {
        Err(Refused::Lost)
    }

    fn request(&mut self, _: u32, _: [u64; 4], _: &[u8]) -> Result<[u64; 4], Refused> {
        panic!("a stick's folder is not the pool's")
    }

    fn fetch(&mut self, _: &mut [u8]) -> Result<(), Refused> {
        panic!("a stick's folder is not the pool's")
    }
}

fn content(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 7 + i / 512) as u8).collect()
}

/// `IN` with a small file, a big one and a folder; `OUTSIDE.TXT` beside it.
fn volume() -> Vec<u8> {
    let mut b = Build::new(Shape { clusters: 1000, ..SMALL });
    let folder = b.dir(2, b"IN         ");
    let sub = b.dir(folder, b"SUB        ");
    b.file(sub, b"DEEP    TXT", b"deeper");
    b.file(folder, b"NOTES   TXT", b"notes");
    b.file(folder, b"BIG     BIN", &content(100_000));
    b.file(2, b"OUTSIDE TXT", b"not yours");
    b.v.clone()
}

/// A program handed `/vol/s/IN` of the volume, and the shell's link.
fn start() -> (Files<'static, Program>, Line) {
    start_on(volume(), 0)
}

fn start_on(bytes: Vec<u8>, read_ns: u64) -> (Files<'static, Program>, Line) {
    let now = Rc::new(Cell::new(1));
    let clock = Box::leak(Box::new({
        let now = now.clone();
        move || now.get()
    }));
    let limit = Box::leak(Box::new(Limit::new(clock)));
    let cable = Cable { bytes, held: Vec::new(), now: now.clone(), read_ns };
    let disk = Box::leak(Box::new(RefCell::new(Disk::new(cable).unwrap())));
    let server: Reader = Rc::new(RefCell::new(Server::new(disk, limit, 77)));
    let mut shell = Line { server: server.clone(), badge: 0, memory: Memory::new() };
    let mut client = Client::look(Line { server: server.clone(), badge: 0, memory: shell.memory.clone() }).map_err(|e| e.0).unwrap();
    let badge = 1000;
    client.grant(&[b"IN"], badge).unwrap();
    shell.badge = 0;
    let mut files = Files::new(Program { server, badge, now });
    files.add_stick_root(b"/vol/s/IN");
    (files, shell)
}

fn all(files: &mut Files<'static, Program>, path: &str) -> Vec<u8> {
    let fd = files.open(path.as_bytes(), 0).unwrap();
    let (mut out, mut piece) = (Vec::new(), [0; 7000]);
    loop {
        let n = files.read(fd, &mut piece).unwrap();
        if n == 0 {
            break;
        }
        out.extend_from_slice(&piece[..n]);
    }
    files.close(fd).unwrap();
    out
}

fn list(files: &mut Files<'static, Program>, path: &str) -> Vec<(String, bool)> {
    let fd = files.open(path.as_bytes(), 0).unwrap();
    let (mut out, mut name) = (Vec::new(), [0; 255]);
    while let Some((n, folder)) = files.read_folder(fd, &mut name).unwrap() {
        out.push((String::from_utf8_lossy(&name[..n]).into_owned(), folder));
    }
    files.close(fd).unwrap();
    out.sort();
    out
}

#[test]
fn a_program_reads_and_lists_what_was_handed_over() {
    let (mut files, _) = start();
    assert_eq!(all(&mut files, "/vol/s/IN/NOTES.TXT"), b"notes");
    assert_eq!(all(&mut files, "/vol/s/IN/notes.txt"), b"notes");
    assert_eq!(all(&mut files, "/vol/s/IN/SUB/DEEP.TXT"), b"deeper");
    assert!(all(&mut files, "/vol/s/IN/BIG.BIN") == content(100_000));
    let names = |l: Vec<(String, bool)>| l.iter().map(|(n, f)| (n.clone(), *f)).collect::<Vec<_>>();
    let expected = [("BIG.BIN", false), ("NOTES.TXT", false), ("SUB", true)].map(|(n, f)| (n.to_string(), f));
    assert_eq!(names(list(&mut files, "/vol/s/IN")), expected);
    assert_eq!(list(&mut files, "/vol"), [("s".to_string(), true)]);
    assert_eq!(files.stat(b"/vol/s/IN/BIG.BIN").unwrap().bytes, 100_000);
}

#[test]
fn two_files_of_a_stick_are_read_by_turns() {
    let (mut files, _) = start();
    let big = files.open(b"/vol/s/IN/BIG.BIN", 0).unwrap();
    let notes = files.open(b"/vol/s/IN/NOTES.TXT", 0).unwrap();
    let mut piece = [0; 3000];
    for turn in 0..3 {
        assert_eq!(files.read(big, &mut piece), Ok(3000));
        assert_eq!(piece[..], content(9000)[turn * 3000..][..3000]);
        let n = files.read(notes, &mut piece[..2]).unwrap();
        assert_eq!(&piece[..n], &b"notes"[turn * 2..][..n]);
    }
    assert_eq!(files.seek(big, -10, 2), Ok(99_990));
    assert_eq!(files.read(big, &mut piece), Ok(10));
}

#[test]
fn a_stick_is_not_written_and_nothing_outside_is_there() {
    let (mut files, _) = start();
    for path in [&b"/vol/s/OUTSIDE.TXT"[..], b"/vol/s/IN/../OUTSIDE.TXT", b"/vol/s/IN/NONE"] {
        assert_eq!(files.open(path, 0), Err(ENOENT));
    }
    assert_eq!(files.open(b"/vol/s/IN/NOTES.TXT", O_WRONLY), Err(EROFS));
    assert_eq!(files.open(b"/vol/s/IN/new", O_WRONLY | O_CREAT), Err(EROFS));
    assert_eq!(files.open(b"/vol/s/IN/SUB", O_WRONLY), Err(EISDIR));
    // The reader says of a path through a file only that it is not there.
    assert_eq!(files.open(b"/vol/s/IN/NOTES.TXT/x", 0), Err(ENOENT));
    assert_eq!(files.open(b"/vol/s/IN/NOTES.TXT/", 0), Err(ENOTDIR));
    assert_eq!(files.remove(b"/vol/s/IN/NOTES.TXT", None), Err(EROFS));
    assert_eq!(files.make_folder(b"/vol/s/IN/new"), Err(EROFS));
    assert_eq!(files.make_folder(b"/vol/s/IN/SUB"), Err(EEXIST));
    assert_eq!(files.rename(b"/vol/s/IN/NOTES.TXT", b"/vol/s/IN/other"), Err(EROFS));
    let fd = files.open(b"/vol/s/IN/NOTES.TXT", 0).unwrap();
    assert!(files.write(fd, b"x").is_err());
    assert!(files.truncate(fd, 0).is_err());
}

#[test]
fn a_grant_that_is_taken_back_reads_nothing() {
    let (mut files, mut shell) = start();
    let fd = files.open(b"/vol/s/IN/BIG.BIN", 0).unwrap();
    let mut piece = [0; 100];
    assert_eq!(files.read(fd, &mut piece), Ok(100));
    let badge = files.wire().badge;
    nacre_stick::client::ungrant(&mut shell, badge).unwrap();
    assert_eq!(files.read(fd, &mut piece), Err(EIO));
    assert_eq!(files.read(fd, &mut piece), Err(EIO));
    assert_eq!(files.open(b"/vol/s/IN/NOTES.TXT", 0), Err(EIO));
}

/// A file in a folder that takes seconds to read through, so that the pause
/// after each request is as long: it is read, and what is not there is said
/// to be not there.
#[test]
fn a_file_of_a_large_folder_is_read_however_long_its_pauses() {
    const MANY: usize = 9999;
    let mut b = Build::new(Shape { clusters: 1000, ..SMALL });
    let folder = b.dir(2, b"IN         ");
    // Its clusters, and the entries written where they go: the helper for one
    // entry looks through all before it.
    let clusters: Vec<u32> = std::iter::once(folder).chain(100..100 + (MANY as u32 + 2) / 16).collect();
    for pair in clusters.windows(2) {
        b.set_fat(pair[0], pair[1]);
    }
    b.set_fat(*clusters.last().unwrap(), 0x0FFF_FFFF);
    b.set_fat(900, 0x0FFF_FFFF);
    let data = b.shape.cluster_at(900);
    b.v[data..data + 4].copy_from_slice(b"last");
    for n in 0..MANY {
        let at = b.shape.cluster_at(clusters[(n + 2) / 16]) + (n + 2) % 16 * 32;
        b.v[at..at + 32].fill(0);
        b.v[at..at + 11].copy_from_slice(format!("F{n:07}TXT").as_bytes());
        b.v[at + 11] = 0x20;
        if n + 1 == MANY {
            b.v[at + 26..at + 28].copy_from_slice(&900u16.to_le_bytes());
            b.v[at + 28] = 4;
        }
    }
    let (mut files, _) = start_on(b.v.clone(), 400_000);
    let fd = files.open(b"/vol/s/IN/F0009998.TXT", 0).unwrap();
    let mut piece = [0; 8];
    assert_eq!(files.read(fd, &mut piece), Ok(4));
    assert_eq!(files.open(b"/vol/s/IN/NONE", 0), Err(ENOENT));
}
