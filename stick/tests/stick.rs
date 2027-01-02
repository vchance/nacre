//! Both sides of the calls on a stick, over volumes built by hand: the shell's
//! client, `usbread`'s server and its session on a disk that only reads.

#[path = "../../fat/tests/common/mod.rs"]
mod common;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use common::{gpt_named, Build, Random, Shape, SMALL};
use nacre_blk::op as blk;
use nacre_stick::client::{give_back, Client, Error, Failed, Link};
use nacre_stick::disk::{Disk, Wire};
use nacre_stick::save::{NotSaved, Saving};
use nacre_stick::server::{Buffer, Limit, Server};
use nacre_stick::{
    decode_entries, op, split_path, typed, Entry, Seen, Status, BUFFER, LONG_MAX, MAX_ENTRIES, MAX_FILE, MAX_PATH, NO_NEXT,
    PIECE, REQUEST_NS, VERSION, GRANTS, PROGRAM_NS, PROGRAM_READS, PAUSE_NS, SHELL_TURN_NS, Facts, FACTS_MAX, LABEL_MAX, PARTITION_MAX,
    MARKER, MAX_SAVE,
};

/// A driver with a disk in memory, and the clock its reads move.
#[derive(Default)]
struct Drive {
    bytes: Vec<u8>,
    /// The session's buffer.
    held: Vec<u8>,
    /// Every label asked.
    asked: Vec<u32>,
    opens: u32,
    now: Rc<Cell<u64>>,
    /// What one `READ` takes.
    read_ns: u64,
    /// What an `OPEN` and an `INFO` take.
    other_ns: u64,
    /// The most bytes of one transfer, if it is less than 64 KiB.
    transfer: u64,
    /// The next `READ` gets no answer, after `hang_ns`.
    hang: bool,
    hang_ns: u64,
    /// Hang the next `READ` of this many sectors or more.
    hang_on: Option<u64>,
    late: bool,
}

#[derive(Clone)]
struct Cable(Rc<RefCell<Drive>>);

impl Wire for Cable {
    fn open(&mut self) -> bool {
        let mut drive = self.0.borrow_mut();
        drive.opens += 1;
        drive.now.set(drive.now.get() + drive.other_ns);
        true
    }

    fn call(&mut self, label: u32, words: [u64; 4]) -> Option<[u64; 4]> {
        let drive = &mut *self.0.borrow_mut();
        drive.asked.push(label);
        match label {
            blk::INFO => {
                drive.now.set(drive.now.get() + drive.other_ns);
                let transfer = if drive.transfer == 0 { 65536 } else { drive.transfer };
                Some([512, (drive.bytes.len() / 512) as u64, transfer, 0])
            }
            blk::READ => {
                if std::mem::take(&mut drive.hang) || drive.hang_on.take_if(|&mut least| words[1] >= least).is_some() {
                    drive.late = true;
                    drive.now.set(drive.now.get() + drive.hang_ns);
                    return None;
                }
                drive.now.set(drive.now.get() + drive.read_ns);
                let (at, count) = (words[0] as usize * 512, words[1] as usize * 512);
                assert!(count <= 65536);
                drive.held = drive.bytes.get(at..at + count)?.to_vec();
                Some([0; 4])
            }
            _ => panic!("usbread asked the disk for {label}"),
        }
    }

    fn copy_in(&mut self, into: &mut [u8]) {
        into.copy_from_slice(&self.0.borrow().held[..into.len()]);
    }

    fn unanswered(&mut self) -> bool {
        std::mem::take(&mut self.0.borrow_mut().late)
    }
}

/// The shell's memory, as both sides see it; taken back when the flag is set.
#[derive(Clone)]
struct Memory(Rc<RefCell<Vec<u8>>>, Rc<Cell<bool>>);

impl Memory {
    fn new() -> Memory {
        Memory(Rc::new(RefCell::new(vec![0; BUFFER])), Rc::default())
    }
}

impl Buffer for Memory {
    fn copy_in(&mut self, into: &mut [u8]) -> Result<(), ()> {
        if self.1.get() {
            return Err(());
        }
        into.copy_from_slice(&self.0.borrow()[..into.len()]);
        Ok(())
    }

    fn copy_out(&mut self, from: &[u8]) -> Result<(), ()> {
        if self.1.get() {
            return Err(());
        }
        self.0.borrow_mut()[..from.len()].copy_from_slice(from);
        Ok(())
    }
}

type Reader<'a> = RefCell<Server<'a, Disk<Cable>, Memory>>;

/// Runs `test` with a server on a disk holding `bytes`, and holds it to
/// having only read, and to the disk being as it was.
fn serve(bytes: Vec<u8>, test: impl FnOnce(&Reader, &Rc<RefCell<Drive>>)) {
    let now = Rc::new(Cell::new(1));
    let drive = Rc::new(RefCell::new(Drive { bytes: bytes.clone(), now: now.clone(), ..Drive::default() }));
    let disk = RefCell::new(Disk::new(Cable(drive.clone())).unwrap());
    let clock = move || now.get();
    let limit = Limit::new(&clock);
    test(&RefCell::new(Server::new(&disk, &limit, 77)), &drive);
    let drive = drive.borrow();
    assert!(drive.asked.iter().all(|&label| label == blk::INFO || label == blk::READ), "{:?}", drive.asked);
    assert!(drive.bytes == bytes, "the stick changed");
}

/// The shell's link to a server.
struct Line<'s, 'a> {
    server: &'s Reader<'a>,
    memory: Memory,
}

impl Link for Line<'_, '_> {
    fn call(&mut self, label: u32, words: [u64; 4], give: bool) -> Result<(u32, [u64; 4]), Failed> {
        let brought = give.then(|| self.memory.clone());
        let (status, words) = self.server.borrow_mut().handle(0, label, words, brought);
        Ok((status as u32, words))
    }

    fn put(&mut self, from: &[u8]) {
        self.memory.0.borrow_mut()[..from.len()].copy_from_slice(from);
    }

    fn take(&mut self, into: &mut [u8]) {
        into.copy_from_slice(&self.memory.0.borrow()[..into.len()]);
    }
}

/// Every entry of the folder.
fn all<L: Link>(client: &mut Client<L>, path: &str) -> Vec<(Vec<u8>, u32, bool, bool)> {
    let (mut out, mut from) = (Vec::new(), 0);
    loop {
        let (entries, next) = client.list(path.as_bytes(), from).unwrap();
        out.extend(entries.iter().map(|e| (e.name().to_vec(), e.size, e.folder, e.findable)));
        match next {
            Some(next) => from = next,
            None => return out,
        }
    }
}

fn content(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 7 + i / 512) as u8).collect()
}

/// Folders, odd names, and a file whose clusters lie out of order.
fn stick() -> (Vec<u8>, Vec<u8>) {
    let mut b = Build::new(Shape { clusters: 1000, ..SMALL });
    let data = content(100_000);
    let docs = b.dir(2, b"DOCS       ");
    let deep = b.dir(docs, b"MY DIR     ");
    b.file(deep, b"A B     TXT", b"a space");
    b.file(docs, b"MEETIN~1TXT", b"notes");
    b.file(docs, b"lower   txt", b"not findable");
    b.file(docs, b"EMPTY      ", b"");
    let first = b.file(docs, b"BIG     BIN", &data);
    // The second and third clusters change places, on disk and in the chain.
    let (one, two) = (b.shape.cluster_at(first + 1), b.shape.cluster_at(first + 2));
    let mut held = b.v[one..one + 512].to_vec();
    b.v.copy_within(two..two + 512, one);
    b.v[two..two + 512].swap_with_slice(&mut held);
    for (from, to) in [(first, first + 2), (first + 2, first + 1), (first + 1, first + 3)] {
        b.set_fat(from, to);
    }
    b.entry(2, b"HUGE    BIN", 0x20, 0, MAX_FILE + 1);
    (b.finish(), data)
}

#[test]
fn folders_names_and_a_fragmented_file_from_end_to_end() {
    let (bytes, data) = stick();
    serve(bytes, |server, _| {
        let mut client = Client::open(Line { server, memory: Memory::new() }).unwrap();
        assert!(client.clean());
        let name = |n: &str| n.as_bytes().to_vec();
        assert_eq!(all(&mut client, ""), [(name("DOCS"), 0, true, true), (name("HUGE.BIN"), MAX_FILE + 1, false, true)]);
        assert_eq!(all(&mut client, "docs"), [
            (name("MY DIR"), 0, true, true),
            (name("MEETIN~1.TXT"), 5, false, true),
            (name("lower.txt"), 12, false, false),
            (name("EMPTY"), 0, false, true),
            (name("BIG.BIN"), data.len() as u32, false, true),
        ]);
        assert_eq!(all(&mut client, "DOCS/MY DIR"), [(name("A B.TXT"), 7, false, true)]);
        let mut buffer = vec![0; BUFFER + 100];
        assert_eq!(client.read(0, &mut buffer), Err(Error::Status(Status::NoFile)));
        assert_eq!(client.file(b"DOCS/MY DIR/A B.TXT"), Ok(7));
        assert_eq!(client.read(2, &mut buffer), Ok(5));
        assert_eq!(&buffer[..5], b"space");
        for from in [0, 1, 511, 70_000, data.len() as u32 - 1, data.len() as u32, u32::MAX] {
            assert_eq!(client.file(b"docs/big.bin"), Ok(data.len() as u32));
            let mut got = Vec::new();
            let mut at = from;
            loop {
                let n = client.read(at, &mut buffer).unwrap();
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buffer[..n]);
                at += n as u32;
            }
            assert_eq!(got, data.get(from as usize..).unwrap_or(&[]), "{from}");
        }
        assert_eq!(client.file(b"DOCS/EMPTY"), Ok(0));
        assert_eq!(client.read(0, &mut buffer), Ok(0));
        for (path, status) in [
            (&b"DOCS/NOPE"[..], Status::NotFound),
            (b"DOCS", Status::NotFound),
            (b"HUGE.BIN", Status::TooLarge),
            (b"DOCS/", Status::BadName),
            (b"/DOCS", Status::BadName),
            (b"DOCS//X", Status::BadName),
            (b"", Status::BadName),
            (b"a*b", Status::BadName),
            (b"caf\xC3\xA9", Status::NotFound),
            (b"caf\xC3", Status::BadName),
        ] {
            assert_eq!(client.file(path), Err(Error::Status(status)), "{path:?}");
            // A `FILE` that failed leaves no file open.
            assert_eq!(client.read(0, &mut buffer), Err(Error::Status(Status::NoFile)));
        }
        assert_eq!(client.file(&[b'A'; MAX_PATH + 1]), Err(Error::Path));
        assert_eq!(client.close(), Ok(()));
    });
}

fn open(server: &Reader, memory: &Memory) -> (Status, [u64; 4]) {
    server.borrow_mut().handle(0, op::OPEN, [VERSION, 0, 0, 0], Some(memory.clone()))
}

fn ask(server: &Reader, badge: u64, label: u32, words: [u64; 4]) -> Status {
    server.borrow_mut().handle(badge, label, words, None).0
}

/// `LIST` or `FILE` of `path`.
fn named(server: &Reader, memory: &Memory, label: u32, path: &[u8]) -> Status {
    memory.0.borrow_mut()[..path.len()].copy_from_slice(path);
    ask(server, 0, label, [77, path.len() as u64, 0, 0])
}

#[test]
fn a_volume_that_cannot_be_read_is_said_and_the_next_call_answered() {
    let base = || Build::new(SMALL).finish();
    let renamed = |name: &[u8; 8]| {
        let mut v = base();
        v[3..11].copy_from_slice(name);
        v
    };
    // An MBR with one partition of the kind, holding the volume.
    let partitioned = |kind: u8| {
        let volume = base();
        let mut v = vec![0; 2048 * 512];
        v[446 + 4] = kind;
        v[446 + 8..446 + 12].copy_from_slice(&2048u32.to_le_bytes());
        v[446 + 12..446 + 16].copy_from_slice(&((volume.len() / 512) as u32).to_le_bytes());
        v[510..512].copy_from_slice(&[0x55, 0xAA]);
        v.extend(volume);
        v
    };
    for (bytes, status) in [
        (renamed(b"NTFS    "), Status::Ntfs),
        (renamed(b"EXFAT   "), Status::ExFat),
        (renamed(b"-FVE-FS-"), Status::BitLocker),
        (partitioned(0xEF), Status::BootStick),
        (vec![0; 512 * 100], Status::NoVolume),
    ] {
        serve(bytes, |server, _| {
            let memory = Memory::new();
            assert_eq!(server.borrow().probe(), status);
            assert_eq!(open(server, &memory), (status, [0; 4]));
            assert_eq!(named(server, &memory, op::LIST, b""), Status::NoSession);
            assert_eq!(open(server, &memory).0, status);
        });
    }
    serve(partitioned(0x0C), |server, _| {
        assert_eq!(server.borrow().probe(), Status::Ok);
        let memory = Memory::new();
        assert_eq!(open(server, &memory), (Status::Ok, [77, 1, 36, 0]));
        // A look at the volume takes nothing from the session.
        assert_eq!(server.borrow().probe(), Status::Ok);
        assert_eq!(named(server, &memory, op::LIST, b""), Status::Ok);
    });
}

#[test]
fn a_dirty_volume_says_so() {
    let mut b = Build::new(SMALL);
    b.set_fat(1, 0x07FF_FFFF);
    serve(b.finish(), |server, _| assert_eq!(open(server, &Memory::new()), (Status::Ok, [77, 0, 36, 0])));
}

#[test]
fn one_session_for_one_caller() {
    let (bytes, _) = stick();
    serve(bytes, |server, _| {
        let memory = Memory::new();
        assert_eq!(named(server, &memory, op::LIST, b""), Status::NoSession);
        assert_eq!(ask(server, 0, op::OPEN, [VERSION, 0, 0, 0]), Status::BadBuffer);
        let other = server.borrow_mut().handle(0, op::OPEN, [VERSION + 1, 0, 0, 0], Some(memory.clone()));
        assert_eq!(other.0, Status::Invalid);
        assert_eq!(open(server, &memory).0, Status::Ok);
        assert_eq!(named(server, &memory, op::LIST, b""), Status::Ok);
        // Another number, another caller, no such call.
        assert_eq!(ask(server, 0, op::LIST, [76, 0, 0, 0]), Status::NoSession);
        assert_eq!(ask(server, 6, op::LIST, [77, 0, 0, 0]), Status::NoGrant);
        assert_eq!(ask(server, 0, 99, [77, 0, 0, 0]), Status::Invalid);
        // A second `OPEN` replaces the buffer, and closes the file.
        assert_eq!(named(server, &memory, op::FILE, b"DOCS/BIG.BIN"), Status::Ok);
        let second = Memory::new();
        assert_eq!(open(server, &second).0, Status::Ok);
        assert_eq!(Rc::strong_count(&memory.0), 1, "the first buffer was not given back");
        assert_eq!(ask(server, 0, op::READ, [77, 0, 10, 0]), Status::NoFile);
        // A `FILE` that fails leaves none open.
        assert_eq!(named(server, &second, op::FILE, b"DOCS/BIG.BIN"), Status::Ok);
        assert_eq!(named(server, &second, op::FILE, b"DOCS/NOPE"), Status::NotFound);
        assert_eq!(ask(server, 0, op::READ, [77, 0, 10, 0]), Status::NoFile);
        assert_eq!(ask(server, 0, op::CLOSE, [77, 0, 0, 0]), Status::Ok);
        assert_eq!(Rc::strong_count(&second.0), 1);
        assert_eq!(ask(server, 0, op::CLOSE, [77, 0, 0, 0]), Status::NoSession);
        // A buffer taken back ends the session.
        for label in [op::LIST, op::FILE, op::READ] {
            assert_eq!(open(server, &memory).0, Status::Ok);
            assert_eq!(named(server, &memory, op::FILE, b"DOCS/BIG.BIN"), Status::Ok);
            memory.1.set(true);
            assert_eq!(ask(server, 0, label, [77, 3, 10, 0]), Status::BadBuffer, "{label}");
            memory.1.set(false);
            assert_eq!(ask(server, 0, label, [77, 3, 10, 0]), Status::NoSession);
        }
    });
}

#[test]
fn a_request_that_takes_too_long_is_given_up_and_the_next_is_not() {
    let (bytes, _) = stick();
    serve(bytes, |server, drive| {
        let memory = Memory::new();
        drive.borrow_mut().read_ns = REQUEST_NS;
        assert_eq!(open(server, &memory).0, Status::GaveUp);
        drive.borrow_mut().read_ns = 0;
        assert_eq!(open(server, &memory).0, Status::Ok);
        drive.borrow_mut().read_ns = REQUEST_NS;
        for (label, path) in [(op::LIST, "DOCS/MY DIR"), (op::FILE, "DOCS/BIG.BIN")] {
            let reads = drive.borrow().asked.len();
            assert_eq!(named(server, &memory, label, path.as_bytes()), Status::GaveUp);
            assert_eq!(drive.borrow().asked.len(), reads + 1, "no call is begun after the time");
        }
        drive.borrow_mut().read_ns = 0;
        assert_eq!(named(server, &memory, op::FILE, b"DOCS/BIG.BIN"), Status::Ok);
    });
}

#[test]
fn a_disk_call_that_is_not_answered_opens_the_disk_session_again() {
    let (bytes, _) = stick();
    serve(bytes.clone(), |server, drive| {
        let memory = Memory::new();
        assert_eq!(open(server, &memory).0, Status::Ok);
        drive.borrow_mut().hang = true;
        assert_eq!(named(server, &memory, op::FILE, b"DOCS/BIG.BIN"), Status::Failed);
        assert_eq!(drive.borrow().opens, 1);
        assert_eq!(named(server, &memory, op::FILE, b"DOCS/BIG.BIN"), Status::Ok);
        assert_eq!(drive.borrow().opens, 2);
    });
    // A disk of another size after it: nothing more is read.
    let drive = Rc::new(RefCell::new(Drive { bytes, ..Drive::default() }));
    let disk = RefCell::new(Disk::new(Cable(drive.clone())).unwrap());
    let clock = || 0;
    let limit = Limit::new(&clock);
    let server = RefCell::new(Server::new(&disk, &limit, 77));
    let memory = Memory::new();
    drive.borrow_mut().hang = true;
    assert_eq!(open(&server, &memory).0, Status::Failed);
    assert!(!disk.borrow().changed());
    drive.borrow_mut().bytes.extend([0; 512]);
    let asked = drive.borrow().asked.len();
    assert_eq!(open(&server, &memory).0, Status::Failed);
    assert!(disk.borrow().changed());
    assert_eq!(drive.borrow().asked[asked..], [blk::INFO]);
}

#[test]
fn no_call_to_the_disk_is_begun_after_the_time() {
    let (bytes, _) = stick();
    // What the session's `OPEN` and `INFO` take after a call was not answered:
    // the calls that are begun, `OPEN` counted apart.
    for (other_ns, asked) in [(REQUEST_NS, vec![]), (REQUEST_NS / 2, vec![blk::INFO])] {
        serve(bytes.clone(), |server, drive| {
            let memory = Memory::new();
            assert_eq!(open(server, &memory).0, Status::Ok);
            drive.borrow_mut().hang = true;
            assert_eq!(named(server, &memory, op::FILE, b"DOCS/BIG.BIN"), Status::Failed);
            drive.borrow_mut().other_ns = other_ns;
            let (before, opens) = (drive.borrow().asked.len(), drive.borrow().opens);
            assert_eq!(named(server, &memory, op::FILE, b"DOCS/BIG.BIN"), Status::GaveUp);
            assert_eq!(drive.borrow().asked[before..], asked[..]);
            assert_eq!(drive.borrow().opens, opens + 1);
            drive.borrow_mut().other_ns = 0;
            assert_eq!(named(server, &memory, op::FILE, b"DOCS/BIG.BIN"), Status::Ok);
        });
    }
    // A read of several sectors of a folder that is not answered in time, and
    // is tried again a sector at a time: not even `OPEN` is begun.
    let mut b = Build::new(SMALL);
    let dir = b.dir(2, b"DIR        ");
    b.fill(dir, 40);
    serve(b.finish(), |server, drive| {
        let memory = Memory::new();
        assert_eq!(open(server, &memory).0, Status::Ok);
        let opens = drive.borrow().opens;
        {
            let mut drive = drive.borrow_mut();
            (drive.hang_ns, drive.hang_on) = (REQUEST_NS, Some(2));
        }
        assert_eq!(named(server, &memory, op::LIST, b"DIR"), Status::GaveUp);
        assert_eq!(drive.borrow().opens, opens);
    });
    // One read of the FAT code in several transfers.
    let data = content(8192);
    let mut b = Build::new(Shape { per_cluster: 16, ..SMALL });
    b.file(2, b"A       BIN", &data);
    let drive = Rc::new(RefCell::new(Drive { bytes: b.finish(), transfer: 512, ..Drive::default() }));
    let disk = RefCell::new(Disk::new(Cable(drive.clone())).unwrap());
    let now = drive.borrow().now.clone();
    let clock = move || now.get();
    let limit = Limit::new(&clock);
    let server = RefCell::new(Server::new(&disk, &limit, 77));
    let memory = Memory::new();
    assert_eq!(open(&server, &memory).0, Status::Ok);
    assert_eq!(named(&server, &memory, op::FILE, b"A.BIN"), Status::Ok);
    drive.borrow_mut().read_ns = REQUEST_NS / 3 + 1;
    let before = drive.borrow().asked.len();
    assert_eq!(ask(&server, 0, op::READ, [77, 0, 8192, 0]), Status::GaveUp);
    assert_eq!(drive.borrow().asked.len(), before + 3);
}

#[test]
fn a_call_that_brought_no_answer_finishes_the_session() {
    for failed in [Failed::TimedOut, Failed::Gone, Failed::Other] {
        // Which call brings no answer: LIST, FILE or READ.
        for lost in 0..3 {
            let mut answers = vec![OPENED, Ok((0, [10, 0, 0, 0])), Err(failed)];
            if lost == 0 {
                answers = vec![OPENED, Err(failed)];
            }
            // Answers that would be taken, if anything were still asked.
            answers.extend([Ok((0, [0, 0, NO_NEXT, 0])); 4]);
            let (calls, puts) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
            let link = Liar { answers, calls: calls.clone(), puts: puts.clone(), ..Liar::default() };
            let mut client = Client::open(link).unwrap();
            let gone = Error::Call(failed);
            match lost {
                0 => assert_eq!(client.list(b"", 0).map(drop), Err(gone)),
                1 => {
                    client.file(b"A").unwrap();
                    assert_eq!(client.file(b"B"), Err(gone));
                }
                _ => {
                    client.file(b"A").unwrap();
                    assert_eq!(client.read(0, &mut [0; 8]), Err(gone));
                }
            }
            let (calls_then, puts_then) = (calls.get(), puts.get());
            assert_eq!(client.list(b"X", 0).map(drop), Err(gone));
            assert_eq!(client.file(b"SIX.TXT"), Err(gone));
            assert_eq!(client.file(&[b'A'; MAX_PATH + 1]), Err(gone));
            assert_eq!(client.read(0, &mut [0; 8]), Err(gone));
            assert_eq!(client.read(0, &mut []), Err(gone));
            assert_eq!(client.close(), Err(gone));
            assert_eq!((calls.get(), puts.get()), (calls_then, puts_then), "asked or written after it");
        }
    }
}

#[test]
fn a_shared_buffer_is_revoked_before_it_is_deleted() {
    let order = RefCell::new(Vec::new());
    give_back(|| order.borrow_mut().push("revoke"), || order.borrow_mut().push("delete"));
    assert_eq!(*order.borrow(), ["revoke", "delete"]);
}

#[test]
fn a_listing_is_no_longer_than_a_folder() {
    let mut two = Vec::new();
    for name in [&b"A"[..], b"B"] {
        Entry::new(name, 0, false, true).unwrap().encode(&mut two);
    }
    let n = two.len() as u64;
    let list = |count, bytes, next: u64, from| lied([count, bytes, next, 0], two.clone()).list(b"", from).map(drop);
    let most = u64::from(MAX_ENTRIES);
    assert_eq!(list(0, 0, most, 0), Ok(()));
    assert_eq!(list(0, 0, most + 1, 0), Err(Error::Answer));
    assert_eq!(list(0, 0, u64::from(u32::MAX), 0), Err(Error::Answer));
    // Two entries need two places.
    assert_eq!(list(2, n, 9, 7), Ok(()));
    assert_eq!(list(2, n, 8, 7), Err(Error::Answer));
    assert_eq!(list(2, n, NO_NEXT, MAX_ENTRIES - 2), Ok(()));
    assert_eq!(list(2, n, NO_NEXT, MAX_ENTRIES - 1), Err(Error::Answer));
    assert_eq!(list(2, n, NO_NEXT, u32::MAX), Err(Error::Answer));
}

#[test]
fn any_request_is_answered() {
    let (bytes, _) = stick();
    serve(bytes, |server, _| {
        let memory = Memory::new();
        let mut random = Random(0x1234_5678);
        assert_eq!(open(server, &memory).0, Status::Ok);
        for _ in 0..20_000 {
            let label = random.below(7) as u32;
            let mut words = [0; 4];
            for word in &mut words {
                *word = match random.below(4) {
                    0 => random.next(),
                    1 => u64::MAX,
                    2 => random.below(300) as u64,
                    _ => [0, 1, 511, BUFFER as u64, BUFFER as u64 + 1, u32::MAX as u64 + 1][random.below(6)],
                };
            }
            if random.below(2) == 0 {
                words[0] = if label == op::OPEN { VERSION } else { 77 };
            }
            for byte in memory.0.borrow_mut().iter_mut().take(64) {
                *byte = b"DOCSBIG./ \0\xff"[random.below(12)];
            }
            let brought = (random.below(3) == 0).then(|| memory.clone());
            server.borrow_mut().handle(5 + u64::from(random.below(8) == 0), label, words, brought);
        }
        assert_eq!(open(server, &memory).0, Status::Ok);
    });
}

/// A `usbread` that answers what the test says.
#[derive(Default)]
struct Liar {
    answers: Vec<Result<(u32, [u64; 4]), Failed>>,
    buffer: Vec<u8>,
    calls: Rc<Cell<usize>>,
    /// Times the buffer was written.
    puts: Rc<Cell<usize>>,
    /// The facts of `OPENED` have been taken: the buffer is what was lied.
    opened: bool,
}

impl Link for Liar {
    fn call(&mut self, _: u32, _: [u64; 4], _: bool) -> Result<(u32, [u64; 4]), Failed> {
        self.calls.set(self.calls.get() + 1);
        self.answers.remove(0)
    }

    fn put(&mut self, _: &[u8]) {
        self.puts.set(self.puts.get() + 1);
    }

    fn take(&mut self, into: &mut [u8]) {
        let from = if std::mem::replace(&mut self.opened, true) { self.buffer.clone() } else { PLAIN.encode().unwrap() };
        for (i, byte) in into.iter_mut().enumerate() {
            *byte = from.get(i).copied().unwrap_or(0);
        }
    }
}

/// The facts of a volume with nothing to say of itself.
const PLAIN: Facts = Facts { serial: 0, sector: 512, sectors: 1, guid: None, label: Vec::new(), partition: String::new() };
const OPENED: Result<(u32, [u64; 4]), Failed> = Ok((0, [9, 1, 36, 0]));

fn lied(answer: [u64; 4], buffer: Vec<u8>) -> Client<Liar> {
    let link = Liar { answers: vec![OPENED, Ok((0, answer))], buffer, ..Liar::default() };
    Client::open(link).unwrap()
}

#[test]
fn an_answer_that_does_not_hold_together_is_refused() {
    let mut one = Vec::new();
    Entry::new(b"A.TXT", 3, false, true).unwrap().encode(&mut one);
    let n = one.len() as u64;
    let list = |answer, buffer: &[u8], from| lied(answer, buffer.to_vec()).list(b"", from);
    assert!(list([1, n, NO_NEXT, 0], &one, 0).is_ok());
    assert!(list([1, n, 8, 0], &one, 7).is_ok());
    // Where to go on is not past where it was, or is no place.
    for next in [7, 6, 0, u64::from(u32::MAX) + 1] {
        assert_eq!(list([1, n, next, 0], &one, 7), Err(Error::Answer), "{next}");
    }
    // Counts and lengths that are not of what is there.
    for (count, bytes) in [(0, n), (2, n), (1, n - 1), (1, n + 1), (u64::MAX, n), (1, BUFFER as u64 + 1), (1, u64::MAX)] {
        assert_eq!(list([count, bytes, NO_NEXT, 0], &one, 0), Err(Error::Answer), "{count} {bytes}");
    }
    for (at, value) in [(0, 4), (0, 0x80), (1, 13), (1, 255)] {
        let mut bad = one.clone();
        bad.resize(400, 0);
        bad[at] = value;
        let bytes = if at == 1 { 6 + u64::from(value) } else { n };
        assert_eq!(list([1, bytes, NO_NEXT, 0], &bad, 0), Err(Error::Answer), "{at} {value}");
    }
    for size in [u64::from(MAX_FILE) + 1, u64::MAX] {
        assert_eq!(lied([size, 0, 0, 0], vec![]).file(b"A"), Err(Error::Answer));
    }
    let open = |answer| Client::open(Liar { answers: vec![answer], ..Liar::default() }).map(|_| ());
    assert_eq!(open(Ok((0, [0, 1, 0, 0]))), Err(Error::Answer));
    assert_eq!(open(Ok((999, [1, 1, 0, 0]))), Err(Error::Answer));
    assert_eq!(open(Ok((Status::Ntfs as u32, [0; 4]))), Err(Error::Status(Status::Ntfs)));
    assert_eq!(open(Err(Failed::TimedOut)), Err(Error::Call(Failed::TimedOut)));
}

#[test]
fn a_read_that_gives_too_much_or_nothing_is_refused() {
    for (got, fine) in [(1, true), (8, true), (0, false), (9, false), (BUFFER as u64, false), (u64::MAX, false)] {
        let answers = vec![OPENED, Ok((0, [10, 0, 0, 0])), Ok((0, [got, 0, 0, 0]))];
        let mut client = Client::open(Liar { answers, ..Liar::default() }).unwrap();
        client.file(b"A").unwrap();
        let read = client.read(2, &mut [0; 8]);
        assert_eq!(read, if fine { Ok(got as usize) } else { Err(Error::Answer) }, "{got}");
    }
}

#[test]
fn a_call_that_finds_the_reader_gone_at_open_is_made_once_more() {
    for (answers, want, calls) in [
        (vec![Err(Failed::Gone), OPENED], Ok(()), 2),
        (vec![Err(Failed::Gone), Ok((Status::NoStick as u32, [0; 4]))], Err(Error::Status(Status::NoStick)), 2),
        (vec![Err(Failed::Gone), Err(Failed::Gone)], Err(Error::Call(Failed::Gone)), 2),
        (vec![Err(Failed::TimedOut)], Err(Error::Call(Failed::TimedOut)), 1),
    ] {
        let count = Rc::new(Cell::new(0));
        let link = Liar { answers, calls: count.clone(), ..Liar::default() };
        assert_eq!(Client::open(link).map(|_| ()), want);
        assert_eq!(count.get(), calls);
    }
}

#[test]
fn any_answer_is_taken_or_refused() {
    let mut random = Random(0x9e37_79b9);
    for _ in 0..20_000 {
        let word = |random: &mut Random| match random.below(4) {
            0 => random.next(),
            1 => u64::MAX,
            _ => random.below(100) as u64,
        };
        let mut answers = vec![OPENED];
        for _ in 0..3 {
            let words = [word(&mut random), word(&mut random), word(&mut random), word(&mut random)];
            let label = if random.below(4) == 0 { random.below(30) as u32 } else { 0 };
            answers.push(Ok((label, words)));
        }
        let buffer = (0..100).map(|_| random.below(14) as u8).collect();
        let mut client = Client::open(Liar { answers, buffer, ..Liar::default() }).unwrap();
        let _ = client.list(b"X", random.below(100) as u32);
        if client.file(b"X").is_ok() {
            let _ = client.read(random.below(100) as u32, &mut [0; 64]);
        }
    }
}

#[test]
fn entries_go_and_come_and_paths_split_at_slashes_only() {
    let names: [(&[u8], u32, bool, bool); 4] = [
        (b"A B.TXT", 7, false, true),
        (b"", 0, false, false),
        (b"\xe5\x80.BIN", u32::MAX, false, false),
        (b"TWELVE~1.BIN", 0, true, true),
    ];
    let mut bytes = Vec::new();
    let entries: Vec<Entry> = names.iter().map(|&(n, s, f, a)| Entry::new(n, s, f, a).unwrap()).collect();
    entries.iter().for_each(|e| e.encode(&mut bytes));
    assert_eq!(decode_entries(&bytes, 4), Some(entries));
    assert_eq!(Entry::new(b"thirteen.char", 0, false, false), None);
    let short = Entry::new(b"A~1", 0, false, false).unwrap();
    assert_eq!(short.clone().with_long(""), None);
    assert_eq!(short.clone().with_long(&"a".repeat(LONG_MAX + 1)), None);
    let longest = short.clone().with_long(&"\u{2211}".repeat(255)).unwrap();
    assert_eq!(longest.long_name().map(str::len), Some(LONG_MAX));
    let mut full = Vec::new();
    (0..PIECE).for_each(|_| longest.encode(&mut full));
    assert!(full.len() <= BUFFER);
    assert_eq!(decode_entries(&full, PIECE as u64), Some(vec![longest; PIECE as usize]));
    assert!(short.with_long(&"a".repeat(LONG_MAX)).is_some());
    assert_eq!(split_path(b""), Some(vec![]));
    assert_eq!(split_path(b"A B/c d.e f"), Some(vec!["A B", "c d.e f"]));
    let deep = ["ABCDEFGH.IJK"; 16].join("/");
    assert_eq!(split_path(deep.as_bytes()).map(|p| p.len()), Some(16));
    let too_deep = ["a"; 17].join("/");
    let too_long = [b'a'; MAX_PATH + 1];
    for bad in [&b"/"[..], b"a/", b"/a", b"a//b", b"\xff", &too_long, too_deep.as_bytes()] {
        assert_eq!(split_path(bad), None, "{bad:?}");
    }
}

#[test]
fn a_shown_name_typed_back_is_the_name() {
    assert_eq!(typed("docs/caf\\u{e9} \\u{1f600}.txt").as_deref(), Some("docs/caf\u{e9} \u{1f600}.txt"));
    assert_eq!(typed("plain/MEETIN~1.TXT").as_deref(), Some("plain/MEETIN~1.TXT"));
    for bad in ["a\\b", "\\u{}", "\\u{d800}", "\\u{110000}", "\\u{2f}", "\\u{+41}", "\\u{41", "\\x41", "\\"] {
        assert_eq!(typed(bad), None, "{bad:?}");
    }
}

#[test]
fn a_name_that_looks_like_an_earlier_one_is_told() {
    let entry = |short: &[u8], long: Option<&str>| {
        let entry = Entry::new(short, 0, false, true).unwrap();
        long.map_or(entry.clone(), |long| entry.with_long(long).unwrap())
    };
    let mut seen = Seen::default();
    let mut take = |short: &[u8], long: Option<&str>| {
        let like = seen.take(&entry(short, long));
        (like.unsure, like.taken)
    };
    // A long name with a space that could be a short one, before the file that
    // has it as its short name, and after.
    assert_eq!(take(b"MYNOTE~1.TXT", Some("my notes.txt")), (true, false));
    assert_eq!(take(b"MY NOTES.TXT", None), (true, false));
    assert_eq!(take(b"MYNOTE~2.TXT", Some("My Notes.txt")), (true, false));
    assert_eq!(take(b"SAMENA~1.TXT", Some("same name.txt")), (false, false));
    assert_eq!(take(b"SAMENA~2.TXT", Some("Same Name.txt")), (true, false));
    assert_eq!(take(b"OTHER.TXT", None), (false, false));
    // One short name twice, as macOS writes it.
    assert_eq!(take(b"MEETIN~2.TXT", Some("Meeting notes.txt")), (false, false));
    assert_eq!(take(b"MEETIN~2.TXT", Some("Meeting notes 2.txt")), (false, true));
    assert_eq!(take(b"other.txt", None), (true, true));
}

#[test]
fn an_open_says_what_tells_the_volume_from_others_and_the_port() {
    let mut b = Build::new(SMALL);
    b.v[67..71].copy_from_slice(&0x0102_0304u32.to_le_bytes());
    b.entry(2, b"MY STICK   ", 0x08, 0, 0);
    let want = Facts {
        serial: 0x0102_0304,
        sector: 512,
        sectors: SMALL.sectors() as u64,
        guid: Some([8; 16]),
        label: b"MY STICK   ".to_vec(),
        partition: "Holiday".into(),
    };
    serve(gpt_named(&b.finish(), 0, "Holiday"), |server, _| {
        server.borrow_mut().set_port(0x13);
        let client = Client::open(Line { server, memory: Memory::new() }).unwrap();
        assert_eq!((client.facts(), client.port()), (&want, 0x13));
    });
    // A refusal says the port too, and nothing else.
    let mut ntfs = vec![0; 1 << 20];
    ntfs[0] = 0xEB;
    ntfs[2] = 0x90;
    ntfs[3..11].copy_from_slice(b"NTFS    ");
    ntfs[510..512].copy_from_slice(&[0x55, 0xAA]);
    serve(ntfs, |server, _| {
        server.borrow_mut().set_port(3);
        let refused = Client::look(Line { server, memory: Memory::new() }).map(drop);
        assert_eq!(refused, Err((Error::Status(Status::Ntfs), 3)));
    });
}

#[test]
fn facts_go_and_come_and_hostile_ones_are_refused() {
    let longest = Facts {
        serial: u32::MAX,
        sector: 4096,
        sectors: u64::MAX,
        guid: Some([0xff; 16]),
        label: vec![0xff; LABEL_MAX],
        partition: "x".repeat(PARTITION_MAX),
    };
    for facts in [PLAIN, longest.clone()] {
        assert_eq!(Facts::decode(&facts.encode().unwrap()), Some(facts));
    }
    assert_eq!(longest.encode().unwrap().len(), FACTS_MAX);
    assert_eq!(Facts { label: vec![b'a'; LABEL_MAX + 1], ..PLAIN }.encode(), None);
    assert_eq!(Facts { partition: "a".repeat(PARTITION_MAX + 1), ..PLAIN }.encode(), None);
    let good = Facts { label: b"A".to_vec(), partition: "b".into(), ..PLAIN }.encode().unwrap();
    assert!(Facts::decode(&good).is_some());
    for length in (0..good.len()).chain([good.len() + 1]) {
        let mut cut = good.clone();
        cut.resize(length, 0);
        assert_eq!(Facts::decode(&cut), None, "{length}");
    }
    // The sector size, the two flags, the lengths, a GUID that is not there,
    // and a name that is not text.
    for (at, value) in [(5, 3), (16, 2), (17, 12), (17, 0), (18, 109), (18, 0), (19, 1), (20, 1), (good.len() - 1, 0xff)] {
        let mut bad = good.clone();
        bad[at] = value;
        assert_eq!(Facts::decode(&bad), None, "{at} {value}");
    }
    // Any bytes are taken or refused.
    let mut random = Random(0x5eed);
    for _ in 0..50_000 {
        let mut bytes = good.clone();
        for _ in 0..=random.below(4) {
            let at = random.below(bytes.len());
            bytes[at] = random.next() as u8;
        }
        bytes.truncate(random.below(bytes.len() + 1).max(36));
        let _ = Facts::decode(&bytes);
    }
    // What `OPEN` says of their length, and a session of 0.
    for words in [[9, 1, 0, 0], [9, 1, 35, 0], [9, 1, FACTS_MAX as u64 + 1, 0], [9, 1, u64::MAX, 0], [0, 1, 36, 0]] {
        let open = Client::open(Liar { answers: vec![Ok((0, words))], ..Liar::default() }).map(drop);
        assert_eq!(open, Err(Error::Answer), "{words:?}");
    }
}

// A program's grant of folders (docs/design-posix.md 8.2).

/// `IN` with `A.TXT` and `SUB/B.TXT`, and beside it `OUT/SECRET.TXT` and
/// `ROOT.TXT`, which no grant of `IN` reaches.
fn two_folders() -> Build {
    let mut b = Build::new(Shape { clusters: 1000, ..SMALL });
    let inside = b.dir(2, b"IN         ");
    let out = b.dir(2, b"OUT        ");
    b.file(inside, b"A       TXT", b"inside a");
    b.named(inside, "a long name.txt", b"ALONGN~1TXT");
    b.file(inside, b"ALONGN~1TXT", b"long");
    let sub = b.dir(inside, b"SUB        ");
    b.file(sub, b"B       TXT", b"inside b");
    b.file(out, b"SECRET  TXT", b"outside");
    b.file(2, b"ROOT    TXT", b"at the root");
    b
}

fn put(memory: &Memory, bytes: &[u8]) {
    memory.0.borrow_mut()[..bytes.len()].copy_from_slice(bytes);
}

/// The paths as `GRANT` takes them.
fn paths(folders: &[&str]) -> Vec<u8> {
    folders.iter().flat_map(|f| (f.len() as u16).to_le_bytes().into_iter().chain(f.bytes())).collect()
}

fn grant(server: &Reader, shell: &Memory, folders: &[&str]) -> (Status, u64) {
    let bytes = paths(folders);
    put(shell, &bytes);
    static NUMBERS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1000);
    let number = NUMBERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (status, words) = server.borrow_mut().handle(0, op::GRANT, [77, bytes.len() as u64, folders.len() as u64, number], None);
    (status, words[0])
}

fn attach(server: &Reader, badge: u64, memory: &Memory) -> Status {
    server.borrow_mut().handle(badge, op::ATTACH, [VERSION, 0, 0, 0], Some(memory.clone())).0
}

/// A program's `FILE` of `path` below the folder `root`, and its bytes, with
/// the wait between the two that a program's requests have.
fn take(server: &Reader, drive: &Rc<RefCell<Drive>>, badge: u64, memory: &Memory, root: u64, path: &[u8]) -> Result<Vec<u8>, Status> {
    put(memory, path);
    let (status, words) = server.borrow_mut().handle(badge, op::FILE, [77, path.len() as u64, root, 0], None);
    if status != Status::Ok {
        return Err(status);
    }
    let size = words[0] as usize;
    let now = drive.borrow().now.clone();
    now.set(now.get() + PROGRAM_NS);
    match server.borrow_mut().handle(badge, op::READ, [77, 0, size as u64, 0], None) {
        (Status::Ok, words) => Ok(memory.0.borrow()[..words[0] as usize].to_vec()),
        (status, _) => Err(status),
    }
}

/// As [`take`], a while after whatever a program asked before.
fn later(server: &Reader, drive: &Rc<RefCell<Drive>>, badge: u64, memory: &Memory, root: u64, path: &[u8]) -> Result<Vec<u8>, Status> {
    let now = drive.borrow().now.clone();
    now.set(now.get() + PROGRAM_NS);
    let found = take(server, drive, badge, memory, root, path);
    now.set(now.get() + PROGRAM_NS);
    found
}

#[test]
fn a_program_reads_below_its_folder_and_nowhere_else() {
    serve(two_folders().finish(), |server, drive| {
        let shell = Memory::new();
        assert_eq!(open(server, &shell).0, Status::Ok);
        let (status, badge) = grant(server, &shell, &["in"]);
        assert_eq!(status, Status::Ok);
        let memory = Memory::new();
        assert_eq!(attach(server, badge, &memory), Status::Ok);
        let read = |root, path: &str| later(server, drive, badge, &memory, root, path.as_bytes());
        assert_eq!(read(0, "a.txt").unwrap(), b"inside a");
        assert_eq!(read(0, "a long name.txt").unwrap(), b"long");
        assert_eq!(read(0, "ALONGN~1.TXT").unwrap(), b"long");
        assert_eq!(read(0, "SUB/B.TXT").unwrap(), b"inside b");
        for path in ["..", "../OUT/SECRET.TXT", "../ROOT.TXT", "SUB/../../ROOT.TXT", ".", "SUB/..", "OUT/SECRET.TXT", "ROOT.TXT"] {
            let refused = read(0, path).unwrap_err();
            assert!(matches!(refused, Status::NotFound | Status::BadName), "{path}: {refused:?}");
        }
        for path in ["/ROOT.TXT", "A.TXT/", "SUB//B.TXT"] {
            assert_eq!(read(0, path), Err(Status::BadName), "{path}");
        }
        for root in [1, 4, u64::MAX] {
            assert_eq!(read(root, "A.TXT"), Err(Status::Invalid), "{root}");
        }
        // What it lists is its folder.
        drive.borrow().now.set(drive.borrow().now.get() + PROGRAM_NS);
        let mut client = Client::attach(Held { server, badge, memory: Memory::new() }).unwrap();
        let (entries, _) = client.list(b"", 0).unwrap();
        let names: Vec<_> = entries.iter().map(|e| e.name().to_vec()).collect();
        assert_eq!(names, [b"A.TXT".to_vec(), b"ALONGN~1.TXT".to_vec(), b"SUB".to_vec()]);
    });
}

/// A program built with version 4 of the protocol, which it keeps in the pool, reads a folder of a stick as before.
#[test]
fn a_program_of_version_4_reads_its_folder() {
    serve(two_folders().finish(), |server, drive| {
        let shell = Memory::new();
        assert_eq!(open(server, &shell).0, Status::Ok);
        let (status, badge) = grant(server, &shell, &["IN"]);
        assert_eq!(status, Status::Ok);
        let memory = Memory::new();
        assert_eq!(server.borrow_mut().handle(badge, op::ATTACH, [4, 0, 0, 0], Some(memory.clone())).0, Status::Ok);
        assert_eq!(later(server, drive, badge, &memory, 0, b"A.TXT").unwrap(), b"inside a");
    });
}

/// A program's capability.
struct Held<'s, 'a> {
    server: &'s Reader<'a>,
    badge: u64,
    memory: Memory,
}

impl Link for Held<'_, '_> {
    fn call(&mut self, label: u32, words: [u64; 4], give: bool) -> Result<(u32, [u64; 4]), Failed> {
        let brought = give.then(|| self.memory.clone());
        let (status, words) = self.server.borrow_mut().handle(self.badge, label, words, brought);
        Ok((status as u32, words))
    }

    fn put(&mut self, from: &[u8]) {
        put(&self.memory, from);
    }

    fn take(&mut self, into: &mut [u8]) {
        into.copy_from_slice(&self.memory.0.borrow()[..into.len()]);
    }
}

/// Every request with every kind of badge.
#[test]
fn what_each_badge_may_ask() {
    serve(two_folders().finish(), |server, drive| {
        let shell = Memory::new();
        assert_eq!(open(server, &shell).0, Status::Ok);
        let badge = grant(server, &shell, &["IN"]).1;
        let gone = grant(server, &shell, &["OUT"]).1;
        assert_eq!(ask(server, 0, op::UNGRANT, [gone, 0, 0, 0]), Status::Ok);
        let labels = 0..=10;
        for unknown in [gone, badge + 1, 1 << 63, u64::MAX] {
            for label in labels.clone() {
                let memory = Memory::new();
                let answer = server.borrow_mut().handle(unknown, label, [77, 0, 0, 0], Some(memory.clone()));
                assert_eq!(answer, (Status::NoGrant, [0; 4]), "{unknown} {label}");
                assert_eq!(server.borrow_mut().takes(unknown, label), None);
                assert_eq!(Rc::strong_count(&memory.0), 1);
            }
        }
        let memory = Memory::new();
        assert_eq!(ask(server, badge, op::LIST, [77, 0, 0, 0]), Status::NoSession);
        assert_eq!(attach(server, badge, &memory), Status::Ok);
        for label in [0, op::OPEN, op::GRANT, op::UNGRANT, 9, 10] {
            let other = Memory::new();
            // The words the shell would use, for a number that is there.
            put(&memory, &paths(&["OUT"]));
            for words in [[VERSION, 0, 0, 0], [77, 5, 1, 0], [badge, 0, 0, 0]] {
                let answer = server.borrow_mut().handle(badge, label, words, Some(other.clone()));
                assert_eq!(answer, (Status::Invalid, [0; 4]), "{label}");
            }
            assert_eq!(server.borrow_mut().takes(badge, label), None);
        }
        // The shell's session and the program's grant are as they were.
        assert_eq!(later(server, drive, badge, &memory, 0, b"A.TXT").unwrap(), b"inside a");
        assert_eq!(named(server, &shell, op::LIST, b"OUT"), Status::Ok);
        // The shell brings no buffer as a program does.
        assert_eq!(attach(server, 0, &Memory::new()), Status::Invalid);
        assert_eq!(server.borrow_mut().takes(0, op::ATTACH), None);
        assert_eq!(server.borrow_mut().takes(0, op::OPEN), Some(0));
        assert!(server.borrow_mut().takes(badge, op::ATTACH).is_some_and(|place| (1..=GRANTS).contains(&place)));
        // A client of another version. A program's `ATTACH` alone takes version 4 still.
        let answer = server.borrow_mut().handle(0, op::OPEN, [4, 0, 0, 0], Some(Memory::new()));
        assert_eq!(answer.0, Status::Invalid);
        for version in [3, VERSION + 1] {
            for (badge, label) in [(0, op::OPEN), (badge, op::ATTACH)] {
                let answer = server.borrow_mut().handle(badge, label, [version, 0, 0, 0], Some(Memory::new()));
                assert_eq!(answer.0, Status::Invalid, "{version}");
            }
        }
    });
}

#[test]
fn what_a_grant_is_not_made_of() {
    serve(two_folders().finish(), |server, _| {
        let shell = Memory::new();
        assert_eq!(grant(server, &shell, &["IN"]).0, Status::NoSession);
        assert_eq!(open(server, &shell).0, Status::Ok);
        assert_eq!(grant(server, &shell, &[""]).0, Status::BadName);
        assert_eq!(grant(server, &shell, &["ROOT.TXT"]).0, Status::NotFound);
        assert_eq!(grant(server, &shell, &["IN", "NOPE"]).0, Status::NotFound);
        assert_eq!(grant(server, &shell, &["IN/.."]).0, Status::BadName);
        assert_eq!(grant(server, &shell, &[]).0, Status::Invalid);
        assert_eq!(grant(server, &shell, &["IN"; 5]).0, Status::Invalid);
        for words in [[77, 3, 1, 0], [77, 4, 2, 0], [77, u64::MAX, 1, 0]] {
            put(&shell, &paths(&["IN"]));
            assert_eq!(ask(server, 0, op::GRANT, words), Status::Invalid, "{words:?}");
        }
        // Another number is another stick's reader.
        assert_eq!(ask(server, 0, op::GRANT, [76, 4, 1, 0]), Status::NoSession);
        // Bounded, and the shell's place is not one of them.
        let badges: Vec<u64> = (0..GRANTS).map(|_| grant(server, &shell, &["IN"]).1).collect();
        assert_eq!(grant(server, &shell, &["IN"]).0, Status::NoRoom);
        let places: Vec<_> = badges.iter().map(|&b| server.borrow_mut().takes(b, op::ATTACH).unwrap()).collect();
        let mut apart = places.clone();
        apart.sort();
        apart.dedup();
        assert_eq!(apart.len(), GRANTS);
        assert_eq!(open(server, &shell).0, Status::Ok);
        assert_eq!(ask(server, 0, op::UNGRANT, [badges[1], 0, 0, 0]), Status::Ok);
        assert_eq!(ask(server, 0, op::UNGRANT, [badges[1], 0, 0, 0]), Status::NoGrant);
        let new = grant(server, &shell, &["IN"]).1;
        assert!(!badges.contains(&new));
    });
}

/// What stays behind when a program, the shell or `usbread` ends.
#[test]
fn what_an_end_leaves() {
    serve(two_folders().finish(), |server, drive| {
        let shell = Memory::new();
        assert_eq!(open(server, &shell).0, Status::Ok);
        let badge = grant(server, &shell, &["IN"]).1;
        let memory = Memory::new();
        assert_eq!(attach(server, badge, &memory), Status::Ok);
        assert_eq!(later(server, drive, badge, &memory, 0, b"A.TXT").unwrap(), b"inside a");
        // The program ends: its memory is gone, and the next look at it gives
        // the buffer up.
        memory.1.set(true);
        assert_eq!(later(server, drive, badge, &memory, 0, b"A.TXT"), Err(Status::BadBuffer));
        assert_eq!(Rc::strong_count(&memory.0), 1);
        // The shell takes the grant back, and the buffer of one that did not
        // end goes with it.
        let second = Memory::new();
        assert_eq!(attach(server, badge, &second), Status::Ok);
        assert_eq!(ask(server, 0, op::UNGRANT, [badge, 0, 0, 0]), Status::Ok);
        assert_eq!(Rc::strong_count(&second.0), 1);
        assert_eq!(ask(server, badge, op::READ, [77, 0, 1, 0]), Status::NoGrant);
        // The shell closes and opens: grants stay, and are still bounded.
        let kept = grant(server, &shell, &["IN"]).1;
        assert_eq!(ask(server, 0, op::CLOSE, [77, 0, 0, 0]), Status::Ok);
        assert_eq!(attach(server, kept, &second), Status::Ok);
        assert_eq!(later(server, drive, kept, &second, 0, b"A.TXT").unwrap(), b"inside a");
        // `usbread` ends: the next one, on the same stick, knows none of it.
        let other = RefCell::new(Disk::new(Cable(drive.clone())).unwrap());
        let now = drive.borrow().now.clone();
        let clock = move || now.get();
        let limit = Limit::new(&clock);
        let next: Reader = RefCell::new(Server::new(&other, &limit, 99));
        for label in [op::ATTACH, op::LIST, op::FILE, op::READ, op::CLOSE] {
            assert_eq!(ask(&next, kept, label, [77, 0, 0, 0]), Status::NoGrant, "{label}");
        }
    });
}

/// A program's request is followed by a pause of its own, and by a moment in
/// which no program begins; a shell's by a longer one.
#[test]
fn a_program_that_read_waits_as_long_again_and_nobody_else() {
    serve(two_folders().finish(), |server, drive| {
        let shell = Memory::new();
        assert_eq!(open(server, &shell).0, Status::Ok);
        let badge = grant(server, &shell, &["IN"]).1;
        let other = grant(server, &shell, &["OUT"]).1;
        let (memory, second) = (Memory::new(), Memory::new());
        assert_eq!(attach(server, badge, &memory), Status::Ok);
        assert_eq!(attach(server, other, &second), Status::Ok);
        drive.borrow_mut().read_ns = 5_000_000;
        put(&memory, b"A.TXT");
        // After the shell's turn.
        let now = drive.borrow().now.clone();
        now.set(now.get() + SHELL_TURN_NS);
        assert_eq!(ask(server, badge, op::FILE, [77, 5, 0, 0]), Status::Ok);
        let reads = drive.borrow().asked.len();
        assert_eq!(ask(server, badge, op::READ, [77, 0, 8, 0]), Status::Later);
        assert_eq!(drive.borrow().asked.len(), reads);
        // Nor another's, for a moment; then it is not held up by this one.
        assert_eq!(ask(server, other, op::LIST, [77, 0, 0, 0]), Status::Later);
        now.set(now.get() + PAUSE_NS);
        assert_eq!(ask(server, other, op::LIST, [77, 0, 0, 0]), Status::Ok);
        // The shell's asking does not end a pause, and begins a longer one.
        assert_eq!(named(server, &shell, op::LIST, b""), Status::Ok);
        now.set(now.get() + SHELL_TURN_NS - 1);
        assert_eq!(ask(server, badge, op::READ, [77, 0, 8, 0]), Status::Later);
        now.set(now.get() + 1);
        assert_eq!(ask(server, badge, op::READ, [77, 0, 8, 0]), Status::Ok);
    });
}

/// A program that asks without rest between the shell's requests: they are
/// not each made to wait for one of its.
#[test]
fn a_busy_program_does_not_slow_the_shell() {
    serve(two_folders().finish(), |server, drive| {
        let shell = Memory::new();
        assert_eq!(open(server, &shell).0, Status::Ok);
        let badge = grant(server, &shell, &["IN"]).1;
        let memory = Memory::new();
        assert_eq!(attach(server, badge, &memory), Status::Ok);
        drive.borrow_mut().read_ns = 100_000_000;
        let now = drive.borrow().now.clone();
        let began = now.get();
        let mut programs = 0;
        for _ in 0..20 {
            put(&memory, b"");
            programs += u64::from(ask(server, badge, op::LIST, [77, 0, 0, 0]) == Status::Ok);
            assert_eq!(named(server, &shell, op::LIST, b""), Status::Ok);
        }
        // The shell's twenty, and half as long again at most for the program.
        let shells = now.get() - began;
        assert!(programs <= 11, "{programs}, {shells}");
    });
}

/// Two programs that ask without rest do not get in between the shell's
/// requests, and read when it has none.
#[test]
fn two_programs_do_not_slow_a_series_of_the_shell_s_requests() {
    serve(two_folders().finish(), |server, drive| {
        let shell = Memory::new();
        assert_eq!(open(server, &shell).0, Status::Ok);
        let badges = [grant(server, &shell, &["IN"]).1, grant(server, &shell, &["OUT"]).1];
        let memories = [Memory::new(), Memory::new()];
        for (badge, memory) in badges.iter().zip(&memories) {
            assert_eq!(attach(server, *badge, memory), Status::Ok);
        }
        drive.borrow_mut().read_ns = 100_000_000;
        let now = drive.borrow().now.clone();
        assert_eq!(named(server, &shell, op::LIST, b""), Status::Ok);
        for _ in 0..20 {
            for badge in badges {
                assert_eq!(ask(server, badge, op::LIST, [77, 0, 0, 0]), Status::Later);
            }
            assert_eq!(named(server, &shell, op::LIST, b""), Status::Ok);
        }
        now.set(now.get() + SHELL_TURN_NS);
        for badge in badges {
            assert_eq!(ask(server, badge, op::LIST, [77, 0, 0, 0]), Status::Ok);
            now.set(now.get() + PAUSE_NS);
        }
    });
}

/// The shell names a grant's number, so that it can take back one whose
/// answer it did not get. A number is used once.
#[test]
fn the_shell_names_the_grant() {
    serve(two_folders().finish(), |server, _| {
        let shell = Memory::new();
        assert_eq!(open(server, &shell).0, Status::Ok);
        let bytes = paths(&["IN"]);
        put(&shell, &bytes);
        let with = |number| server.borrow_mut().handle(0, op::GRANT, [77, bytes.len() as u64, 1, number], None);
        assert_eq!(with(0).0, Status::Invalid);
        assert_eq!(with(5000).1[0], 5000);
        assert_eq!(ask(server, 0, op::UNGRANT, [5000, 0, 0, 0]), Status::Ok);
        assert_eq!(with(5000).0, Status::Invalid);
        assert_eq!(with(4999).0, Status::Invalid);
        assert_eq!(with(5001).0, Status::Ok);
    });
}

/// Folders of thousands of sectors: a path through three of them would read
/// more than one request of a program may.
#[test]
fn a_program_s_request_reads_so_much_and_no_more() {
    const LONG: u32 = 3000;
    let mut b = Build::new(Shape { clusters: 10_000, ..SMALL });
    let mut parent = 2;
    let mut next = 3;
    // Each folder: `LONG` clusters of removed entries, and at its end the
    // folder below it.
    for name in [b"A          ", b"B          ", b"C          "] {
        let first = next;
        next += LONG;
        for cluster in first..next {
            b.set_fat(cluster, if cluster + 1 == next { 0x0FFF_FFFF } else { cluster + 1 });
            let at = b.shape.cluster_at(cluster);
            for slot in 0..16 {
                b.v[at + slot * 32] = 0xE5;
            }
        }
        let at = if parent == 2 { b.shape.cluster_at(2) } else { b.shape.cluster_at(parent + LONG - 1) };
        b.v[at..at + 11].copy_from_slice(name);
        b.v[at + 11] = 0x10;
        b.v[at + 26..at + 28].copy_from_slice(&(first as u16).to_le_bytes());
        parent = first;
    }
    serve(b.finish(), |server, drive| {
        let shell = Memory::new();
        assert_eq!(open(server, &shell).0, Status::Ok);
        let (status, badge) = grant(server, &shell, &["A/B"]);
        assert_eq!(status, Status::Ok);
        let memory = Memory::new();
        assert_eq!(attach(server, badge, &memory), Status::Ok);
        let before = drive.borrow().asked.len();
        put(&memory, b"C/NOPE");
        // After the shell's turn.
        let now = drive.borrow().now.clone();
        now.set(now.get() + SHELL_TURN_NS);
        assert_eq!(ask(server, badge, op::FILE, [77, 6, 0, 0]), Status::GaveUp);
        assert!(drive.borrow().asked.len() - before <= PROGRAM_READS as usize);
        // The shell's own is not held to that.
        assert_eq!(named(server, &shell, op::FILE, b"A/B/C/NOPE"), Status::NotFound);
    });
}

/// What a damaged or crafted stick leads to from inside a granted folder.
#[test]
fn a_folder_that_leads_back_up_is_refused_and_one_that_leads_aside_is_followed() {
    let mut b = two_folders();
    let inside = 3;
    let out = 4;
    b.entry(inside, b"TOROOT     ", 0x10, 2, 0);
    b.entry(inside, b"TOSELF     ", 0x10, inside, 0);
    b.entry(inside, b"ASIDE      ", 0x10, out, 0);
    b.entry(inside, b"PAST       ", 0x10, 0x0FFF_FFF0, 0);
    b.entry(inside, b"PAST    BIN", 0x20, 100_000, 10);
    serve(b.finish(), |server, drive| {
        let shell = Memory::new();
        assert_eq!(open(server, &shell).0, Status::Ok);
        let badge = grant(server, &shell, &["IN"]).1;
        let memory = Memory::new();
        assert_eq!(attach(server, badge, &memory), Status::Ok);
        let read = |path: &str| later(server, drive, badge, &memory, 0, path.as_bytes());
        assert_eq!(read("TOROOT/ROOT.TXT"), Err(Status::Damaged));
        assert_eq!(read("TOSELF/A.TXT"), Err(Status::Damaged));
        assert_eq!(read("PAST/X"), Err(Status::Damaged));
        assert_eq!(read("PAST.BIN"), Err(Status::Damaged));
        // The same volume, and FAT cannot tell that it belongs elsewhere.
        assert_eq!(read("ASIDE/SECRET.TXT").unwrap(), b"outside");
    });
}

/// `two_folders`, marked for saves.
fn marked() -> Build {
    let mut b = two_folders();
    b.file(2, b"NACRE   RPT", b"");
    b
}

/// The shell's session on a server that lets it save.
fn to_save<'s, 'a>(server: &'s Reader<'a>) -> Client<Line<'s, 'a>> {
    server.borrow_mut().set_saves(MARKER);
    Client::open(Line { server, memory: Memory::new() }).unwrap()
}

#[test]
fn usbread_makes_way_for_a_save_and_answers_no_more() {
    serve(marked().finish(), |server, _| {
        let mut client = to_save(server);
        assert!(client.marked() && client.clean());
        let facts = client.facts().clone();
        assert!(!server.borrow().leaving());
        assert_eq!(client.save(), Ok(facts));
        assert!(server.borrow().leaving());
        for label in 0..15 {
            assert_eq!(ask(server, 0, label, [77, 0, 0, 0]), Status::Switching, "{label}");
            assert_eq!(ask(server, 5000, label, [77, 0, 0, 0]), Status::NoGrant, "{label}");
        }
        assert_eq!(open(server, &Memory::new()).0, Status::Switching);
    });
}

#[test]
fn a_save_that_is_refused_changes_nothing_for_the_reader() {
    // No program loses its folders to one.
    serve(marked().finish(), |server, drive| {
        let mut client = to_save(server);
        let number = client.number();
        let (shell, program) = (Memory::new(), Memory::new());
        assert_eq!(open(server, &shell).0, Status::Ok);
        let badge = grant(server, &shell, &["IN"]).1;
        assert_eq!(attach(server, badge, &program), Status::Ok);
        assert_eq!(client.save().err(), Some((Error::Status(Status::InUse), 0)));
        assert!(!server.borrow().leaving());
        assert_eq!(later(server, drive, badge, &program, 0, b"A.TXT").unwrap(), b"inside a");
        // A program cannot ask for one, nor another session.
        assert_eq!(ask(server, badge, op::SAVE, [number, 0, 0, 0]), Status::Invalid);
        assert_eq!(ask(server, 0, op::UNGRANT, [badge, 0, 0, 0]), Status::Ok);
        assert_eq!(ask(server, 0, op::SAVE, [number + 1, 0, 0, 0]), Status::NoSession);
        assert!(!server.borrow().leaving());
        assert_eq!(ask(server, 0, op::SAVE, [number, 0, 0, 0]), Status::Ok);
        assert!(server.borrow().leaving());
    });
    // Without the mark, or with a folder of its name.
    let mut folder = two_folders();
    folder.dir(2, b"NACRE   RPT");
    for image in [two_folders().finish(), folder.finish()] {
        serve(image, |server, _| {
            let mut client = to_save(server);
            assert!(!client.marked());
            assert_eq!(client.save().err(), Some((Error::Status(Status::NotMarked), 0)));
            assert!(!server.borrow().leaving());
        });
    }
    let marks = marked();
    let shape = marks.shape;
    let mut dirty = marks.finish();
    for copy in 0..shape.fats {
        dirty[shape.entry_at(copy, 1) + 3] &= !0x08;
    }
    serve(dirty, |server, _| {
        assert_eq!(to_save(server).save().err(), Some((Error::Status(Status::NeedsCheck), 0)));
    });
    serve(gpt_named(&marked().finish(), 1 << 60, "X"), |server, _| {
        assert_eq!(to_save(server).save().err(), Some((Error::Status(Status::WriteProtected), 0)));
    });
}

#[test]
fn a_save_that_comes_too_soon_is_told_when() {
    const MINUTE: u64 = 60_000_000_000;
    serve(marked().finish(), |server, drive| {
        let now = drive.borrow().now.clone();
        server.borrow_mut().no_saves_before(3 * MINUTE);
        let mut client = to_save(server);
        for (at, minutes) in [(0, 3), (1, 3), (MINUTE, 2), (2 * MINUTE + 1, 1), (3 * MINUTE - 1, 1)] {
            now.set(at);
            assert_eq!(client.save().err(), Some((Error::Status(Status::TooOften), minutes)), "{at}");
            assert!(!server.borrow().leaving());
        }
        // The same session, which has gone on; then it is over.
        now.set(3 * MINUTE);
        assert!(client.save().is_ok() && server.borrow().leaving());
        assert_eq!(client.save().err(), Some((Error::Call(Failed::Gone), 0)));
    });
}

#[test]
fn a_kernel_that_does_not_save_knows_nothing_of_it() {
    serve(marked().finish(), |server, _| {
        let client = Client::open(Line { server, memory: Memory::new() }).unwrap();
        assert!(!client.marked());
        for label in [op::SAVE, op::BEGIN, op::PUT, op::COMMIT, op::QUIT] {
            assert_eq!(ask(server, 0, label, [77, 0, 0, 0]), Status::Invalid);
            assert_eq!(server.borrow_mut().takes(0, label), None);
        }
        assert!(!server.borrow().leaving());
        // One that does: what was meant for a `usbput` that has gone.
        server.borrow_mut().set_saves(MARKER);
        for label in [op::BEGIN, op::PUT, op::COMMIT, op::QUIT] {
            assert_eq!(ask(server, 0, label, [77, 0, 0, 0]), Status::NoSession);
        }
    });
}

/// A save of 100 bytes with a `usbput` that answers `answers` after `BEGIN`.
fn saving(answers: Vec<Result<(u32, [u64; 4]), Failed>>) -> Saving<Liar> {
    let answers = std::iter::once(Ok((0, [9, 0, 0, 0]))).chain(answers).collect();
    Saving::begin(Liar { answers, ..Liar::default() }, &[("A.TXT", 100)], &PLAIN, &mut |_| false).ok().unwrap()
}

fn said(status: Status) -> Result<(u32, [u64; 4]), Failed> {
    Ok((status as u32, [0; 4]))
}

#[test]
fn the_shell_waits_for_usbput_as_long_as_it_is_told_to() {
    let begin = |answers: Vec<_>, tries: usize| {
        let calls = Rc::new(Cell::new(0));
        let link = Liar { answers, calls: calls.clone(), ..Liar::default() };
        let mut left = tries;
        let begun = Saving::begin(link, &[("A.TXT", 100)], &PLAIN, &mut |_| {
            left = left.saturating_sub(1);
            left > 0
        });
        (begun.err().map(|(error, _)| error), calls.get())
    };
    let ok = Ok((0, [9, 0, 0, 0]));
    let (switching, gone) = (said(Status::Switching), Err(Failed::Gone));
    assert_eq!(begin(vec![switching, gone, switching, ok], 9), (None, 4));
    assert_eq!(begin(vec![switching; 9], 3), (Some(Error::Status(Status::Switching)), 3));
    assert_eq!(begin(vec![gone; 9], 3), (Some(Error::Call(Failed::Gone)), 3));
    // Said before the root task has heard of the save; and said of one.
    let none = said(Status::NoStick);
    assert_eq!(begin(vec![none, switching, ok], 9), (None, 3));
    assert_eq!(begin(vec![none; 9], 3), (Some(Error::Status(Status::NoStick)), 3));
    for (answer, error) in [
        (said(Status::NoSession), Error::Status(Status::NoSession)),
        (said(Status::Changed), Error::Status(Status::Changed)),
        (Err(Failed::TimedOut), Error::Call(Failed::TimedOut)),
        (Ok((0, [0; 4])), Error::Answer),
        (Ok((99, [9, 0, 0, 0])), Error::Answer),
    ] {
        assert_eq!(begin(vec![answer, ok], 9), (Some(error), 1), "{answer:?}");
    }
    // Not even asked.
    for (name, size, status) in [("a b", 1, Status::BadName), ("A.TXT", MAX_SAVE as u32 + 1, Status::TooLong)] {
        let begun = Saving::begin(Liar::default(), &[("B", 1), (name, size)], &PLAIN, &mut |_| true);
        assert_eq!(begun.err(), Some((Error::Status(status), Some(1))));
    }
    let begun = Saving::begin(Liar::default(), &[("A.B", 1), ("C", 1), ("a.b", 1)], &PLAIN, &mut |_| true);
    assert_eq!(begun.err(), Some((Error::Status(Status::Twice), Some(2))));
    let names: Vec<String> = (0..17).map(|n| format!("F{n}")).collect();
    let files: Vec<(&str, u32)> = names.iter().map(|name| (name.as_str(), 1)).collect();
    for files in [&files[..], &[]] {
        assert_eq!(Saving::begin(Liar::default(), files, &PLAIN, &mut |_| true).err(), Some((Error::Status(Status::Invalid), None)));
    }
    // Which file a refusal is of; one that was not named is none.
    for (which, wanted) in [(0, None), (1, Some(0)), (2, Some(1)), (3, None), (u64::MAX, None)] {
        let link = Liar { answers: vec![Ok((Status::Exists as u32, [which, 0, 0, 0]))], ..Liar::default() };
        let begun = Saving::begin(link, &[("A", 1), ("B", 1)], &PLAIN, &mut |_| true);
        assert_eq!(begun.err(), Some((Error::Status(Status::Exists), wanted)));
    }
}

#[test]
fn saved_is_said_only_for_an_answer_that_says_so() {
    let sent = Ok((0, [100, 0, 0, 0]));
    let mut good = saving(vec![Ok((0, [40, 0, 0, 0])), sent, sent]);
    good.put(&[1; 40]).unwrap();
    good.put(&[1; 60]).unwrap();
    assert_eq!(good.commit(), Ok(()));
    for wrong in [0, 39, 41, 100, u64::MAX] {
        assert_eq!(saving(vec![Ok((0, [wrong, 0, 0, 0]))]).put(&[1; 40]), Err(Error::Answer), "{wrong}");
    }
    let unsure = |error| Err(NotSaved::Unsure(error));
    for (answer, wanted) in [
        (Ok((0, [99, 0, 0, 0])), unsure(Error::Answer)),
        (Ok((0, [0; 4])), unsure(Error::Answer)),
        (Ok((1000, [100, 0, 0, 0])), unsure(Error::Answer)),
        (Err(Failed::Gone), unsure(Error::Call(Failed::Gone))),
        (Err(Failed::TimedOut), unsure(Error::Call(Failed::TimedOut))),
        (said(Status::Broken), unsure(Error::Status(Status::Broken))),
        (said(Status::Mismatch), unsure(Error::Status(Status::Mismatch))),
        (said(Status::Full), Err(NotSaved::No(Error::Status(Status::Full)))),
        (said(Status::NoStick), Err(NotSaved::No(Error::Status(Status::NoStick)))),
    ] {
        let mut save = saving(vec![sent, answer]);
        save.put(&[1; 100]).unwrap();
        assert_eq!(save.commit(), wanted, "{answer:?}");
        // The one file is through, or the save is over.
        assert_eq!(save.put(&[1]), Err(Error::Status(Status::Invalid)));
        assert!(matches!(save.commit(), Err(NotSaved::No(_))));
    }
}

#[test]
fn a_list_of_files_is_read_as_it_was_written() {
    use nacre_stick::{decode_files, encode_files, FILES_MAX, MAX_SAVES};
    let files: Vec<(String, u32)> = (0..MAX_SAVES as u32).map(|n| (format!("ABCDEF{n:02}.TXT"), n * 0x0101_0101)).collect();
    for count in 1..=MAX_SAVES {
        let bytes = encode_files(&files[..count]).unwrap();
        assert!(bytes.len() <= FILES_MAX);
        let read = decode_files(&bytes, count as u64).unwrap();
        assert!(read.iter().zip(&files).all(|(read, file)| *read == (file.0.as_bytes(), file.1)));
        // Neither more nor fewer, and nothing left out or added.
        for other in [0, count as u64 - 1, count as u64 + 1, u64::MAX] {
            assert!(decode_files(&bytes, other).is_none());
        }
        for end in 0..bytes.len() {
            assert!(decode_files(&bytes[..end], count as u64).is_none());
        }
        assert!(decode_files(&[&bytes[..], &[0]].concat(), count as u64).is_none());
    }
    assert!(encode_files(&[]).is_none() && encode_files(&[("ABCDEFGH.TXTX".into(), 1)]).is_none());
    assert!(decode_files(&[1, 0, 0, 0, 13, 65, 65, 65, 65, 65, 65, 65, 65, 65, 65, 65, 65, 65], 1).is_none());
}
