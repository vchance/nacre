//! A file saved from the shell: `usbput`'s side with the shell's client on it,
//! on volumes built in memory (`docs/design-stick-write.md`).

#[path = "../../fat/tests/common/mod.rs"]
mod common;
mod disk;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use common::{check, gpt_named, pattern, sound, strict, Build, Random, Shape, SMALL};
use disk::{disk, part, Stick};
use nacre_fat::Volume;
use nacre_report::put::Put;
use nacre_stick::client::{Error, Failed, Link};
use nacre_stick::save::{NotSaved, Saving};
use nacre_stick::server::{facts, Buffer};
use nacre_stick::{answer_wait_ns, op, save_name, Facts, Status, ANSWER_WAIT_NS, BUFFER, MARKER, MAX_SAVE, SAVE_IDLE_NS, SAVE_LAST_NS, SAVE_SILENT_NS, SAVE_TOTAL_NS, VERSION};

/// The shell's memory, as both sides see it; taken back when the flag is set.
#[derive(Clone)]
struct Memory(Rc<RefCell<Vec<u8>>>, Rc<Cell<bool>>);

impl Memory {
    fn new() -> Memory {
        Memory(Rc::new(RefCell::new(vec![0; BUFFER])), Rc::default())
    }

    /// Puts the list of `files`, whatever their names, and `facts` in it:
    /// `BEGIN`'s words.
    fn names(&self, files: &[(&[u8], u32)], facts: &[u8]) -> [u64; 4] {
        let mut list = Vec::new();
        for (name, size) in files {
            list.extend(size.to_le_bytes());
            list.push(name.len() as u8);
            list.extend(*name);
        }
        let words = [VERSION, files.len() as u64, list.len() as u64, facts.len() as u64];
        list.extend(facts);
        self.0.borrow_mut()[..list.len()].copy_from_slice(&list);
        words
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
    fn copy_out(&mut self, _: &[u8]) -> Result<(), ()> {
        panic!("usbput wrote to the shell's memory");
    }
}

/// The shell's link to a `usbput` that has a stick.
struct Line<'s, 'm> {
    put: &'s RefCell<Put<'m, Memory>>,
    stick: &'s RefCell<Stick>,
    memory: Memory,
}

impl Link for Line<'_, '_> {
    fn call(&mut self, label: u32, words: [u64; 4], give: bool) -> Result<(u32, [u64; 4]), Failed> {
        let takes = self.put.borrow().takes(0, label);
        assert_eq!(takes, give && !self.put.borrow().over(1));
        let brought = takes.then(|| self.memory.clone());
        let (status, words) = self.put.borrow_mut().handle(&mut *self.stick.borrow_mut(), 0, label, words, brought, || 1);
        Ok((status as u32, words))
    }
    fn put(&mut self, from: &[u8]) {
        self.memory.0.borrow_mut()[..from.len()].copy_from_slice(from);
    }
    fn take(&mut self, _: &mut [u8]) {}
}

fn no(status: Status) -> NotSaved {
    NotSaved::No(Error::Status(status))
}

/// What `usbread` says of the one volume of `image`.
fn told(image: &[u8]) -> Facts {
    let mut stick = Stick::new(image.to_vec());
    let volume = Volume::open(&mut stick);
    volume.and_then(|mut volume| facts(&mut volume)).unwrap_or(Facts { sector: 512, ..Facts::default() })
}

/// One save from end to end, `harm` done to the stick once the file is sent.
fn save_with(stick: Stick, told: &Facts, name: &str, data: &[u8], harm: impl FnOnce(&mut Stick)) -> (Result<(), NotSaved>, Stick) {
    let mut held = vec![0; data.len().max(1)];
    let put = RefCell::new(Put::new(&mut held, 1));
    let stick = RefCell::new(stick);
    let line = Line { put: &put, stick: &stick, memory: Memory::new() };
    let done = Saving::begin(line, &[(name, data.len() as u32)], told, &mut |_| false).map_err(|(error, _)| NotSaved::No(error)).and_then(|mut saving| {
        saving.put(data).map_err(NotSaved::No)?;
        assert_eq!(stick.borrow().writes(), 0, "written before `COMMIT`");
        harm(&mut stick.borrow_mut());
        saving.commit()
    });
    // One `usbput`, one save, whatever came of it.
    assert!(put.borrow().over(1) || matches!(done, Err(NotSaved::No(Error::Status(Status::BadName | Status::TooLong)))));
    drop(put);
    let stick = stick.into_inner();
    assert!(stick.wide);
    (done, stick)
}

fn save(image: &[u8], name: &str, data: &[u8]) -> (Result<(), NotSaved>, Stick) {
    save_with(Stick::new(image.to_vec()), &told(image), name, data, |_| {})
}

fn volume(marked: bool) -> Vec<u8> {
    let mut b = Build::new(SMALL);
    b.file(2, b"OTHER   TXT", b"somebody's");
    if marked {
        b.file(2, b"NACRE   RPT", b"");
    }
    b.finish()
}

/// Refused for `status`, with nothing written.
fn refused(image: &[u8], name: &str, data: &[u8], status: Status) {
    let (done, stick) = save(image, name, data);
    assert_eq!(done, Err(no(status)), "{name}");
    assert_eq!(stick.writes(), 0);
    assert!(stick.mem.bytes == image);
}

#[test]
fn a_saved_file_is_new_and_nothing_else_changes() {
    let shape = Shape { clusters: 1000, ..SMALL };
    let mut b = Build::new(shape);
    b.file(2, b"OTHER   TXT", b"somebody's");
    b.file(2, b"NACRE   RPT", b"");
    let before = b.finish();
    for size in [0, 1, 511, 512, 513, BUFFER - 1, BUFFER, BUFFER + 1, 200_000] {
        // Any bytes, not text alone.
        let data = pattern(size as u8, size);
        let (done, stick) = save(&before, "build.Log", &data);
        assert_eq!(done, Ok(()), "{size}");
        let after = sound(&stick.mem.bytes);
        assert!(after.clean);
        assert_eq!(after.files["/BUILD   LOG"], data);
        let mut expected = check(&before).unwrap().files;
        expected.insert("/BUILD   LOG".into(), data);
        assert_eq!(after.files, expected);
        strict(&before, &stick.mem.bytes, &["BUILD.LOG"], "a save");
        assert_eq!(stick.narrowed, [(0, before.len() as u64 / 512)]);
    }
}

#[test]
fn the_largest_file_and_one_byte_more() {
    let shape = Shape { per_cluster: 8, clusters: 1100, ..SMALL };
    let mut b = Build::new(shape);
    b.file(2, b"NACRE   RPT", b"");
    let before = b.finish();
    let data = pattern(3, MAX_SAVE);
    let (done, stick) = save(&before, "BIG.BIN", &data);
    assert_eq!(done, Ok(()));
    assert!(sound(&stick.mem.bytes).files["/BIG     BIN"] == data);
    refused(&before, "BIG.BIN", &pattern(3, MAX_SAVE + 1), Status::TooLong);
    // And by `usbput`, should the shell not have looked; also over the room
    // it was given.
    for (room, size) in [(MAX_SAVE + 4096, MAX_SAVE as u32 + 1), (100, 101), (100, u32::MAX)] {
        let mut held = vec![0; room];
        let mut put = Put::new(&mut held, 1);
        let memory = Memory::new();
        let words = memory.names(&[(b"A", size)], &[]);
        let answer = put.handle(&mut Stick::new(before.clone()), 0, op::BEGIN, words, Some(memory), || 1);
        assert_eq!(answer, (Status::TooLong, [1, 0, 0, 0]));
    }
}

#[test]
fn what_is_not_marked_or_not_to_be_written() {
    refused(&volume(false), "A.TXT", b"x", Status::NotMarked);
    refused(&disk(&[(0x0C, volume(false))]), "A.TXT", b"x", Status::NotMarked);
    // A folder of the mark's name is none.
    let mut b = Build::new(SMALL);
    b.dir(2, b"NACRE   RPT");
    refused(&b.finish(), "A.TXT", b"x", Status::NotMarked);
    refused(&disk(&[(0xEF, volume(true))]), "A.TXT", b"x", Status::BootStick);
    refused(&disk(&[(0x0C, volume(true)), (0x0C, volume(true))]), "A.TXT", b"x", Status::Several);
    let mut dirty = volume(true);
    for copy in 0..SMALL.fats {
        dirty[SMALL.entry_at(copy, 1) + 3] &= !0x08;
    }
    refused(&dirty, "A.TXT", b"x", Status::NeedsCheck);
    let mut b = Build::new(SMALL);
    b.file(2, b"NACRE   RPT", b"");
    b.file(2, b"FILLER  BIN", &pattern(1, 190 * 512));
    refused(&b.finish(), "A.TXT", &pattern(2, 20_000), Status::Full);
    // The table says to write nothing.
    refused(&gpt_named(&volume(true), 1 << 60, "X"), "A.TXT", b"x", Status::WriteProtected);
    let image = volume(true);
    let changes: [(fn(&mut Stick), Status); 3] = [
        (|stick| stick.switched_off = true, Status::WriteProtected),
        (|stick| stick.no_flush = true, Status::NoFlush),
        (|stick| stick.flush_fails = true, Status::Failed),
    ];
    for (change, status) in changes {
        // Seen at `BEGIN`, and also if it is so only at `COMMIT`.
        let mut stick = Stick::new(image.clone());
        change(&mut stick);
        let ways: [(Stick, fn(&mut Stick)); 2] = [(stick, |_| {}), (Stick::new(image.clone()), change)];
        for (stick, harm) in ways {
            let (done, stick) = save_with(stick, &told(&image), "A.TXT", b"x", harm);
            assert_eq!(done, Err(no(status)));
            assert!(stick.writes() == 0 && stick.mem.bytes == image);
        }
    }
}

#[test]
fn no_name_that_is_taken_and_none_but_8_3() {
    let mut b = Build::new(SMALL);
    b.file(2, b"NACRE   RPT", b"");
    b.file(2, b"NOTE    TXT", b"old");
    b.dir(2, b"DIR        ");
    b.named(2, "Long.txt", b"LONG~1  TXT");
    b.file(2, b"LONG~1  TXT", b"long");
    let image = b.finish();
    for name in ["NOTE.TXT", "note.txt", "NACRE.RPT", "DIR", "LONG.TXT", "long.txt"] {
        refused(&image, name, b"new", Status::Exists);
    }
    for name in ["", ".", "A.", ".TXT", "A/B.TXT", "/A.TXT", "..", "ABCDEFGHI.TXT", "A.TEXT", "A B.TXT", "my-notes.t", "A~1.TXT", "NUL.TXT", "COM1", "\u{e9}.TXT"] {
        refused(&image, name, b"new", Status::BadName);
        assert_eq!(save_name(name), None);
    }
    assert_eq!(save_name("kernel7.img").as_deref(), Some("KERNEL7.IMG"));
    // As the shell might say them without having looked.
    for name in [&b"A/B.TXT"[..], b"EFI/BOOT/X", b"\xff\xfe", b"A\0.TXT", b""] {
        let memory = Memory::new();
        let facts = told(&image).encode().unwrap();
        let words = memory.names(&[(name, 8)], &facts);
        let mut held = [0; 8];
        let mut put = Put::new(&mut held, 1);
        let mut stick = Stick::new(image.clone());
        assert_eq!(put.handle(&mut stick, 0, op::BEGIN, words, Some(memory), || 1), (Status::BadName, [1, 0, 0, 0]));
    }
}

#[test]
fn another_volume_than_the_one_named_is_not_written() {
    let image = gpt_named(&volume(true), 0, "MINE");
    let right = told(&image);
    assert_eq!(save_with(Stick::new(image.clone()), &right, "A.TXT", b"x", |_| {}).0, Ok(()));
    for wrong in [
        Facts { serial: right.serial ^ 1, ..right.clone() },
        Facts { sectors: right.sectors + 1, ..right.clone() },
        Facts { guid: None, ..right.clone() },
        Facts { label: b"OTHER".to_vec(), ..right.clone() },
        Facts { partition: "YOURS".into(), ..right.clone() },
    ] {
        let (done, stick) = save_with(Stick::new(image.clone()), &wrong, "A.TXT", b"x", |_| {});
        assert_eq!(done, Err(no(Status::Changed)), "{wrong:?}");
        assert!(stick.mem.bytes == image);
    }
    // Marked too, and there only once the file has been sent.
    let other = gpt_named(&volume(true), 0, "YOURS");
    let (done, stick) = save_with(Stick::new(image), &right, "A.TXT", b"x", |stick| stick.mem.bytes.clone_from(&other));
    assert_eq!(done, Err(no(Status::Changed)));
    assert!(stick.writes() == 0 && stick.mem.bytes == other);
}

#[test]
fn only_the_marked_volume_of_several_is_written() {
    let before = disk(&[(0xEF, volume(true)), (0x0C, volume(false)), (0x0C, volume(true))]);
    let facts = told(&volume(true));
    let (done, stick) = save_with(Stick::new(before.clone()), &facts, "A.TXT", b"x", |_| {});
    assert_eq!(done, Ok(()));
    let after = &stick.mem.bytes;
    assert!(part(after, 0) == part(&before, 0) && part(after, 1) == part(&before, 1));
    assert_eq!(sound(&part(after, 2)).files["/A       TXT"], b"x");
}

#[test]
fn a_stick_that_dies_at_every_operation() {
    let before = volume(true);
    let data = pattern(9, 3000);
    let mut seen = [false; 3];
    for n in 0.. {
        let (done, stick) = save_with(Stick::new(before.clone()), &told(&before), "NEW.BIN", &data, |stick| stick.mem.fail_after = Some(n));
        let after = check(&stick.mem.bytes).unwrap();
        for (path, held) in check(&before).unwrap().files {
            assert_eq!(after.files[&path], held, "{n}");
        }
        match done {
            Ok(()) => {
                assert_eq!(sound(&stick.mem.bytes).files["/NEW     BIN"], data);
                seen[0] = true;
                break;
            }
            // "Not saved" is said only of a stick that is as it was.
            Err(NotSaved::No(_)) => {
                assert!(stick.mem.bytes == before, "{n}");
                seen[1] = true;
            }
            Err(NotSaved::Unsure(error)) => {
                assert_eq!(error, Error::Status(Status::Broken), "{n}");
                seen[2] = true;
            }
        }
    }
    assert_eq!(seen, [true; 3]);
}

#[test]
fn a_stick_that_fails_a_read_at_every_place_or_lies() {
    let before = volume(true);
    let facts = told(&before);
    let mut data = b"figures".to_vec();
    data.extend(pattern(1, 2000));
    let mut unsure = 0;
    for n in 0.. {
        let mut stick = Stick::new(before.clone());
        stick.fail_read = Some(n);
        let (done, stick) = save_with(stick, &facts, "NEW.BIN", &data, |_| {});
        match done {
            Ok(()) => {
                assert!(stick.reads <= n);
                break;
            }
            Err(NotSaved::No(_)) => assert!(stick.mem.bytes == before, "{n}"),
            Err(NotSaved::Unsure(error)) => {
                assert_eq!(error, Error::Status(Status::Broken), "{n}");
                unsure += 1;
            }
        }
    }
    assert!(unsure > 3);
    let mismatch = Err(NotSaved::Unsure(Error::Status(Status::Mismatch)));
    assert_eq!(save_with(Stick::new(before.clone()), &facts, "NEW.BIN", &data, |stick| stick.lies = true).0, mismatch);
    // The narrowing's answer is lost: nothing was written, and the session is
    // wide again.
    let (done, stick) = save_with(Stick::new(before.clone()), &facts, "NEW.BIN", &data, |stick| stick.lose_narrow = true);
    assert_eq!(done, Err(no(Status::Failed)));
    assert!(stick.mem.bytes == before);
}

/// A `usbput` whose save of `size` bytes has begun.
fn begun<'m>(held: &'m mut [u8], stick: &mut Stick, memory: &Memory, size: u64) -> (Put<'m, Memory>, u64) {
    let facts = told(&stick.mem.bytes).encode().unwrap();
    let words = memory.names(&[(b"N.TXT", size as u32)], &facts);
    let mut put = Put::new(held, 7);
    let (status, words) = put.handle(stick, 0, op::BEGIN, words, Some(memory.clone()), || 7);
    assert_eq!(status, Status::Ok);
    (put, words[0])
}

#[test]
fn requests_that_do_not_fit() {
    let image = volume(true);
    for (label, words, status) in [
        (op::PUT, [8, 0, 10, 0], Status::NoSession),
        (op::PUT, [7, 1, 10, 0], Status::Invalid),
        (op::PUT, [7, 0, 0, 0], Status::Invalid),
        (op::PUT, [7, 0, 101, 0], Status::Invalid),
        (op::PUT, [7, 0, BUFFER as u64 + 1, 0], Status::Invalid),
        (op::PUT, [7, u64::MAX, u64::MAX, 0], Status::Invalid),
        // Of a file whose turn it is not.
        (op::PUT, [7, 0, 10, 1], Status::Invalid),
        (op::COMMIT, [7, 100, 1, 0], Status::Invalid),
        // Before all of it has come.
        (op::COMMIT, [7, 100, 0, 0], Status::Invalid),
        (op::COMMIT, [7, 0, 0, 0], Status::Invalid),
        (op::COMMIT, [8, 100, 0, 0], Status::NoSession),
        // Another file, while one is on its way.
        (op::BEGIN, [VERSION, 1, 10, 0], Status::Invalid),
    ] {
        let mut stick = Stick::new(image.clone());
        let mut held = [0; 100];
        let memory = Memory::new();
        let (mut put, number) = begun(&mut held, &mut stick, &memory, 100);
        assert_eq!(number, 7);
        // Not even the buffer of a second `BEGIN`: the first one's is mapped.
        assert!(!put.takes(0, label));
        assert_eq!(put.handle(&mut stick, 0, label, words, None, || 7), (status, [0; 4]), "{label} {words:?}");
        // It is over: whatever comes now is not taken.
        assert!(put.over(7) && !put.takes(0, op::BEGIN));
        for label in 0..15 {
            assert_eq!(put.handle(&mut stick, 0, label, [7, 100, 0, 0], None, || 7), (Status::Switching, [0; 4]));
        }
        assert_eq!(stick.writes(), 0);
    }
    for (words, brought, status) in [
        ([VERSION + 1, 1, 10, 0], true, Status::Invalid),
        // Not the length of the list, nor how many are in it.
        ([VERSION, 1, 9, 0], true, Status::Invalid),
        ([VERSION, 1, 11, 0], true, Status::Invalid),
        ([VERSION, 0, 0, 0], true, Status::Invalid),
        ([VERSION, 2, 10, 0], true, Status::Invalid),
        ([VERSION, 17, 10, 0], true, Status::Invalid),
        ([VERSION, u64::MAX, u64::MAX, 0], true, Status::Invalid),
        ([VERSION, 1, 10, u64::MAX], true, Status::Invalid),
        ([VERSION, 1, 10, 0], false, Status::BadBuffer),
        // Facts that are none.
        ([VERSION, 1, 10, 3], true, Status::Invalid),
    ] {
        let mut held = [0; 1];
        let memory = Memory::new();
        memory.names(&[(b"N.TXT", 1)], &[]);
        let mut put = Put::new(&mut held, 7);
        let answer = put.handle(&mut Stick::new(image.clone()), 0, op::BEGIN, words, brought.then_some(memory), || 7);
        assert_eq!(answer, (status, [0; 4]), "{words:?}");
    }
}

#[test]
fn a_buffer_taken_back_ends_the_save() {
    let mut stick = Stick::new(volume(true));
    let mut held = [0; 100];
    let memory = Memory::new();
    let (mut put, number) = begun(&mut held, &mut stick, &memory, 100);
    memory.1.set(true);
    assert_eq!(put.handle(&mut stick, 0, op::PUT, [number, 0, 100, 0], None, || 7).0, Status::BadBuffer);
    assert!(put.over(7));
    assert_eq!(put.handle(&mut stick, 0, op::COMMIT, [number, 100, 0, 0], None, || 7).0, Status::Switching);
    assert_eq!(stick.writes(), 0);
}

#[test]
fn a_program_gets_nothing_and_keeps_nothing_going() {
    let mut stick = Stick::new(volume(true));
    let mut held = [0; 1];
    let memory = Memory::new();
    let (mut put, number) = begun(&mut held, &mut stick, &memory, 1);
    for label in 0..15 {
        assert!(!put.takes(5000, label));
        assert_eq!(put.handle(&mut stick, 5000, label, [number, 0, 1, 0], None, || SAVE_IDLE_NS), (Status::NoGrant, [0; 4]));
    }
    // Nor do the shell's calls to a reader.
    for label in [op::OPEN, op::LIST, op::FILE, op::READ, op::CLOSE, op::GRANT, op::UNGRANT, op::ATTACH, op::SAVE] {
        assert!(!put.takes(0, label));
        assert_eq!(put.handle(&mut stick, 0, label, [number, 0, 1, 0], None, || SAVE_IDLE_NS), (Status::Switching, [0; 4]));
    }
    assert!(!put.over(7 + SAVE_IDLE_NS));
    assert!(put.over(8 + SAVE_IDLE_NS));
    // One that nobody ever calls ends too.
    let mut held = [0; 1];
    let put: Put<Memory> = Put::new(&mut held, 7);
    assert!(!put.over(7) && put.over(8 + SAVE_IDLE_NS));
}

/// The shell's memory, on a machine where to answer takes 40 s.
struct Slow(Memory, Rc<Cell<u64>>);

impl Buffer for Slow {
    fn copy_in(&mut self, into: &mut [u8]) -> Result<(), ()> {
        self.1.set(self.1.get() + SAVE_IDLE_NS + 10_000_000_000);
        self.0.copy_in(into)
    }
    fn copy_out(&mut self, _: &[u8]) -> Result<(), ()> {
        panic!("usbput wrote to the shell's memory");
    }
}

#[test]
fn slow_work_is_not_the_shells_silence() {
    let mut stick = Stick::new(volume(true));
    let facts = told(&stick.mem.bytes).encode().unwrap();
    let (memory, time) = (Memory::new(), Rc::new(Cell::new(7)));
    let begin = memory.names(&[(b"N.TXT", 1)], &facts);
    let mut held = [0; 1];
    let mut put = Put::new(&mut held, 7);
    for (label, words) in [(op::BEGIN, begin), (op::PUT, [7, 0, 1, 0])] {
        let brought = put.takes(0, label).then(|| Slow(memory.clone(), time.clone()));
        let began = time.get();
        assert_eq!(put.handle(&mut stick, 0, label, words, brought, || time.get()).0, Status::Ok);
        assert!(time.get() > began + SAVE_IDLE_NS);
        // The shell has its whole time from the answer on, and no more.
        assert!(!put.over(time.get() + SAVE_IDLE_NS) && put.over(time.get() + SAVE_IDLE_NS + 1));
    }
}

#[test]
fn a_save_given_up_leaves_the_stick() {
    let image = volume(true);
    let mut held = [0; 100];
    let put = RefCell::new(Put::new(&mut held, 1));
    let stick = RefCell::new(Stick::new(image.clone()));
    let line = || Line { put: &put, stick: &stick, memory: Memory::new() };
    let mut saving = Saving::begin(line(), &[("A.TXT", 100)], &told(&image), &mut |_| false).unwrap();
    saving.put(&[1; 50]).unwrap();
    // More than was said is not even sent.
    assert_eq!(saving.put(&[1; 51]), Err(Error::Status(Status::Invalid)));
    saving.quit();
    assert!(put.borrow().over(1));
    assert!(stick.borrow().writes() == 0 && stick.borrow().mem.bytes == image);
    // Too little sent is no file either.
    let mut held = [0; 100];
    let put = RefCell::new(Put::new(&mut held, 1));
    let line = Line { put: &put, stick: &stick, memory: Memory::new() };
    let mut saving = Saving::begin(line, &[("A.TXT", 100)], &told(&image), &mut |_| false).unwrap();
    saving.put(&[1; 99]).unwrap();
    assert_eq!(saving.commit(), Err(no(Status::Invalid)));
    assert!(put.borrow().over(1));
    assert_eq!(stick.borrow().writes(), 0);
}

/// What came of each of `files`, up to the first that failed, and the stick.
/// `harm` is done before the file of its number is committed.
fn save_all(stick: Stick, files: &[(&str, Vec<u8>)], harm: impl Fn(usize, &mut Stick)) -> (Vec<Result<(), NotSaved>>, Stick) {
    let facts = told(&stick.mem.bytes);
    let mut held = vec![0; files.iter().map(|(_, data)| data.len()).max().unwrap().max(1)];
    let put = RefCell::new(Put::new(&mut held, 1));
    let stick = RefCell::new(stick);
    let line = Line { put: &put, stick: &stick, memory: Memory::new() };
    let list: Vec<(&str, u32)> = files.iter().map(|(name, data)| (*name, data.len() as u32)).collect();
    let mut saving = Saving::begin(line, &list, &facts, &mut |_| false).ok().unwrap();
    let mut done = vec![];
    for (at, (_, data)) in files.iter().enumerate() {
        assert!(!put.borrow().over(1));
        let writes = stick.borrow().writes();
        saving.put(data).unwrap();
        assert_eq!(stick.borrow().writes(), writes, "written before `COMMIT`");
        harm(at, &mut stick.borrow_mut());
        done.push(saving.commit());
        if done[at].is_err() {
            break;
        }
    }
    assert!(put.borrow().over(1));
    drop(saving);
    drop(put);
    (done, stick.into_inner())
}

fn three() -> Vec<(&'static str, Vec<u8>)> {
    vec![("one.bin", pattern(1, 3000)), ("NONE", vec![]), ("three.x", pattern(3, 700))]
}

#[test]
fn several_files_come_one_after_another() {
    let before = volume(true);
    let files = three();
    let seen = RefCell::new(vec![]);
    let (done, stick) = save_all(Stick::new(before.clone()), &files, |_, stick| seen.borrow_mut().push(stick.mem.bytes.clone()));
    assert_eq!(done, [Ok(()); 3]);
    let mut states = seen.into_inner();
    states.push(stick.mem.bytes);
    assert!(states[0] == before);
    let mut expected = check(&before).unwrap().files;
    for (n, (path, name)) in [("/ONE     BIN", "ONE.BIN"), ("/NONE       ", "NONE"), ("/THREE   X  ", "THREE.X")].into_iter().enumerate() {
        // Each is whole, and the volume put away, before the next is begun.
        let after = sound(&states[n + 1]);
        expected.insert(path.into(), files[n].1.clone());
        assert!(after.clean && after.files == expected, "{:?}", after.files.keys());
        strict(&states[n], &states[n + 1], &[name], "one of several");
    }
}

#[test]
fn the_first_failure_ends_a_save_of_several_and_keeps_those_before() {
    let before = volume(true);
    let mut seen = [false; 3];
    for n in 0.. {
        let first = RefCell::new(vec![]);
        let (done, stick) = save_all(Stick::new(before.clone()), &three()[..], |at, stick| {
            if at == 1 {
                first.borrow_mut().clone_from(&stick.mem.bytes);
                stick.mem.fail_after = Some(n);
            }
        });
        assert_eq!(done[0], Ok(()));
        let after = check(&stick.mem.bytes).unwrap();
        assert_eq!(after.files["/ONE     BIN"], three()[0].1, "{n}");
        assert_eq!(after.files["/OTHER   TXT"], b"somebody's");
        match done[1] {
            Ok(()) => {
                seen[0] = true;
                break;
            }
            Err(NotSaved::No(_)) => {
                assert!(stick.mem.bytes == *first.borrow(), "{n}");
                seen[1] = true;
            }
            Err(NotSaved::Unsure(_)) => seen[2] = true,
        }
        assert_eq!(done.len(), 2);
        assert!(!after.files.contains_key("/THREE   X  "));
    }
    assert_eq!(seen, [true; 3]);
}

#[test]
fn what_is_wrong_with_any_of_several_is_said_before_the_first() {
    let mut b = Build::new(SMALL);
    b.file(2, b"NACRE   RPT", b"");
    b.dir(2, b"DIR        ");
    b.named(2, "Long.txt", b"LONG~1  TXT");
    b.file(2, b"LONG~1  TXT", b"long");
    let image = b.finish();
    let facts = told(&image);
    let begin = |files: &[(&str, u32)]| {
        let mut held = vec![0; 120 * 512];
        let put = RefCell::new(Put::new(&mut held, 1));
        let stick = RefCell::new(Stick::new(image.clone()));
        let line = Line { put: &put, stick: &stick, memory: Memory::new() };
        let begun = Saving::begin(line, files, &facts, &mut |_| false).err();
        assert_eq!(stick.borrow().writes(), 0);
        begun
    };
    for name in ["dir", "NACRE.RPT", "LONG.TXT"] {
        assert_eq!(begin(&[("A", 1), ("B", 1), (name, 1)]), Some((Error::Status(Status::Exists), Some(2))), "{name}");
    }
    // Each has room, and not both: 200 clusters of 512 bytes.
    let large = 120 * 512;
    assert_eq!(begin(&[("A", large)]), None);
    assert_eq!(begin(&[("A", large), ("B", large)]), Some((Error::Status(Status::Full), None)));
    assert_eq!(begin(&[("A", large), ("B", 50 * 512)]), None);
    // `usbput` does not rely on the shell for the names.
    for (files, status, which) in [
        (&[(&b"A.TXT"[..], 1), (b"a.txt", 1)][..], Status::Twice, 2),
        (&[(b"A", 1), (b"B/C", 1), (b"A", 1)], Status::BadName, 2),
        (&[(b"A", 1), (b"B", large + 1)], Status::TooLong, 2),
    ] {
        let mut held = vec![0; large as usize];
        let memory = Memory::new();
        let words = memory.names(files, &facts.encode().unwrap());
        let mut stick = Stick::new(image.clone());
        let mut put = Put::new(&mut held, 1);
        assert_eq!(put.handle(&mut stick, 0, op::BEGIN, words, Some(memory), || 1), (status, [which, 0, 0, 0]));
        assert!(put.over(1) && stick.writes() == 0);
    }
}

#[test]
fn a_file_that_is_too_late_is_not_begun() {
    // What is begun in time has all of a silent driver's before the end.
    assert!(SAVE_LAST_NS + SAVE_SILENT_NS < SAVE_TOTAL_NS);
    let image = volume(true);
    let start = 7;
    for late in [op::PUT, op::COMMIT] {
        let mut stick = Stick::new(image.clone());
        let mut held = [0; 10];
        let memory = Memory::new();
        let facts = told(&image).encode().unwrap();
        let begin = memory.names(&[(b"A", 10), (b"B", 10)], &facts);
        // Ready only later: the time runs from the start all the same.
        let mut put = Put::new(&mut held, start + 5).started(start);
        let start = start + 5;
        // The shell is never silent; each answer comes in time but the last.
        let last = start - 5 + SAVE_LAST_NS;
        let mut calls = vec![(op::BEGIN, begin), (op::PUT, [start, 0, 10, 0]), (op::COMMIT, [start, 10, 0, 0])];
        if late == op::COMMIT {
            calls.push((op::PUT, [start, 0, 10, 1]));
        }
        for (label, words) in calls {
            let brought = put.takes(0, label).then(|| memory.clone());
            assert_eq!(put.handle(&mut stick, 0, label, words, brought, || last).0, Status::Ok);
        }
        let kept = stick.mem.bytes.clone();
        assert_eq!(sound(&kept).files["/A          "].len(), 10);
        let words = if late == op::PUT { [start, 0, 10, 1] } else { [start, 10, 1, 0] };
        assert_eq!(put.handle(&mut stick, 0, late, words, None, || last + 1), (Status::OutOfTime, [0; 4]));
        assert!(put.over(last + 1) && stick.mem.bytes == kept);
    }
}

#[test]
fn a_save_of_several_given_up_keeps_what_was_committed() {
    let image = volume(true);
    let mut held = [0; 100];
    let put = RefCell::new(Put::new(&mut held, 1));
    let stick = RefCell::new(Stick::new(image.clone()));
    let line = Line { put: &put, stick: &stick, memory: Memory::new() };
    let mut saving = Saving::begin(line, &[("A", 100), ("B", 100)], &told(&image), &mut |_| false).ok().unwrap();
    saving.put(&[1; 100]).unwrap();
    assert_eq!(saving.commit(), Ok(()));
    saving.put(&[2; 50]).unwrap();
    let kept = stick.borrow().mem.bytes.clone();
    saving.quit();
    assert!(put.borrow().over(1) && stick.borrow().mem.bytes == kept);
    let files = sound(&kept).files;
    assert!(files["/A          "] == [1; 100] && !files.contains_key("/B          "));
}

#[test]
fn any_requests_change_nothing_but_by_a_whole_commit() {
    let image = volume(true);
    let mut random = Random(0x5EED_CAFE);
    let mut saved = 0;
    for _ in 0..3000 {
        let mut stick = Stick::new(image.clone());
        let mut held = [0; 700];
        let memory = Memory::new();
        let size = random.below(700) as u64;
        let (mut put, number) = begun(&mut held, &mut stick, &memory, size);
        let mut sent: Vec<u8> = Vec::new();
        for _ in 0..12 {
            memory.0.borrow_mut()[..700].fill_with(|| random.next() as u8);
            let badge = u64::from(random.below(20) == 0);
            let label = if random.below(10) == 0 { random.below(16) as u32 } else { op::PUT };
            let left = size - sent.len() as u64;
            let label = if left == 0 && random.below(2) == 0 { op::COMMIT } else { label };
            let odd = random.below(16) == 0;
            let words = match label {
                op::COMMIT => [number, if odd { random.next() } else { size }, 0, 0],
                _ if odd => [random.next(), random.next() % 800, random.next() % 800, random.next()],
                _ => [number, sent.len() as u64, 1 + random.next() % left.max(1), 0],
            };
            let (status, answer) = put.handle(&mut stick, badge, label, words, None, || 7);
            match (status, label) {
                (Status::Ok, op::PUT) => {
                    sent.extend_from_slice(&memory.0.borrow()[..words[2] as usize]);
                    assert_eq!(answer[0], sent.len() as u64);
                }
                (Status::Ok, op::COMMIT) => {
                    saved += 1;
                    assert_eq!(sent.len() as u64, size);
                    assert_eq!(sound(&stick.mem.bytes).files["/N       TXT"], sent);
                    strict(&image, &stick.mem.bytes, &["N.TXT"], "a save");
                    assert!(put.over(7));
                    break;
                }
                (Status::Ok, label) => assert_eq!(label, op::QUIT),
                _ => {}
            }
            assert_eq!(stick.writes(), 0);
        }
    }
    assert!(saved > 200, "{saved}");
}

#[test]
fn a_damaged_volume_is_refused_or_written_inside() {
    let image = disk(&[(0x0C, volume(true)), (0x83, vec![0xAA; 64 * 512])]);
    let facts = told(&volume(true));
    let mut random = Random(0xBAD_57CC);
    for _ in 0..3000 {
        let mut bytes = image.clone();
        for _ in 0..1 + random.below(4) {
            // The boot sector, the FATs, the root's first clusters.
            let at = 64 * 512 + random.below(60 * 512);
            bytes[at] = random.next() as u8;
        }
        // `Stick` fails the test at a write outside the partition.
        let (done, stick) = save_with(Stick::new(bytes.clone()), &facts, "NEW.BIN", &pattern(5, 1500), |_| {});
        let end = bytes.len() - 64 * 512;
        assert!(stick.mem.bytes[..64 * 512] == bytes[..64 * 512] && stick.mem.bytes[end..] == bytes[end..]);
        if matches!(done, Err(NotSaved::No(_))) {
            assert!(stick.mem.bytes == bytes);
        }
    }
}

#[test]
fn the_waits_and_the_mark_agree() {
    assert_eq!(MARKER, nacre_report::MARKER);
    // The shell hears of a `usbput` that was ended for its silence.
    assert!(answer_wait_ns(op::COMMIT) > SAVE_SILENT_NS && answer_wait_ns(op::BEGIN) > SAVE_SILENT_NS);
    assert_eq!(answer_wait_ns(op::PUT), ANSWER_WAIT_NS);
    // The words of the kernels that do not save must not hold the mark.
    for label in 0..100 {
        assert!(Status::of(label).is_none_or(|status| !status.say().contains(MARKER)));
    }
}
