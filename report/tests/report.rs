//! The interface and the write, on volumes built in memory.

#[path = "../../fat/tests/common/mod.rs"]
mod common;

use common::{check, sound, Build, Mem, Op, SMALL};
use nacre_fat::{Device, Fault, Volume};
use nacre_report::*;

/// A disk in memory that enforces the narrowed range as the driver does.
struct Stick {
    mem: Mem,
    narrowed: Vec<(u64, u64)>,
    wide: bool,
    /// Flips a byte of the data of every block read after a write, from then on.
    lies: bool,
    wrote: bool,
    switched_off: bool,
    no_flush: bool,
    /// Every flush fails, of a disk that has one.
    flush_fails: bool,
    /// The write of this number is done, and then said to have failed.
    done_then_fail: Option<usize>,
    written: usize,
    /// The answer of the next narrowing is lost.
    lose_narrow: bool,
    reads: usize,
    /// The read of this number fails.
    fail_read: Option<usize>,
    /// From the read of this number on, after a write, zeros come back.
    garble: Option<usize>,
}

impl Stick {
    fn new(image: Vec<u8>) -> Stick {
        Stick { mem: Mem::new(image, 512), narrowed: Vec::new(), wide: true, lies: false, wrote: false, switched_off: false, no_flush: false, flush_fails: false, done_then_fail: None, written: 0, lose_narrow: false, reads: 0, fail_read: None, garble: None }
    }
    fn writes(&self) -> usize {
        self.mem.log.iter().filter(|op| matches!(op, Op::Write(..))).count()
    }
}

impl Device for Stick {
    fn block_bytes(&self) -> usize {
        self.mem.block_bytes()
    }
    fn blocks(&self) -> u64 {
        self.mem.blocks()
    }
    fn read(&mut self, block: u64, into: &mut [u8]) -> Result<(), Fault> {
        let number = self.reads;
        self.reads += 1;
        if self.fail_read == Some(number) {
            return Err(Fault);
        }
        self.mem.read(block, into)?;
        if self.wrote && self.garble.is_some_and(|from| number >= from) {
            into.fill(0);
        }
        if self.lies && self.wrote && into.starts_with(b"figures") {
            into[0] ^= 1;
        }
        Ok(())
    }
    fn write(&mut self, block: u64, from: &[u8]) -> Result<(), Fault> {
        self.wrote = true;
        let number = self.written;
        self.written += 1;
        self.mem.write(block, from)?;
        if self.done_then_fail == Some(number) {
            return Err(Fault);
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<(), Fault> {
        if self.no_flush || self.flush_fails {
            return Err(Fault);
        }
        self.mem.flush()
    }
}

impl Disk for Stick {
    fn narrow(&mut self, start: u64, blocks: u64) -> Result<(), Fault> {
        assert!(self.wide, "narrowed twice");
        self.wide = false;
        self.narrowed.push((start, blocks));
        self.mem.window = start..start + blocks;
        if std::mem::take(&mut self.lose_narrow) {
            return Err(Fault);
        }
        Ok(())
    }
    fn widen(&mut self) -> Result<(), Fault> {
        self.wide = true;
        self.mem.window = 0..self.mem.blocks();
        Ok(())
    }
    fn read_only(&self) -> bool {
        self.switched_off
    }
    fn cannot_flush(&self) -> bool {
        self.no_flush
    }
    fn refresh(&mut self) -> Result<(), Fault> {
        Ok(())
    }
}

fn volume(marked: bool) -> Vec<u8> {
    let mut b = Build::new(SMALL);
    b.file(2, b"OTHER   TXT", b"somebody's");
    if marked {
        b.file(2, b"NACRE   RPT", b"");
    }
    b.finish()
}

/// An MBR disk of the volumes, each with its partition type.
fn disk(parts: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut out = vec![0; 512 * 64];
    let mut at = 64usize;
    for (i, (kind, image)) in parts.iter().enumerate() {
        let entry = 446 + 16 * i;
        out[entry + 4] = *kind;
        out[entry + 8..entry + 12].copy_from_slice(&(at as u32).to_le_bytes());
        out[entry + 12..entry + 16].copy_from_slice(&((image.len() / 512) as u32).to_le_bytes());
        out.extend_from_slice(image);
        at += image.len() / 512;
    }
    out[510] = 0x55;
    out[511] = 0xAA;
    out
}

fn part(disk: &[u8], i: usize) -> Vec<u8> {
    let entry = 446 + 16 * i;
    let at = u32::from_le_bytes(disk[entry + 8..entry + 12].try_into().unwrap()) as usize * 512;
    let n = u32::from_le_bytes(disk[entry + 12..entry + 16].try_into().unwrap()) as usize * 512;
    disk[at..at + n].to_vec()
}

struct Run {
    server: Server,
    log: Vec<String>,
    now: u64,
}

impl Run {
    fn new() -> Run {
        Run { server: Server::new(), log: Vec::new(), now: 0 }
    }
    fn call(&mut self, stick: &mut Stick, badge: u64, label: u32, words: [u64; 4]) -> (Status, [u64; 4]) {
        let log = &mut self.log;
        self.server.handle(stick, badge, label, words, self.now, &mut |line| log.push(line.to_string()))
    }
    fn send(&mut self, stick: &mut Stick, badge: u64, name: &str, text: &[u8]) -> Result<Name, Refused> {
        send(&mut |label, words| {
            let (status, words) = self.call(stick, badge, label, words);
            Some((status as u32, words))
        }, name, text)
    }
}

fn text(n: usize) -> Vec<u8> {
    b"figures of a run\n".iter().copied().cycle().take(n).collect()
}

/// The checker's name of a root file.
fn path(name: &str) -> String {
    let (base, ext) = name.split_once('.').unwrap_or((name, ""));
    format!("/{base:<8}{ext:<3}")
}

fn files(image: &[u8]) -> std::collections::BTreeMap<String, Vec<u8>> {
    check(image).unwrap().files
}

#[test]
fn a_report_is_a_new_file_and_nothing_else_changes() {
    let before = volume(true);
    let mut stick = Stick::new(before.clone());
    let mut run = Run::new();
    let body = text(3000);
    let name = run.send(&mut stick, SUPERVISOR_BADGE, "bench.txt", &body).unwrap();
    assert_eq!(name.as_str(), "BENCH.TXT");
    let after = sound(&stick.mem.bytes).files;
    let mut expected = files(&before);
    expected.insert(path("BENCH.TXT"), body);
    assert_eq!(after, expected);
    assert_eq!(stick.narrowed, [(0, stick.blocks())]);
    assert!(stick.wide);
    assert!(run.log.iter().any(|l| l.starts_with("saved BENCH.TXT, 3000 bytes")), "{:?}", run.log);
    assert!(run.log.iter().all(|l| !l.contains("figures")));
}

#[test]
fn an_empty_report_is_an_empty_file() {
    let mut stick = Stick::new(volume(true));
    Run::new().send(&mut stick, SUPERVISOR_BADGE, "E.TXT", b"").unwrap();
    assert_eq!(sound(&stick.mem.bytes).files[&path("E.TXT")], b"");
}

#[test]
fn a_taken_name_gets_the_next_and_keeps_the_old() {
    let mut b = Build::new(SMALL);
    b.file(2, b"NACRE   RPT", b"");
    b.file(2, b"BENCH   TXT", b"older");
    b.file(2, b"BENCH1  TXT", b"old");
    b.dir(2, b"BENCH2  TXT");
    b.file(2, b"LONGNAMETXT", b"x");
    let before = b.finish();
    let mut stick = Stick::new(before.clone());
    let mut run = Run::new();
    assert_eq!(run.send(&mut stick, SUPERVISOR_BADGE, "BENCH.TXT", b"new").unwrap().as_str(), "BENCH3.TXT");
    assert_eq!(run.send(&mut stick, SUPERVISOR_BADGE, "LONGNAME.TXT", b"y").unwrap().as_str(), "LONGNAM1.TXT");
    let after = sound(&stick.mem.bytes).files;
    assert_eq!(after[&path("BENCH3.TXT")], b"new");
    assert_eq!(after[&path("LONGNAM1.TXT")], b"y");
    for (path, data) in files(&before) {
        assert_eq!(after[&path], data, "{path}");
    }
}

#[test]
fn numbered_names_stay_names() {
    let name = |t: &str| Name::new(t.as_bytes()).unwrap();
    assert_eq!(name("a.txt").numbered(0).unwrap().as_str(), "A.TXT");
    assert_eq!(name("ABCDEFGH.TXT").numbered(999).unwrap().as_str(), "ABCDE999.TXT");
    assert_eq!(name("COM.TXT").numbered(1), None);
    assert_eq!(name("COM.TXT").numbered(10).unwrap().as_str(), "COM10.TXT");
    for bad in ["", ".", "A", "A.", ".TXT", "ABCDEFGHI.TXT", "A.TEXT", "A B.TXT", "A/B.TXT", "A.B.TXT", "nul.txt", "COM1.TXT", "é.TXT"] {
        assert_eq!(Name::new(bad.as_bytes()), None, "{bad:?}");
    }
}

#[test]
fn a_program_chooses_only_a_name_of_its_own() {
    for bad in ["BOOTX64.EFI", "AUTOEXEC.BAT", "STARTUP.NSH", "A.INF", "A.EXE"] {
        assert_eq!(Name::new(bad.as_bytes()), None, "{bad:?}");
    }
    let mut stick = Stick::new(volume(true));
    let mut run = Run::new();
    for name in ["CONFIG.TXT", "SSH.TXT", "USERCONF.TXT", "AUTOBOOT.TXT", "N.TXT", "RN.TXT"] {
        assert_eq!(run.send(&mut stick, 2, name, b"x"), Err(Refused(Status::BadName)), "{name}");
    }
    assert_eq!(stick.writes(), 0);
    assert!(Status::BadName.say().contains("NR"));
    // Root may choose any.
    run.send(&mut stick, SUPERVISOR_BADGE, "CONFIG.TXT", b"x").unwrap();
    // No number after a name takes the beginning from it.
    for base in ["NR", "NRA", "NRABCDEF"] {
        let name = Name::new(format!("{base}.TXT").as_bytes()).unwrap();
        for n in 0..MAX_NAMES {
            assert!(name.numbered(n).unwrap().as_str().starts_with(SENDER_PREFIX));
        }
    }
    assert_eq!(run.send(&mut stick, 2, "nr.txt", b"x").unwrap().as_str(), "NR.TXT");
    assert_eq!(run.send(&mut stick, 2, "nr.txt", b"y").unwrap().as_str(), "NR1.TXT");
}

#[test]
fn every_name_taken() {
    let shape = common::Shape { clusters: 2000, ..SMALL };
    let mut b = Build::new(shape);
    b.file(2, b"NACRE   RPT", b"");
    b.entry(2, b"R       TXT", 0x20, 0, 0);
    for n in 1..MAX_NAMES {
        let mut short = *b"        TXT";
        let text = format!("R{n}");
        short[..text.len()].copy_from_slice(text.as_bytes());
        b.entry(2, &short, 0x20, 0, 0);
    }
    let mut stick = Stick::new(b.finish());
    assert_eq!(Run::new().send(&mut stick, SUPERVISOR_BADGE, "R.TXT", b"x"), Err(Refused(Status::NoName)));
    assert_eq!(stick.writes(), 0);
}

/// The status of a refusal, which must have written nothing.
fn refused(image: Vec<u8>, body: &[u8]) -> (Status, Vec<String>) {
    let mut stick = Stick::new(image.clone());
    let mut run = Run::new();
    let why = run.send(&mut stick, SUPERVISOR_BADGE, "BENCH.TXT", body).unwrap_err().0;
    assert_eq!(stick.writes(), 0, "{why:?}");
    assert!(stick.mem.bytes == image);
    (why, run.log)
}

#[test]
fn no_marker_no_write() {
    assert_eq!(refused(volume(false), b"x").0, Status::NoStick);
    assert_eq!(refused(disk(&[(0x0C, volume(false))]), b"x").0, Status::NoStick);
    // A directory of the name is not the marker.
    let mut b = Build::new(SMALL);
    b.dir(2, b"NACRE   RPT");
    assert_eq!(refused(b.finish(), b"x").0, Status::NoStick);
}

#[test]
fn an_efi_system_partition_is_skipped() {
    let before = disk(&[(0xEF, volume(true)), (0x0C, volume(false)), (0x0C, volume(true))]);
    let mut stick = Stick::new(before.clone());
    Run::new().send(&mut stick, SUPERVISOR_BADGE, "BENCH.TXT", b"x").unwrap();
    assert_eq!(part(&stick.mem.bytes, 0), part(&before, 0));
    assert_eq!(part(&stick.mem.bytes, 1), part(&before, 1));
    assert_eq!(sound(&part(&stick.mem.bytes, 2)).files[&path("BENCH.TXT")], b"x");
    let start = 64 + 2 * (volume(true).len() / 512) as u64;
    assert_eq!(stick.narrowed, [(start, volume(true).len() as u64 / 512)]);
}

#[test]
fn two_marked_volumes_are_refused() {
    let (why, _) = refused(disk(&[(0x0C, volume(true)), (0x0C, volume(true))]), b"x");
    assert_eq!(why, Status::Several);
}

#[test]
fn a_dirty_volume_is_not_written() {
    let mut image = volume(true);
    for copy in 0..SMALL.fats {
        image[SMALL.entry_at(copy, 1) + 3] &= !0x08;
    }
    let (why, log) = refused(image, b"x");
    assert_eq!(why, Status::NeedsCheck);
    assert!(log[0].contains("this stick needs a check on another computer"), "{log:?}");
}

#[test]
fn a_full_volume_says_so() {
    let mut b = Build::new(SMALL);
    b.file(2, b"NACRE   RPT", b"");
    b.file(2, b"BIG     BIN", &common::pattern(1, 190 * 512));
    assert_eq!(refused(b.finish(), &text(20 * 512)).0, Status::Full);
}

#[test]
fn another_volume_kind_is_named_in_the_log() {
    let mut image = volume(true);
    image[3..11].copy_from_slice(b"EXFAT   ");
    let (why, log) = refused(image, b"x");
    assert_eq!(why, Status::NoStick);
    assert!(log[0].contains("exFAT"), "{log:?}");
}

#[test]
fn what_comes_back_different_is_not_saved() {
    let mut stick = Stick::new(volume(true));
    stick.lies = true;
    assert_eq!(Run::new().send(&mut stick, SUPERVISOR_BADGE, "BENCH.TXT", &text(100)), Err(Refused(Status::Mismatch)));
    assert!(stick.wide);
}

#[test]
fn a_stick_that_fails_is_never_said_to_have_it() {
    let before = volume(true);
    let body = text(1500);
    for fail in 0.. {
        let mut stick = Stick::new(before.clone());
        stick.mem.fail_after = Some(fail);
        let got = Run::new().send(&mut stick, SUPERVISOR_BADGE, "BENCH.TXT", &body);
        assert!(stick.wide);
        match got {
            Ok(_) => {
                assert!(fail > 8, "{fail}");
                assert_eq!(sound(&stick.mem.bytes).files[&path("BENCH.TXT")], body);
                break;
            }
            // The flush before anything is written says its own.
            Err(Refused(Status::NoFlush)) => assert_eq!(stick.writes(), 0),
            Err(Refused(status)) => assert!(matches!(status, Status::Failed | Status::Broken), "operation {fail}: {status:?}"),
        }
    }
}

#[test]
fn saved_means_flushed() {
    let mut stick = Stick::new(volume(true));
    Run::new().send(&mut stick, SUPERVISOR_BADGE, "BENCH.TXT", &text(700)).unwrap();
    assert!(matches!(stick.mem.log.last(), Some(Op::Flush)));
}

fn words(len: usize, bytes: &[u8]) -> [u64; 4] {
    let mut out = [len as u64, 0, 0, 0];
    for (word, chunk) in out[1..].iter_mut().zip(bytes.chunks(8)) {
        let mut all = [0; 8];
        all[..chunk.len()].copy_from_slice(chunk);
        *word = u64::from_le_bytes(all);
    }
    out
}

#[test]
fn a_sender_that_stops_half_way_leaves_no_file() {
    let before = volume(true);
    let mut stick = Stick::new(before.clone());
    let mut run = Run::new();
    assert_eq!(run.call(&mut stick, 2, op::OPEN, open_words("NRDEAD.TXT")).0, Status::Ok);
    assert_eq!(run.call(&mut stick, 2, op::APPEND, words(4, b"half")).0, Status::Ok);
    assert_eq!(stick.writes(), 0);
    // Another waits, and cannot add to, finish or drop it.
    assert_eq!(run.send(&mut stick, 3, "NRB.TXT", b"x"), Err(Refused(Status::Busy)));
    assert_eq!(run.call(&mut stick, 3, op::APPEND, words(1, b"x")).0, Status::NotOpen);
    assert_eq!(run.call(&mut stick, 3, op::FINISH, [0; 4]).0, Status::NotOpen);
    assert_eq!(run.call(&mut stick, 3, op::DROP, [2, 0, 0, 0]).0, Status::Invalid);
    assert_eq!(run.send(&mut stick, 3, "NRB.TXT", b"x"), Err(Refused(Status::Busy)));
    // The supervisor says it ended.
    assert_eq!(run.call(&mut stick, SUPERVISOR_BADGE, op::DROP, [2, 0, 0, 0]).0, Status::Ok);
    assert_eq!(run.call(&mut stick, 2, op::FINISH, [0; 4]).0, Status::NotOpen);
    run.send(&mut stick, 3, "NRB.TXT", b"x").unwrap();
    let after = sound(&stick.mem.bytes).files;
    assert!(!after.contains_key(&path("NRDEAD.TXT")));
    assert_eq!(after.len(), files(&before).len() + 1);
}

#[test]
fn an_idle_report_gives_way() {
    let mut stick = Stick::new(volume(true));
    let mut run = Run::new();
    run.call(&mut stick, 2, op::OPEN, open_words("NRA.TXT"));
    run.now = 7;
    run.call(&mut stick, 2, op::APPEND, words(1, b"x"));
    run.now = 7 + IDLE_NS - 1;
    assert_eq!(run.call(&mut stick, 3, op::OPEN, open_words("NRB.TXT")).0, Status::Busy);
    run.now = 7 + IDLE_NS;
    assert_eq!(run.call(&mut stick, 3, op::OPEN, open_words("NRB.TXT")).0, Status::Ok);
    assert_eq!(run.call(&mut stick, 2, op::APPEND, words(1, b"x")).0, Status::NotOpen);
}

#[test]
fn text_is_bounded_and_plain() {
    let mut stick = Stick::new(volume(true));
    let mut run = Run::new();
    for byte in (0..=255u8).filter(|&b| !(b' '..=b'~').contains(&b) && !b"\n\r\t".contains(&b)) {
        assert_eq!(run.send(&mut stick, SUPERVISOR_BADGE, "A.TXT", &[b'a', byte]), Err(Refused(Status::BadText)), "{byte}");
        assert_eq!(run.call(&mut stick, 2, op::FINISH, [0; 4]).0, Status::NotOpen);
    }
    assert_eq!(run.send(&mut stick, SUPERVISOR_BADGE, "A.TXT", &text(MAX_REPORT + 1)), Err(Refused(Status::TooLong)));
    assert_eq!(run.call(&mut stick, 2, op::FINISH, [0; 4]).0, Status::NotOpen);
    assert_eq!(stick.writes(), 0);
    let shape = common::Shape { clusters: 2000, ..SMALL };
    let mut b = Build::new(shape);
    b.file(2, b"NACRE   RPT", b"");
    let mut stick = Stick::new(b.finish());
    run.send(&mut stick, SUPERVISOR_BADGE, "A.TXT", &text(MAX_REPORT)).unwrap();
    assert_eq!(sound(&stick.mem.bytes).files[&path("A.TXT")].len(), MAX_REPORT);
}

#[test]
fn hostile_words() {
    let mut stick = Stick::new(volume(true));
    let mut run = Run::new();
    for n in [0, 13, 16, 17, u64::MAX] {
        assert_eq!(run.call(&mut stick, 2, op::OPEN, [n, u64::MAX, u64::MAX, 0]).0, Status::BadName);
    }
    assert_eq!(run.call(&mut stick, 2, op::OPEN, open_words("NRA.TXT")).0, Status::Ok);
    for n in [0, CHUNK as u64 + 1, u64::MAX] {
        assert_eq!(run.call(&mut stick, 2, op::APPEND, [n, 0, 0, 0]).0, Status::Invalid);
    }
    assert_eq!(run.call(&mut stick, 2, 99, [0; 4]).0, Status::Invalid);
    assert_eq!(run.call(&mut stick, 2, op::FINISH, [0; 4]).0, Status::Ok);
}

#[test]
fn a_reserved_or_bad_name_is_refused_at_open() {
    let mut run = Run::new();
    let mut stick = Stick::new(volume(true));
    assert_eq!(run.send(&mut stick, SUPERVISOR_BADGE, "CON.TXT", b"x"), Err(Refused(Status::BadName)));
    assert_eq!(run.send(&mut stick, SUPERVISOR_BADGE, "a name", b"x"), Err(Refused(Status::BadName)));
    assert_eq!(run.send(&mut stick, SUPERVISOR_BADGE, "ABCDEFGHIJKLMNOPQ", b"x"), Err(Refused(Status::BadName)));
}

#[test]
fn every_status_has_words() {
    for code in 0..21 {
        assert!(!Status::of(code).unwrap().say().is_empty());
    }
    assert_eq!(Status::of(21), None);
    let mut stick = Stick::new(volume(true));
    let _ = Volume::open(&mut stick.mem).unwrap();
}

#[test]
fn a_driver_that_takes_no_writes_is_said() {
    let mut stick = Stick::new(volume(true));
    stick.switched_off = true;
    assert_eq!(Run::new().send(&mut stick, SUPERVISOR_BADGE, "A.TXT", b"x"), Err(Refused(Status::ReadOnly)));
    assert_eq!(stick.writes(), 0);
}

const SECOND: u64 = 1_000_000_000;

/// The words of an `OPEN`.
fn open_words(name: &str) -> [u64; 4] {
    let mut text = [0; 16];
    text[..name.len()].copy_from_slice(name.as_bytes());
    let word = |at: usize| u64::from_le_bytes(text[at..at + 8].try_into().unwrap());
    [name.len() as u64, word(0), word(8), 0]
}

#[test]
fn a_stick_that_cannot_flush_is_left_alone() {
    let before = volume(true);
    let mut stick = Stick::new(before.clone());
    stick.no_flush = true;
    let mut run = Run::new();
    for _ in 0..2 {
        assert_eq!(run.send(&mut stick, SUPERVISOR_BADGE, "BENCH.TXT", b"x"), Err(Refused(Status::NoFlush)));
    }
    assert_eq!(stick.writes(), 0);
    assert!(stick.mem.bytes == before);
    // Nor if it stops flushing between the opening and the end.
    stick.no_flush = false;
    assert_eq!(run.call(&mut stick, 2, op::OPEN, open_words("NRA.TXT")).0, Status::Ok);
    stick.no_flush = true;
    assert_eq!(run.call(&mut stick, 2, op::FINISH, [0; 4]).0, Status::NoFlush);
    assert_eq!(stick.writes(), 0);
}

#[test]
fn a_read_back_that_fails_after_the_write_is_never_no_stick() {
    // Every place a read can fail, or give what is not a volume.
    let before = volume(true);
    for garble in [false, true] {
        for fail in 0.. {
            let mut stick = Stick::new(before.clone());
            stick.garble = garble.then_some(fail);
            stick.fail_read = (!garble).then_some(fail);
            let mut run = Run::new();
            let got = run.call(&mut stick, 2, op::OPEN, open_words("NRA.TXT")).0;
            if got != Status::Ok {
                continue;
            }
            let got = run.call(&mut stick, 2, op::FINISH, [0; 4]).0;
            if stick.wrote && got != Status::Ok {
                // A read that failed is the stick's failure; one that gave
                // other bytes, a stick not to be trusted.
                let said = if garble { Status::Mismatch } else if stick.wrote { Status::Broken } else { Status::Failed };
                assert_eq!(got, said, "{garble} {fail}");
            }
            if stick.reads < fail {
                break;
            }
        }
    }
}

#[test]
fn a_lost_narrowing_is_widened() {
    let mut stick = Stick::new(volume(true));
    stick.lose_narrow = true;
    assert_eq!(Run::new().send(&mut stick, SUPERVISOR_BADGE, "A.TXT", b"x"), Err(Refused(Status::Failed)));
    assert!(stick.wide);
    assert_eq!(stick.writes(), 0);
}

#[test]
fn opening_again_does_not_start_the_time_again() {
    let mut stick = Stick::new(volume(true));
    let mut run = Run::new();
    let words = open_words("NRA.TXT");
    let piece = [1, u64::from(b'x'), 0, 0];
    assert_eq!(run.call(&mut stick, 2, op::OPEN, words).0, Status::Ok);
    while run.now < TOTAL_NS - 10 * SECOND {
        run.now += 10 * SECOND;
        assert_eq!(run.call(&mut stick, 2, op::OPEN, words).0, Status::Ok);
        assert_eq!(run.call(&mut stick, 3, op::OPEN, words).0, Status::Busy);
    }
    run.now = TOTAL_NS;
    assert_eq!(run.call(&mut stick, 2, op::APPEND, piece).0, Status::TooSlow);
    assert_eq!(run.call(&mut stick, 2, op::OPEN, words).0, Status::TooSlow);
    assert_eq!(run.call(&mut stick, 3, op::OPEN, words).0, Status::Ok);
    // Nor after it was given up for being idle.
    run.now += TOTAL_NS;
    assert_eq!(run.call(&mut stick, 3, op::FINISH, [0; 4]).0, Status::TooSlow);
    assert_eq!(run.call(&mut stick, 4, op::OPEN, words).0, Status::Ok);
    assert_eq!(stick.writes(), 0);
}

#[test]
fn each_badge_has_its_own_count_and_root_has_none() {
    let mut stick = Stick::new(volume(true));
    let mut run = Run::new();
    for n in 0..MAX_REPORTS {
        // A saved report and a refused one count alike.
        if n % 2 == 0 {
            run.send(&mut stick, 2, "NRA.TXT", b"x").unwrap();
        } else {
            assert_eq!(run.send(&mut stick, 2, "NRA.TXT", b"\x1b"), Err(Refused(Status::BadText)));
        }
        run.now += TOTAL_NS;
    }
    assert_eq!(run.send(&mut stick, 2, "NRA.TXT", b"x"), Err(Refused(Status::TooMany)));
    run.send(&mut stick, 3, "NRA.TXT", b"x").unwrap();
    for _ in 0..MAX_ALL_REPORTS {
        run.send(&mut stick, SUPERVISOR_BADGE, "A.TXT", b"x").unwrap();
    }
    // All programs together have a limit, which is not root's.
    for badge in 4..4 + u64::from(MAX_ALL_REPORTS) {
        if run.send(&mut stick, badge, "NRB.TXT", b"x").is_err() {
            break;
        }
    }
    assert_eq!(run.send(&mut stick, 99, "NRA.TXT", b"x"), Err(Refused(Status::TooMany)));
    run.send(&mut stick, SUPERVISOR_BADGE, "A.TXT", b"x").unwrap();
}

#[test]
fn a_save_that_failed_for_the_stick_is_not_counted() {
    let mut stick = Stick::new(volume(true));
    let mut run = Run::new();
    for _ in 0..2 * MAX_REPORTS {
        assert_eq!(run.call(&mut stick, 2, op::OPEN, open_words("NRA.TXT")).0, Status::Ok);
        stick.no_flush = true;
        assert_eq!(run.call(&mut stick, 2, op::FINISH, [0; 4]).0, Status::NoFlush);
        stick.no_flush = false;
    }
    run.send(&mut stick, 2, "NRA.TXT", b"x").unwrap();
}

#[test]
fn a_report_that_has_ended_has_no_clock() {
    let words = open_words("NRA.TXT");
    let mut stick = Stick::new(volume(true));
    let mut run = Run::new();
    // Refused for a byte, and for its length.
    assert_eq!(run.send(&mut stick, 2, "NRA.TXT", b"\x1b"), Err(Refused(Status::BadText)));
    assert_eq!(run.send(&mut stick, 3, "NRA.TXT", &text(MAX_REPORT + 1)), Err(Refused(Status::TooLong)));
    // Given up, open or not.
    assert_eq!(run.call(&mut stick, 4, op::OPEN, words).0, Status::Ok);
    assert_eq!(run.call(&mut stick, SUPERVISOR_BADGE, op::DROP, [4, 0, 0, 0]).0, Status::Ok);
    assert_eq!(run.call(&mut stick, 5, op::OPEN, words).0, Status::Ok);
    run.now = IDLE_NS;
    assert_eq!(run.call(&mut stick, 6, op::OPEN, words).0, Status::Ok);
    assert_eq!(run.call(&mut stick, SUPERVISOR_BADGE, op::DROP, [5, 0, 0, 0]).0, Status::Ok);
    run.now = 100 * TOTAL_NS;
    for badge in [2, 3, 4, 5] {
        assert_eq!(run.call(&mut stick, badge, op::OPEN, words).0, Status::Ok, "{badge}");
        run.call(&mut stick, SUPERVISOR_BADGE, op::DROP, [badge, 0, 0, 0]);
    }
}

#[test]
fn root_has_no_time_and_waits_for_no_place() {
    let mut stick = Stick::new(volume(true));
    let mut run = Run::new();
    let words = open_words("A.TXT");
    assert_eq!(run.call(&mut stick, SUPERVISOR_BADGE, op::OPEN, words).0, Status::Ok);
    run.now = 2 * TOTAL_NS;
    assert_eq!(run.call(&mut stick, SUPERVISOR_BADGE, op::APPEND, [1, u64::from(b'x'), 0, 0]).0, Status::Ok);
    assert_eq!(run.call(&mut stick, 2, op::OPEN, open_words("NRA.TXT")).0, Status::Busy);
    assert_eq!(run.call(&mut stick, SUPERVISOR_BADGE, op::FINISH, [0; 4]).0, Status::Ok);
    // Senders that were left unfinished fill every place.
    for badge in 2..2 + MAX_WAITING as u64 {
        run.now += IDLE_NS;
        assert_eq!(run.call(&mut stick, badge, op::OPEN, open_words("NRA.TXT")).0, Status::Ok);
    }
    run.now += IDLE_NS;
    assert_eq!(run.call(&mut stick, 99, op::OPEN, open_words("NRA.TXT")).0, Status::Busy);
    assert_eq!(run.call(&mut stick, SUPERVISOR_BADGE, op::OPEN, words).0, Status::Ok);
}

#[test]
fn badge_zero_is_nobody() {
    let mut stick = Stick::new(volume(true));
    let mut run = Run::new();
    assert_eq!(run.send(&mut stick, 0, "A.TXT", b"x"), Err(Refused(Status::Invalid)));
    assert_eq!(run.call(&mut stick, 0, op::DROP, [0; 4]).0, Status::Invalid);
    assert_eq!(stick.writes(), 0);
}

#[test]
fn a_marker_on_a_boot_partition_has_its_own_words() {
    assert_eq!(refused(disk(&[(0xEF, volume(true))]), b"x").0, Status::BootStick);
    assert_eq!(refused(disk(&[(0xEF, volume(true)), (0x0C, volume(false))]), b"x").0, Status::BootStick);
}

#[test]
fn a_gpt_with_more_entries_than_usual_is_not_read() {
    for entries in [MAX_PARTITIONS, MAX_PARTITIONS + 1, 8192] {
        let mut stick = Stick::new(gpt(entries));
        assert_eq!(choose(&mut stick).unwrap_err().status, Status::NoStick);
        // Over the cap: refused from the headers, with no array and no
        // partition read.
        if entries > MAX_PARTITIONS {
            assert!(stick.reads <= 4, "{entries}: {}", stick.reads);
        } else {
            assert!(stick.reads > MAX_PARTITIONS, "{entries}: {}", stick.reads);
        }
    }
}

#[test]
fn a_thousand_taken_names_are_one_look() {
    let shape = common::Shape { clusters: 2000, ..SMALL };
    let mut b = Build::new(shape);
    b.file(2, b"NACRE   RPT", b"");
    b.entry(2, b"R       TXT", 0x20, 0, 0);
    for n in 1..900 {
        let mut short = *b"        TXT";
        let text = format!("R{n}");
        short[..text.len()].copy_from_slice(text.as_bytes());
        b.entry(2, &short, 0x20, 0, 0);
    }
    let mut stick = Stick::new(b.finish());
    assert_eq!(Run::new().send(&mut stick, SUPERVISOR_BADGE, "R.TXT", b"x").unwrap().as_str(), "R900.TXT");
    assert!(stick.reads < 1000, "{}", stick.reads);
}

/// A disk with a protective MBR and a GPT of `entries` slots, all used.
fn gpt(entries: usize) -> Vec<u8> {
    fn crc(b: &[u8]) -> u32 { let mut c = !0u32; for &x in b { c ^= x as u32; for _ in 0..8 { c = if c & 1 != 0 { c >> 1 ^ 0xEDB88320 } else { c >> 1 } } } !c }
    let arr = entries * 128; let span = arr.div_ceil(512) as u64;
    let total = 2 * span + 3 + entries as u64 + 10;
    let mut d = vec![0u8; total as usize * 512];
    d[446 + 4] = 0xEE; d[446 + 8] = 1; d[446 + 12..446 + 16].copy_from_slice(&((total - 1) as u32).to_le_bytes()); d[510] = 0x55; d[511] = 0xAA;
    let first = 2 + span; let last = total - 2 - span;
    let mut a = vec![0u8; arr];
    for i in 0..entries { let e = &mut a[i * 128..(i + 1) * 128]; e[0] = 1; e[16..24].copy_from_slice(&(i as u64 + 1).to_le_bytes()); let s = first + i as u64; e[32..40].copy_from_slice(&s.to_le_bytes()); e[40..48].copy_from_slice(&s.to_le_bytes()); for k in 0..36 { e[56 + 2 * k..58 + 2 * k].copy_from_slice(&0x4e2du16.to_le_bytes()); } }
    let h = |mine: u64, other: u64, lba: u64| { let mut h = vec![0u8; 512]; h[..8].copy_from_slice(b"EFI PART"); h[8..12].copy_from_slice(&0x10000u32.to_le_bytes()); h[12] = 92;
        for (at, v) in [(24, mine), (32, other), (40, first), (48, last), (72, lba)] { h[at..at + 8].copy_from_slice(&v.to_le_bytes()); }
        h[56] = 9; h[80..84].copy_from_slice(&(entries as u32).to_le_bytes()); h[84] = 128; h[88..92].copy_from_slice(&crc(&a).to_le_bytes()); let c = crc(&h[..92]); h[16..20].copy_from_slice(&c.to_le_bytes()); h };
    d[512..1024].copy_from_slice(&h(1, total - 1, 2)); d[1024..1024 + arr].copy_from_slice(&a);
    let back = (total - 1 - span) as usize * 512; d[back..back + arr].copy_from_slice(&a);
    let l = (total as usize - 1) * 512; d[l..].copy_from_slice(&h(total - 1, 1, total - 1 - span));
    d
}

#[test]
fn a_check_is_asked_for_only_once_something_was_written() {
    let before = volume(true);
    let body = text(1500);
    let mut seen = [false; 2];
    for fail in 0.. {
        let mut stick = Stick::new(before.clone());
        stick.mem.fail_after = Some(fail);
        let got = Run::new().send(&mut stick, SUPERVISOR_BADGE, "A.TXT", &body);
        let changed = stick.mem.bytes != before;
        match got {
            Ok(_) => break,
            Err(Refused(Status::Failed)) => {
                assert!(!changed, "{fail}");
                seen[0] = true;
            }
            // A write that was asked for may have been done.
            Err(Refused(Status::Broken)) => {
                seen[1] = true;
            }
            Err(Refused(Status::NoFlush)) => {}
            Err(other) => panic!("{fail}: {other:?}"),
        }
    }
    assert_eq!(seen, [true; 2]);
    // A write that reached the stick though its answer did not: never "not on
    // it" of a stick that is no longer as it was.
    for n in 0.. {
        let mut stick = Stick::new(before.clone());
        stick.done_then_fail = Some(n);
        match Run::new().send(&mut stick, SUPERVISOR_BADGE, "A.TXT", &body) {
            Ok(_) => break,
            Err(Refused(status)) => {
                assert_eq!(status, Status::Broken, "write {n}");
                assert!(stick.mem.bytes != before, "write {n}");
            }
        }
    }
}

#[test]
fn a_flush_that_failed_is_not_a_stick_without_one() {
    let mut stick = Stick::new(volume(true));
    stick.flush_fails = true;
    assert_eq!(Run::new().send(&mut stick, SUPERVISOR_BADGE, "A.TXT", b"x"), Err(Refused(Status::Failed)));
    assert_eq!(stick.writes(), 0);
}

/// Long names that are the report's and its numbered ones, under other short
/// names: only `create` finds each taken.
#[test]
fn long_names_in_the_way_are_given_up_soon() {
    let shape = common::Shape { clusters: 8000, per_cluster: 1, ..SMALL };
    let mut b = Build::new(shape);
    b.file(2, b"NACRE   RPT", b"");
    for n in 0..1000u32 {
        let name = Name::new(b"NRA.TXT").unwrap().numbered(n).unwrap();
        let short: [u8; 11] = format!("X{n:07}TXT").into_bytes().try_into().unwrap();
        let sum = short.iter().fold(0u8, |s, &c| s.rotate_right(1).wrapping_add(c));
        let mut e = [0xffu8; 32];
        (e[0], e[11], e[12], e[13], e[26], e[27]) = (0x41, 0x0f, 0, sum, 0, 0);
        let text = name.as_str().as_bytes();
        for (i, at) in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30].into_iter().enumerate() {
            let unit: u16 = match i.cmp(&text.len()) {
                std::cmp::Ordering::Less => text[i].into(),
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 0xffff,
            };
            e[at..at + 2].copy_from_slice(&unit.to_le_bytes());
        }
        let at = b.slot(2, 1 + 2 * n as usize);
        b.v[at..at + 32].copy_from_slice(&e);
        let at = b.slot(2, 2 + 2 * n as usize);
        b.v[at..at + 32].fill(0);
        b.v[at..at + 11].copy_from_slice(&short);
        b.v[at + 11] = 0x20;
    }
    let mut stick = Stick::new(b.finish());
    assert_eq!(Run::new().send(&mut stick, SUPERVISOR_BADGE, "NRA.TXT", b"x"), Err(Refused(Status::NoName)));
    assert_eq!(stick.writes(), 0);
    assert!(stick.reads < 3000, "{}", stick.reads);
}

#[test]
fn a_finish_that_is_not_answered_is_not_said_to_have_failed() {
    for (lost, want) in [(op::OPEN, Status::Failed), (op::APPEND, Status::Failed), (op::FINISH, Status::Unknown)] {
        let got = nacre_report::send(&mut |label, _| (label != lost).then_some((0, [0; 4])), "A.TXT", b"x");
        assert_eq!(got, Err(Refused(want)));
    }
    // Nor one answered with what is no status, or with no name.
    for answer in [(99, [0; 4]), (0, [17, 0, 0, 0]), (0, [3, 0, 0, 0])] {
        let got = nacre_report::send(
            &mut |label, _| Some(if label == op::FINISH { answer } else { (0, [0; 4]) }),
            "A.TXT",
            b"x",
        );
        assert_eq!(got, Err(Refused(Status::Unknown)), "{answer:?}");
    }
}

/// What the look of the kernel `usb-save` says of a stick, by the same rules,
/// with nothing written.
#[test]
fn a_look_for_the_mark_writes_nothing_and_agrees() {
    for (parts, said) in [
        (vec![(0x0C, volume(true))], "marked"),
        (vec![(0x0C, volume(false))], "not"),
        (vec![(0xEF, volume(true))], "boot"),
        (vec![(0xEF, volume(true)), (0x0C, volume(false))], "boot"),
        (vec![(0xEF, volume(true)), (0x0C, volume(true))], "marked"),
        (vec![(0x0C, volume(true)), (0x0C, volume(true))], "marked"),
    ] {
        let mut stick = Stick::new(disk(&parts));
        assert_eq!(kind(marked(&mut stick)), said, "{:?}", parts.iter().map(|p| p.0).collect::<Vec<_>>());
        assert_eq!(stick.writes(), 0);
    }
    assert_eq!(marked(&mut Stick::new(vec![0; 512 * 100])), Marked::No);
}

fn kind(found: Marked) -> &'static str {
    match found {
        Marked::No => "not",
        Marked::Yes(_) => "marked",
        Marked::BootOnly => "boot",
        Marked::Unread => "unread",
    }
}

#[test]
fn a_mark_that_cannot_be_read_is_not_said_to_be_absent() {
    for parts in [
        vec![(0x0C, volume(true))],
        vec![(0xEF, volume(true)), (0x0C, volume(true))],
        vec![(0x0C, volume(false)), (0x0C, volume(true))],
    ] {
        let mut whole = Stick::new(disk(&parts));
        assert_eq!(kind(marked(&mut whole)), "marked");
        // Whichever read fails: it may be marked, or is still found to be.
        let mut unread = 0;
        for at in 0..whole.reads {
            let mut stick = Stick::new(disk(&parts));
            stick.fail_read = Some(at);
            let said = kind(marked(&mut stick));
            assert!(said == "unread" || said == "marked", "read {at} of {}: {said}", whole.reads);
            unread += usize::from(said == "unread");
        }
        assert!(unread > 0);
    }
}

#[test]
fn a_stick_is_known_again_by_its_size_first_block_and_boot_sector() {
    let image = disk(&[(0x0C, volume(true))]);
    let Marked::Yes(kept) = marked(&mut Stick::new(image.clone())) else {
        panic!("not marked");
    };
    let mut same = Stick::new(image.clone());
    assert_eq!(kept.check(&mut same), Same::Yes);
    assert_eq!(same.writes(), 0);
    // The volume's first block, by the MBR's first entry.
    let volume_at = u32::from_le_bytes(image[454..458].try_into().unwrap()) as usize * 512;
    // A byte of the disk's first block, and one of the volume's serial number.
    for at in [0, volume_at + 67] {
        let mut other = image.clone();
        other[at] ^= 1;
        assert_eq!(kept.check(&mut Stick::new(other)), Same::Other, "byte {at}");
    }
    let mut longer = image.clone();
    longer.extend_from_slice(&[0; 512]);
    assert_eq!(kept.check(&mut Stick::new(longer)), Same::Other);
    for read in 0..2 {
        let mut stick = Stick::new(image.clone());
        stick.fail_read = Some(read);
        assert_eq!(kept.check(&mut stick), Same::Unread, "read {read}");
    }
}

#[test]
fn exactly_one_marked_stick_is_chosen() {
    let yes = marked(&mut Stick::new(disk(&[(0x0C, volume(true))])));
    assert_eq!(kind(yes), "marked");
    let mut marks = Marks::default();
    assert_eq!(marks.chosen(), Err(NotChosen::None));
    assert!(!marks.take(Marked::No));
    assert!(!marks.take(Marked::BootOnly));
    assert_eq!(marks.chosen(), Err(NotChosen::BootOnly));
    assert!(marks.take(yes));
    assert_eq!(marks.chosen(), Ok(()));
    // One that could not be read may be a second marked one.
    let mut beside = marks;
    assert!(!beside.take(Marked::Unread));
    assert_eq!(beside.chosen(), Err(NotChosen::Unread));
    // A second one is not taken in its place, and nothing is written.
    assert!(!marks.take(yes));
    assert_eq!(marks.chosen(), Err(NotChosen::Several));
}
