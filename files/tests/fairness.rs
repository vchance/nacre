//! One client does what it can to harm another (`docs/design-storage-fairness.md`):
//! it fills the pool through a grant with a cap, and it changes so much that the
//! conflict log has no room.

use nacre_files::proto::{self, BUFFER, DURABLE, ROOT_HANDLE, capped, kind, op, status};
use nacre_files::service::group::Submitted;
use nacre_files::service::{Clock, Config, Service};
use nacre_fs::{FormatOptions, Fs, MemDevice, OWNER_KEYS, Stamp, WallClock};

const MS: u64 = 1_000_000;
/// Rights to everything in the root folder, and a number.
const GREEDY: u64 = 0x1_0000 | 0x7ff;
const NORMAL: u64 = 0x2_0000 | 0x7ff;

struct Rig {
    service: Service<MemDevice>,
    buffer: Vec<u8>,
    now: u64,
}

impl Rig {
    fn new() -> Self {
        Self::of_format(FormatOptions::default().version)
    }

    fn of_format(version: u32) -> Self {
        let fs = Fs::format(MemDevice::new(32768), FormatOptions { version, ..FormatOptions::default() }).unwrap();
        Self { service: Service::new(fs, Config::F3), buffer: vec![0; BUFFER], now: 1000 * MS }
    }

    fn open(&mut self, grant: u64) -> usize {
        self.service.open(grant, proto::VERSION, self.now).unwrap().slot
    }

    /// One request, a tenth of a millisecond after the last.
    fn call(&mut self, slot: usize, label: u32, words: [u64; 4], input: &[u8]) -> (u32, [u64; 4]) {
        self.now += MS / 10;
        self.buffer[..input.len()].copy_from_slice(input);
        let stamp = Stamp { boot: [7; 16], monotonic: self.now, wall: None };
        let clock = Clock { time: nacre_fs::format::TimeKind::Unknown, monotonic: self.now, wall: WallClock::Unconfirmed, stamp };
        let reply = self.service.request(slot, label, words, &mut self.buffer, &clock);
        (reply.status, reply.words)
    }

    fn ok(&mut self, slot: usize, label: u32, words: [u64; 4], input: &[u8]) -> u64 {
        let (status, words) = self.call(slot, label, words, input);
        assert_eq!(status, status::OK, "operation {label}");
        words[0]
    }

    fn create(&mut self, slot: usize, txn: u64, name: &str) -> u64 {
        self.ok(slot, op::CREATE, [ROOT_HANDLE, txn, name.len() as u64, kind::FILE], name.as_bytes())
    }

    fn write(&mut self, slot: usize, txn: u64, file: u64, at: u64, bytes: &[u8]) -> u32 {
        self.call(slot, op::WRITE, [file, txn, at, bytes.len() as u64], bytes).0
    }

    /// Makes and removes empty files until it has done so `times` or is
    /// refused: how many, and the refusal.
    fn churn(&mut self, slot: usize, from: usize, times: usize) -> (usize, u32) {
        for n in from..from + times {
            let name = format!("junk {n}");
            let (status, words) = self.call(slot, op::CREATE, [ROOT_HANDLE, 0, name.len() as u64, kind::FILE], name.as_bytes());
            if status != status::OK {
                return (n - from, status);
            }
            self.ok(slot, op::RELEASE, [words[0], 0, 0, 0], &[]);
            let (status, _) = self.call(slot, op::REMOVE, [ROOT_HANDLE, 0, name.len() as u64, 0], name.as_bytes());
            if status != status::OK {
                return (n - from, status);
            }
        }
        (times, status::OK)
    }
}

#[test]
fn a_cap_bounds_what_is_stored_through_a_grant() {
    let mut rig = Rig::new();
    let (greedy, normal) = (rig.open(capped(GREEDY, 4)), rig.open(NORMAL));
    let big = vec![5; 64 << 10];
    let file = rig.create(greedy, 0, "big");
    let mut written = 0u64;
    let refused = loop {
        // Over the same place again: what is stored counts, not what is kept.
        let words = [file, 0, written % (1 << 20), big.len() as u64];
        match rig.call(greedy, op::WRITE | DURABLE, words, &big).0 {
            status::OK => written += big.len() as u64,
            refused => break refused,
        }
        assert!(written < 8 << 20, "never refused");
    };
    assert_eq!(refused, status::NO_SPACE);
    assert!((1 << 20..=4 << 20).contains(&written), "{written}");
    // A new session of the same grant has no more; another grant is not asked.
    let again = rig.open(capped(GREEDY, 4));
    let other = rig.ok(again, op::LOOKUP, [ROOT_HANDLE, 0, 3, 0], b"big");
    assert_eq!(rig.write(again, 0, other, 0, &big), status::NO_SPACE);
    let theirs = rig.create(normal, 0, "theirs");
    for n in 0..100 {
        assert_eq!(rig.write(normal, 0, theirs, n * big.len() as u64, &big), status::OK);
    }
    // It may still tidy up, and read.
    rig.ok(greedy, op::READ, [file, 0, 0, 100], &[]);
    rig.ok(greedy, op::REMOVE, [ROOT_HANDLE, 0, 3, 0], b"big");
}

/// The blocks the pool has free, everything written.
fn free(rig: &mut Rig, slot: usize) -> u64 {
    rig.ok(slot, op::SYNC, [0; 4], &[]);
    rig.call(slot, op::INFO, [0; 4], &[]).1[2]
}

/// What the cap counts is what the pool loses: not much less, and for small
/// writes that share a checkpoint not many times more.
#[test]
fn what_is_counted_is_about_what_is_stored() {
    const CAP: u64 = 2 << 20;
    for (durable, files) in [(DURABLE, 0), (DURABLE, 1500), (0, 0)] {
        let mut rig = Rig::new();
        let normal = rig.open(NORMAL);
        for n in 0..files {
            let file = rig.create(normal, 0, &format!("file {n}"));
            rig.ok(normal, op::RELEASE, [file, 0, 0, 0], &[]);
        }
        let greedy = rig.open(capped(GREEDY, 2));
        let file = rig.create(greedy, 0, "f");
        let before = free(&mut rig, normal);
        let mut size = 0;
        let refused = loop {
            let status = rig.call(greedy, op::WRITE | durable, [file, 0, size, 100], &[7; 100]).0;
            if status != status::OK || size > 4 << 20 {
                break status;
            }
            size += 100;
        };
        assert_eq!(refused, status::NO_SPACE);
        let lost = (before - free(&mut rig, normal)) * 4096;
        assert!(lost < 2 * CAP, "{lost} bytes stored, {files} files");
        if durable == 0 {
            assert!(size > CAP / 8, "refused after {size} bytes");
        }
    }
}

/// Changing only a file's record stores something too.
#[test]
fn neither_truncating_nor_marking_is_a_way_round_the_cap() {
    let mut rig = Rig::new();
    let greedy = rig.open(capped(GREEDY, 1));
    let file = rig.create(greedy, 0, "f");
    assert_eq!(rig.write(greedy, 0, file, 0, &[5; 4096]), status::OK);
    let sizes = (0..10_000).take_while(|n| rig.call(greedy, op::TRUNCATE | DURABLE, [file, 0, 8192 + n % 2, 0], &[]).0 == status::OK);
    assert!((10..=256).contains(&sizes.count()));
    // Nor is emptying it again and again.
    let mut rig = Rig::new();
    let greedy = rig.open(capped(GREEDY, 1));
    let file = rig.create(greedy, 0, "f");
    let sizes = (0..10_000).take_while(|n| rig.call(greedy, op::TRUNCATE | DURABLE, [file, 0, n % 2, 0], &[]).0 == status::OK);
    assert!((10..=256).contains(&sizes.count()));
}

/// Few changes can make the pool write much, if they are far apart, and what is
/// taken away does not hide them.
#[test]
fn changes_far_apart_count_as_what_they_make_the_pool_write() {
    const CAP: u64 = 2 << 20;
    for hide in [false, true] {
        let mut rig = Rig::new();
        let (greedy, normal) = (rig.open(capped(GREEDY, 2)), rig.open(NORMAL));
        for n in 0..5000 {
            let file = rig.create(normal, 0, &format!("file {n:04}"));
            rig.ok(normal, op::RELEASE, [file, 0, 0, 0], &[]);
        }
        let mine = rig.create(greedy, 0, "mine");
        let before = free(&mut rig, normal);
        let rounds = (0..1000u64).take_while(|round| {
            if hide && rig.write(greedy, 0, mine, 0, b"x") != status::OK {
                return false;
            }
            let txn = rig.ok(greedy, op::BEGIN, [0; 4], &[]);
            for n in (0..5000).step_by(200) {
                let file = rig.ok(greedy, op::LOOKUP, [ROOT_HANDLE, txn, 9, 0], format!("file {n:04}").as_bytes());
                rig.ok(greedy, op::TRUNCATE, [file, txn, 8192 + round % 2, 0], &[]);
                rig.ok(greedy, op::RELEASE, [file, 0, 0, 0], &[]);
            }
            if hide {
                rig.ok(greedy, op::TRUNCATE, [mine, txn, 0, 0], &[]);
            }
            rig.call(greedy, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]).0 == status::OK
        });
        assert!((1..100).contains(&rounds.count()));
        let lost = (before - free(&mut rig, normal)) * 4096;
        assert!((CAP / 2..2 * CAP).contains(&lost), "{lost} bytes stored");
    }
}

/// Asks again after a checkpoint gap when told that there is no room now.
fn patient(rig: &mut Rig, slot: usize, label: u32, words: [u64; 4], input: &[u8]) -> (u32, u64) {
    for _ in 0..3 {
        let (status, words) = rig.call(slot, label, words, input);
        if status != status::LATER {
            return (status, words[0]);
        }
        rig.now += Config::F3.checkpoint_gap;
    }
    panic!("later for three gaps");
}

/// Nothing is free because it waits for a checkpoint, and asking again helps.
#[test]
fn what_waits_for_a_checkpoint_is_held_to_the_cap() {
    const CAP: u64 = 2 << 20;
    let mut rig = Rig::new();
    let (greedy, normal) = (rig.open(capped(GREEDY, 2)), rig.open(NORMAL));
    let before = free(&mut rig, normal);
    let files = (0..20_000).take_while(|n| {
        let name = format!("file {n:05}");
        let words = [ROOT_HANDLE, 0, 10, kind::FILE];
        let (made, file) = patient(&mut rig, greedy, op::CREATE, words, name.as_bytes());
        if made != status::OK {
            assert_eq!(made, status::NO_SPACE);
            return false;
        }
        let wrote = patient(&mut rig, greedy, op::WRITE, [file, 0, 0, 2048], &[7; 2048]).0;
        rig.ok(greedy, op::RELEASE, [file, 0, 0, 0], &[]);
        wrote == status::OK
    });
    assert!((100..1000).contains(&files.count()));
    let lost = (before - free(&mut rig, normal)) * 4096;
    assert!((CAP / 2..CAP * 3 / 2).contains(&lost), "{lost} bytes stored");
}

/// However fast the changes come, what waits cannot be more than is left.
#[test]
fn a_burst_is_told_to_wait() {
    let mut rig = Rig::new();
    let (greedy, normal) = (rig.open(capped(GREEDY, 1)), rig.open(NORMAL));
    for n in 0..200 {
        let file = rig.create(normal, 0, &format!("file {n:04}"));
        rig.ok(normal, op::RELEASE, [file, 0, 0, 0], &[]);
    }
    free(&mut rig, normal);
    let at = rig.now;
    let longer = |rig: &mut Rig, n: u64| {
        let file = rig.ok(greedy, op::LOOKUP, [ROOT_HANDLE, 0, 9, 0], format!("file {n:04}").as_bytes());
        let status = rig.call(greedy, op::TRUNCATE, [file, 0, 8192, 0], &[]).0;
        rig.ok(greedy, op::RELEASE, [file, 0, 0, 0], &[]);
        status
    };
    let done = (0..200).take_while(|&n| {
        rig.now = at;
        longer(&mut rig, n) == status::OK
    });
    let done = done.count() as u64;
    assert!((5..=64).contains(&done), "{done}");
    rig.now = at;
    assert_eq!(longer(&mut rig, done), status::LATER);
    rig.now = at + Config::F3.checkpoint_gap;
    assert_eq!(longer(&mut rig, done), status::OK);
}

/// One transaction may pass what is left, but not need more than a whole cap.
#[test]
fn one_commit_is_held_to_a_cap_too() {
    let mut rig = Rig::new();
    let (greedy, normal) = (rig.open(capped(GREEDY, 1)), rig.open(NORMAL));
    for n in 0..400 {
        let file = rig.create(normal, 0, &format!("file {n:04}"));
        rig.ok(normal, op::RELEASE, [file, 0, 0, 0], &[]);
    }
    for (files, answer) in [(400, status::TOO_LARGE), (50, status::OK)] {
        let txn = rig.ok(greedy, op::BEGIN, [0; 4], &[]);
        for n in 0..files {
            let file = rig.ok(greedy, op::LOOKUP, [ROOT_HANDLE, txn, 9, 0], format!("file {n:04}").as_bytes());
            rig.ok(greedy, op::TRUNCATE, [file, txn, 8192, 0], &[]);
            rig.ok(greedy, op::RELEASE, [file, 0, 0, 0], &[]);
        }
        assert_eq!(rig.call(greedy, op::COMMIT, [txn, 0, 0, 0], &[]).0, answer, "{files} files");
    }
}

/// What a transaction makes itself lies side by side and counts by its size, so
/// that many small files can be made at once.
#[test]
fn many_new_files_fit_in_one_commit() {
    for version in [1, 2] {
        let mut rig = Rig::of_format(version);
        let (greedy, normal) = (rig.open(capped(GREEDY, 2)), rig.open(NORMAL));
        for n in 0..500 {
            let file = rig.create(normal, 0, &format!("file {n:04}"));
            rig.ok(normal, op::RELEASE, [file, 0, 0, 0], &[]);
        }
        let before = free(&mut rig, normal);
        let txn = rig.ok(greedy, op::BEGIN, [0; 4], &[]);
        let folder = rig.ok(greedy, op::CREATE, [ROOT_HANDLE, txn, 3, kind::DIR], b"new");
        for n in 0..400 {
            let name = format!("file {n:04}");
            let file = rig.ok(greedy, op::CREATE, [folder, txn, 9, kind::FILE], name.as_bytes());
            assert_eq!(rig.write(greedy, txn, file, 0, &[7; 100]), status::OK);
            rig.ok(greedy, op::RELEASE, [file, 0, 0, 0], &[]);
        }
        rig.ok(greedy, op::COMMIT, [txn, 0, 0, 0], &[]);
        let lost = (before - free(&mut rig, normal)) * 4096;
        // And it was charged about that: as much again does not fit for ever.
        assert!(lost > 100 << 10 && lost < 2 << 20, "{lost} bytes stored, format {version}");
        let more = (0..100u64).take_while(|n| {
            let txn = rig.ok(greedy, op::BEGIN, [0; 4], &[]);
            let folder = rig.ok(greedy, op::CREATE, [ROOT_HANDLE, txn, 5, kind::DIR], format!("new{n:02}").as_bytes());
            for n in 0..400 {
                let file = rig.ok(greedy, op::CREATE, [folder, txn, 9, kind::FILE], format!("file {n:04}").as_bytes());
                assert_eq!(rig.write(greedy, txn, file, 0, &[7; 100]), status::OK);
                rig.ok(greedy, op::RELEASE, [file, 0, 0, 0], &[]);
            }
            rig.ok(greedy, op::RELEASE, [folder, 0, 0, 0], &[]);
            patient(&mut rig, greedy, op::COMMIT, [txn, 0, 0, 0], &[]).0 == status::OK
        });
        let more = more.count();
        assert!((1..30).contains(&more), "{more} more, format {version}");
        let lost = (before - free(&mut rig, normal)) * 4096;
        assert!(lost < 4 << 20, "{lost} bytes stored, format {version}");
    }
}

/// New files that something else was made between lie apart, and each counts as
/// the leaf it makes the pool write, whatever filled the gaps.
#[test]
fn new_files_far_apart_count_as_leaves() {
    for version in [1, 2] {
        for apart in ["not", "by another", "by what it removed too"] {
            let mut rig = Rig::of_format(version);
            let (greedy, normal) = (rig.open(capped(GREEDY, 1)), rig.open(NORMAL));
            let txn = rig.ok(greedy, op::BEGIN, [0; 4], &[]);
            let folder = rig.ok(greedy, op::CREATE, [ROOT_HANDLE, txn, 3, kind::DIR], b"new");
            for n in 0..300 {
                let name = format!("file {n:04}");
                if apart == "by what it removed too" {
                    let gone = rig.ok(greedy, op::CREATE, [folder, txn, 4, kind::FILE], b"gone");
                    rig.ok(greedy, op::RELEASE, [gone, 0, 0, 0], &[]);
                }
                let file = rig.ok(greedy, op::CREATE, [folder, txn, 9, kind::FILE], name.as_bytes());
                rig.ok(greedy, op::RELEASE, [file, 0, 0, 0], &[]);
                if apart == "by what it removed too" {
                    rig.ok(greedy, op::REMOVE, [folder, txn, 4, 0], b"gone");
                }
                if apart != "not" {
                    let between = rig.create(normal, 0, &name);
                    assert_eq!(rig.write(normal, 0, between, 0, &[7; 2048]), status::OK);
                    rig.ok(normal, op::RELEASE, [between, 0, 0, 0], &[]);
                }
            }
            let answer = if apart == "not" { status::OK } else { status::TOO_LARGE };
            assert_eq!(rig.call(greedy, op::COMMIT, [txn, 0, 0, 0], &[]).0, answer, "format {version}, apart: {apart}");
        }
    }
}

/// So do names in folders that were there, and twice: a client chooses where they
/// go, and there they may split leaves or need nodes above that no other shares.
#[test]
fn names_in_many_folders_count() {
    // With one leaf for each name 50 would fit, in either format.
    for version in [1, 2] {
        let mut rig = Rig::of_format(version);
        let (greedy, normal) = (rig.open(capped(GREEDY, 1)), rig.open(NORMAL));
        for n in 0..50 {
            let folder = rig.ok(normal, op::CREATE, [ROOT_HANDLE, 0, 11, kind::DIR], format!("folder {n:04}").as_bytes());
            let file = rig.ok(normal, op::CREATE, [folder, 0, 3, kind::FILE], b"old");
            for handle in [file, folder] {
                rig.ok(normal, op::RELEASE, [handle, 0, 0, 0], &[]);
            }
        }
        let txn = rig.ok(greedy, op::BEGIN, [0; 4], &[]);
        for n in 0..50 {
            let folder = rig.ok(greedy, op::LOOKUP, [ROOT_HANDLE, txn, 11, 0], format!("folder {n:04}").as_bytes());
            let file = rig.ok(greedy, op::CREATE, [folder, txn, 3, kind::FILE], b"new");
            for handle in [file, folder] {
                rig.ok(greedy, op::RELEASE, [handle, 0, 0, 0], &[]);
            }
        }
        let refused = rig.call(greedy, op::COMMIT, [txn, 0, 0, 0], &[]).0;
        assert_eq!(refused, status::TOO_LARGE, "format {version}");
    }
}

/// In a pool of format 2 a new version of a file copies the places of all its
/// chunks.
#[test]
fn the_versions_of_a_large_file_count() {
    const CAP: u64 = 4 << 20;
    let mut rig = Rig::of_format(2);
    let (greedy, normal) = (rig.open(capped(GREEDY, 4)), rig.open(NORMAL));
    let big = rig.ok(normal, op::CREATE, [ROOT_HANDLE, 0, 3, kind::FILE | 12 << 16], b"big");
    for n in 0..256 {
        assert_eq!(rig.write(normal, 0, big, n << 16, &[1; 65536]), status::OK);
    }
    let theirs = rig.ok(greedy, op::LOOKUP, [ROOT_HANDLE, 0, 3, 0], b"big");
    let before = free(&mut rig, normal);
    let writes = (0..1000u64).take_while(|n| patient(&mut rig, greedy, op::WRITE | DURABLE, [theirs, 0, n % 5 * 4096, 1], b"x").0 == status::OK);
    assert!((2..100).contains(&writes.count()));
    let lost = (before - free(&mut rig, normal)) * 4096;
    assert!(lost < 2 * CAP, "{lost} bytes stored");
}

/// The program's loop: who waits for a checkpoint gets it at the next one that may
/// be made, also when a client near its cap wants it early.
#[test]
fn a_client_near_its_cap_delays_nobody() {
    let mut rig = Rig::new();
    let (greedy, normal) = (rig.open(capped(GREEDY, 1)), rig.open(NORMAL));
    let theirs = rig.create(normal, 0, "theirs");
    let files: Vec<u64> = (0..25).map(|n| rig.create(greedy, 0, &format!("g{n}"))).collect();
    free(&mut rig, normal);
    let (mut asked, mut answered) = (None, 0);
    for n in 0..30_000usize {
        rig.now += MS / 10;
        let clock = Clock { time: nacre_fs::format::TimeKind::Unknown, monotonic: rig.now, wall: WallClock::Unconfirmed, stamp: Stamp { boot: [7; 16], monotonic: rig.now, wall: None } };
        rig.service.tick(&clock);
        if rig.service.due().is_some_and(|due| due <= rig.now) {
            let flushed = rig.service.flush(&clock);
            assert!(flushed.iter().all(|f| f.reply.status == status::OK));
            answered += flushed.len();
            asked = None;
        }
        rig.buffer[0] = n as u8;
        match asked {
            None => {
                let words = [theirs, 0, 0, 1];
                let submitted = rig.service.request_grouped(normal, 7, op::WRITE | DURABLE, words, &mut rig.buffer, &clock);
                assert!(matches!(submitted, Submitted::Parked));
                asked = Some(rig.now);
            }
            Some(at) => {
                assert!(rig.now - at <= Config::F3.checkpoint_gap + MS, "waited {} ms", (rig.now - at) / MS);
                rig.service.request_grouped(greedy, 8, op::WRITE, [files[n % 25], 0, 0, 1], &mut rig.buffer, &clock);
            }
        }
    }
    assert!(answered > 100);
}

/// Another client's many changes do not pay for a client's few expensive ones.
#[test]
fn a_busy_neighbour_does_not_pay() {
    let rounds = |busy: u64| {
        let mut rig = Rig::new();
        let (greedy, normal) = (rig.open(capped(GREEDY, 2)), rig.open(NORMAL));
        for n in 0..5000 {
            let file = rig.create(normal, 0, &format!("file {n:04}"));
            rig.ok(normal, op::RELEASE, [file, 0, 0, 0], &[]);
        }
        let log = rig.create(normal, 0, "log");
        let rounds = (0..1000u64).take_while(|round| {
            for _ in 0..busy {
                assert_eq!(rig.write(normal, 0, log, 0, b"x"), status::OK);
            }
            let txn = rig.ok(greedy, op::BEGIN, [0; 4], &[]);
            for n in (0..5000).step_by(200) {
                let file = rig.ok(greedy, op::LOOKUP, [ROOT_HANDLE, txn, 9, 0], format!("file {n:04}").as_bytes());
                rig.ok(greedy, op::TRUNCATE, [file, txn, 8192 + round % 2, 0], &[]);
                rig.ok(greedy, op::RELEASE, [file, 0, 0, 0], &[]);
            }
            patient(&mut rig, greedy, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]).0 == status::OK
        });
        rounds.count()
    };
    let (alone, beside) = (rounds(0), rounds(100));
    assert!(beside <= alone, "{alone} alone, {beside} beside a busy one");
}

/// Past the cap a client can take away, but not for ever: that stores new
/// versions of the trees.
#[test]
fn taking_away_has_an_end_too() {
    const CAP: u64 = 1 << 20;
    let mut rig = Rig::new();
    let (greedy, normal) = (rig.open(capped(GREEDY, 1)), rig.open(NORMAL));
    for n in 0..1500 {
        let file = rig.create(normal, 0, &format!("file {n:04}"));
        rig.ok(normal, op::RELEASE, [file, 0, 0, 0], &[]);
    }
    let file = rig.create(greedy, 0, "f");
    let before = free(&mut rig, normal);
    let writes = (0..1000).take_while(|_| rig.call(greedy, op::WRITE | DURABLE, [file, 0, 0, 1], b"x").0 == status::OK);
    assert!((10..=256).contains(&writes.count()));
    // A removal beside other changes is not only taking away, nor is a new name.
    let both = [&b"file 1499"[..], b"another"].concat();
    assert_eq!(rig.call(greedy, op::RENAME, [ROOT_HANDLE, 0, ROOT_HANDLE, 9 | 7 << 32], &both).0, status::NO_SPACE);
    for longer in [0, 2] {
        let txn = rig.ok(greedy, op::BEGIN, [0; 4], &[]);
        rig.ok(greedy, op::REMOVE, [ROOT_HANDLE, txn, 9, 0], b"file 1499");
        for name in [&b"file 1498"[..], b"file 1497"].iter().take(longer) {
            let file = rig.ok(greedy, op::LOOKUP, [ROOT_HANDLE, txn, 9, 0], name);
            rig.ok(greedy, op::TRUNCATE, [file, txn, 8192, 0], &[]);
        }
        if longer == 0 {
            assert_eq!(rig.write(greedy, txn, file, 0, b"y"), status::OK);
        }
        assert_eq!(rig.call(greedy, op::COMMIT, [txn, 0, 0, 0], &[]).0, status::NO_SPACE);
    }
    let done = (0..1500).take_while(|n| {
        rig.call(greedy, op::REMOVE | DURABLE, [ROOT_HANDLE, 0, 9, 0], format!("file {n:04}").as_bytes()).0 == status::OK
    });
    assert!((10..1000).contains(&done.count()));
    let lost = (before - free(&mut rig, normal)) * 4096;
    assert!(lost < CAP * 5 / 2, "{lost} bytes stored");
}

/// A transaction that loses to another's stored nothing.
#[test]
fn a_conflict_does_not_count() {
    let mut rig = Rig::new();
    let (greedy, normal) = (rig.open(capped(GREEDY, 1)), rig.open(NORMAL));
    let file = rig.create(normal, 0, "f");
    let theirs = rig.ok(greedy, op::LOOKUP, [ROOT_HANDLE, 0, 1, 0], b"f");
    let big = vec![5; 64 << 10];
    for _ in 0..50 {
        let txn = rig.ok(greedy, op::BEGIN, [0; 4], &[]);
        assert_eq!(rig.write(greedy, txn, theirs, 0, &big), status::OK);
        assert_eq!(rig.write(normal, 0, file, 0, b"x"), status::OK);
        assert_eq!(rig.call(greedy, op::COMMIT, [txn, 0, 0, 0], &[]).0, status::CONFLICT);
    }
    assert_eq!(rig.write(greedy, 0, theirs, 0, &big), status::OK);
}

/// Making something and taking it away in one transaction is not only taking away.
#[test]
fn what_a_transaction_makes_and_removes_counts() {
    let mut rig = Rig::new();
    let greedy = rig.open(capped(GREEDY, 1));
    let kept = rig.create(greedy, 0, "kept");
    let commits = (0..10_000u64).take_while(|n| {
        let txn = rig.ok(greedy, op::BEGIN, [0; 4], &[]);
        let file = rig.create(greedy, txn, "f");
        rig.ok(greedy, op::RELEASE, [file, 0, 0, 0], &[]);
        rig.ok(greedy, op::REMOVE, [ROOT_HANDLE, txn, 1, 0], b"f");
        rig.ok(greedy, op::TRUNCATE, [kept, txn, 8192 + n % 2, 0], &[]);
        rig.call(greedy, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]).0 == status::OK
    });
    assert!((10..=256).contains(&commits.count()));
}

/// What many transactions store adds up.
#[test]
fn transactions_count_too() {
    let big = vec![5; 64 << 10];
    let mut rig = Rig::new();
    let greedy = rig.open(capped(GREEDY, 1));
    let commits = (0..100).take_while(|n| {
        let txn = rig.ok(greedy, op::BEGIN, [0; 4], &[]);
        let file = rig.create(greedy, txn, &format!("f{n}"));
        assert_eq!(rig.write(greedy, txn, file, 0, &big), status::OK);
        rig.call(greedy, op::COMMIT, [txn, 0, 0, 0], &[]).0 == status::OK
    });
    assert!((8..16).contains(&commits.count()));
}

/// What is changed in a map and written back counts, and needs room in the log.
#[test]
fn writing_a_map_back_counts_too() {
    let mut rig = Rig::new();
    let (greedy, normal) = (rig.open(capped(GREEDY, 1)), rig.open(NORMAL));
    let file = rig.create(greedy, 0, "f");
    assert_eq!(rig.write(greedy, 0, file, 0, &[5; 8192]), status::OK);
    let map = rig.ok(greedy, op::MAP, [file, 1, 0, 8192], &[]);
    let back = |rig: &mut Rig, n: u8| {
        rig.ok(greedy, op::MAP_STORE, [map, 0, 0, 1], &[n]);
        rig.call(greedy, op::WRITE_BACK | DURABLE, [map, 0, 0, 1], &[]).0
    };
    assert_eq!(back(&mut rig, 1), status::OK);
    rig.ok(normal, op::BEGIN, [0; 4], &[]);
    let done = (0..1000).take_while(|n| back(&mut rig, *n as u8) == status::OK).count();
    assert!((10..=256).contains(&done), "{done}");
    assert_eq!(back(&mut rig, 0), status::NO_SPACE);
}

/// A file of more chunks than the log has room for is removed like any other,
/// also while somebody's transaction is open.
#[test]
fn a_large_file_can_be_removed() {
    let mut rig = Rig::new();
    let (one, other) = (rig.open(GREEDY), rig.open(NORMAL));
    let txn = rig.ok(other, op::BEGIN, [0; 4], &[]);
    // One with a cap can do it too: what goes lies side by side.
    let small = rig.open(capped(0x3_0000 | 0x7ff, 4));
    for (name, truncate, who) in [("a", false, one), ("b", true, one), ("c", false, small)] {
        let file = rig.create(one, 0, name);
        for n in 0..OWNER_KEYS as u64 + 100 {
            assert_eq!(rig.write(one, 0, file, n * (128 << 10), b"x"), status::OK, "chunk {n}");
        }
        if truncate {
            rig.ok(one, op::TRUNCATE, [file, 0, 0, 0], &[]);
        }
        rig.ok(who, op::REMOVE, [ROOT_HANDLE, 0, 1, 0], name.as_bytes());
    }
    rig.ok(other, op::COMMIT, [txn, 0, 0, 0], &[]);
}

/// A client that comes after a busy one begins with nothing, and the busy one
/// does not by coming again.
#[test]
fn a_share_belongs_to_the_grant() {
    let mut rig = Rig::new();
    let (greedy, normal) = (rig.open(GREEDY), rig.open(NORMAL));
    rig.ok(normal, op::BEGIN, [0; 4], &[]);
    assert_eq!(rig.churn(greedy, 0, 40_000).1, status::FULL);
    rig.service.close(greedy);
    let next = rig.open(0x3_0000 | 0x7ff);
    assert_eq!(next, greedy, "the same place");
    assert_eq!(rig.churn(next, 50_000, 100), (100, status::OK));
    let again = rig.open(GREEDY);
    assert_eq!(rig.churn(again, 60_000, 100).1, status::FULL);
}

/// A commit refused for want of room is not made to conflict by what makes room
/// for it, and a refusal costs nobody else their transaction.
#[test]
fn a_refused_commit_keeps_its_place() {
    let mut rig = Rig::new();
    let (greedy, normal) = (rig.open(GREEDY), rig.open(NORMAL));
    let mine = rig.ok(greedy, op::BEGIN, [0; 4], &[]);
    for n in 0..20 {
        rig.create(greedy, mine, &format!("mine {n}"));
    }
    let theirs = rig.ok(normal, op::BEGIN, [0; 4], &[]);
    assert_eq!(rig.churn(greedy, 0, 40_000).1, status::FULL);
    assert_eq!(rig.call(greedy, op::COMMIT, [mine, 0, 0, 0], &[]).0, status::FULL);
    rig.ok(normal, op::ABORT, [theirs, 0, 0, 0], &[]);
    rig.ok(greedy, op::COMMIT, [mine, 0, 0, 0], &[]);
}

#[test]
fn a_transaction_past_the_cap_stores_nothing() {
    let mut rig = Rig::new();
    let greedy = rig.open(capped(GREEDY, 1));
    let txn = rig.ok(greedy, op::BEGIN, [0; 4], &[]);
    let file = rig.create(greedy, txn, "f");
    let big = vec![5; 64 << 10];
    for n in 0..20 {
        assert_eq!(rig.write(greedy, txn, file, n * big.len() as u64, &big), status::OK);
    }
    assert_eq!(rig.call(greedy, op::COMMIT, [txn, 0, 0, 0], &[]).0, status::NO_SPACE);
    assert_eq!(rig.call(greedy, op::COMMIT, [txn, 0, 0, 0], &[]).0, status::ABORTED);
    assert_eq!(rig.call(greedy, op::LOOKUP, [ROOT_HANDLE, 0, 1, 0], b"f").0, status::NOT_FOUND);
}

/// The normal client's transaction is open while the greedy one changes more
/// keys than the log holds.
#[test]
fn a_flood_of_changes_does_not_break_an_open_transaction() {
    let mut rig = Rig::new();
    let (greedy, normal) = (rig.open(GREEDY), rig.open(NORMAL));
    let file = rig.create(normal, 0, "theirs");
    let txn = rig.ok(normal, op::BEGIN, [0; 4], &[]);
    assert_eq!(rig.write(normal, txn, file, 0, b"all of it"), status::OK);
    let (done, refused) = rig.churn(greedy, 0, 40_000);
    assert_eq!(refused, status::FULL, "after {done}");
    assert!(done * 2 > OWNER_KEYS / 4, "refused too soon: {done}");
    rig.ok(normal, op::COMMIT, [txn, 0, 0, 0], &[]);
    // With nobody to harm it goes on at once.
    assert_eq!(rig.churn(greedy, 100_000, 5_000), (5_000, status::OK));
}

/// The share of the log's memory holds the largest ordinary transaction,
/// while another client's is open.
#[test]
fn a_full_transaction_commits_while_another_is_open() {
    for (files, bytes) in [(2040, 0), (1365, 300)] {
        let mut rig = Rig::new();
        let (shell, other) = (rig.open(NORMAL), rig.open(GREEDY));
        let theirs = rig.ok(shell, op::BEGIN, [0; 4], &[]);
        let txn = rig.ok(other, op::BEGIN, [0; 4], &[]);
        for n in 0..files {
            // Names of 30 bytes.
            let file = rig.create(other, txn, &format!("a file of a program, no. {n:05}"));
            if bytes > 0 {
                assert_eq!(rig.write(other, txn, file, 0, &vec![1; bytes]), status::OK, "{n}");
            }
            rig.ok(other, op::RELEASE, [file, 0, 0, 0], &[]);
        }
        assert_eq!(rig.call(other, op::COMMIT, [txn, 0, 0, 0], &[]).0, status::OK, "{files} files of {bytes}");
        rig.ok(shell, op::ABORT, [theirs, 0, 0, 0], &[]);
    }
}

/// Holding a transaction open is no way to stop the others either.
#[test]
fn an_idle_transaction_does_not_hold_the_others_up_for_long() {
    let mut rig = Rig::new();
    let (idle, busy) = (rig.open(GREEDY), rig.open(NORMAL));
    let file = rig.create(idle, 0, "f");
    let txn = rig.ok(idle, op::BEGIN, [0; 4], &[]);
    assert_eq!(rig.write(idle, txn, file, 0, b"x"), status::OK);
    let (done, refused) = rig.churn(busy, 0, 40_000);
    assert_eq!(refused, status::FULL, "after {done}");
    rig.now += Config::F3.txn_kept;
    assert_eq!(rig.churn(busy, 100_000, 5_000), (5_000, status::OK));
    // What was forgotten could have mattered to it: it is told so.
    assert_eq!(rig.call(idle, op::COMMIT, [txn, 0, 0, 0], &[]).0, status::CONFLICT);
}

/// A commit that is refused for the others' sake can be made later.
#[test]
fn a_refused_commit_stays_open() {
    let mut rig = Rig::new();
    let (greedy, normal) = (rig.open(GREEDY), rig.open(NORMAL));
    let theirs = rig.ok(normal, op::BEGIN, [0; 4], &[]);
    let (_, refused) = rig.churn(greedy, 0, 40_000);
    assert_eq!(refused, status::FULL);
    let txn = rig.ok(greedy, op::BEGIN, [0; 4], &[]);
    for n in 0..20 {
        rig.create(greedy, txn, &format!("mine {n}"));
    }
    assert_eq!(rig.call(greedy, op::COMMIT, [txn, 0, 0, 0], &[]).0, status::FULL);
    rig.ok(normal, op::ABORT, [theirs, 0, 0, 0], &[]);
    rig.ok(greedy, op::COMMIT, [txn, 0, 0, 0], &[]);
    rig.ok(greedy, op::LOOKUP, [ROOT_HANDLE, 0, 7, 0], b"mine 19");
}

/// What a grant other than the shell's and the watcher's is called.
fn other(n: u64) -> u64 {
    (0x10 + n) << 16 | 0x7ff
}

impl Rig {
    /// Makes a file with a long name outside a transaction: the status.
    fn long(&mut self, slot: usize, n: usize) -> u32 {
        let name = format!("{n:0>240}");
        let (status, words) = self.call(slot, op::CREATE, [ROOT_HANDLE, 0, name.len() as u64, kind::FILE], name.as_bytes());
        if status == status::OK {
            self.ok(slot, op::RELEASE, [words[0], 0, 0, 0], &[]);
        }
        status
    }

    /// How many of `times` short names the shell, which was there before,
    /// makes before it is refused.
    fn shell_makes(&mut self, slot: usize, times: usize) -> usize {
        (0..times)
            .take_while(|n| {
                let name = format!("shell {n}");
                let words = [ROOT_HANDLE, 0, name.len() as u64, kind::FILE];
                let (status, made) = self.call(slot, op::CREATE, words, name.as_bytes());
                if status == status::OK {
                    self.ok(slot, op::RELEASE, [made[0], 0, 0, 0], &[]);
                }
                status == status::OK
            })
            .count()
    }
}

/// Seven grants change all they can, each with a transaction open: the eighth
/// still has its sure part.
#[test]
fn seven_grants_flooding_do_not_shut_the_shell_out() {
    let mut rig = Rig::new();
    let shell = rig.open(NORMAL);
    rig.create(shell, 0, "here before");
    let greedy: Vec<usize> = (0..7).map(|n| rig.open(other(n))).collect();
    let theirs: Vec<u64> = greedy.iter().map(|&slot| rig.ok(slot, op::BEGIN, [0; 4], &[])).collect();
    let mut refused = 0;
    for n in 0..2500 {
        for (g, &slot) in greedy.iter().enumerate() {
            refused += usize::from(rig.long(slot, n * 10 + g) == status::FULL);
        }
    }
    assert!(refused > 0, "the flood met nothing");
    let made = rig.shell_makes(shell, 1000);
    assert_eq!(made, 1000);
    drop(theirs);
}

/// A program started again and again, a new grant each time, takes what the
/// others that are new or gone have among them, and no more.
#[test]
fn twenty_grants_that_ended_do_not_shut_the_shell_out() {
    let mut rig = Rig::new();
    let (shell, watcher) = (rig.open(NORMAL), rig.open(other(99)));
    rig.create(shell, 0, "here before");
    rig.ok(watcher, op::BEGIN, [0; 4], &[]);
    let mut first = 0;
    for grant in 0..20 {
        let slot = rig.open(other(grant));
        let made = (0..4000).take_while(|n| rig.long(slot, grant as usize * 10_000 + n) == status::OK).count();
        if grant == 0 {
            first = made;
        }
        rig.service.close(slot);
    }
    assert!(first > 100, "{first}");
    assert_eq!(rig.shell_makes(shell, 1000), 1000);
}
