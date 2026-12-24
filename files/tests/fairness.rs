//! One client does what it can to harm another (`docs/design-storage-fairness.md`):
//! it fills the pool through a grant with a cap, and it changes so much that the
//! conflict log has no room.

use nacre_files::proto::{self, BUFFER, ROOT_HANDLE, capped, kind, op, status};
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
        let fs = Fs::format(MemDevice::new(32768), FormatOptions::default()).unwrap();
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
        let clock = Clock { monotonic: self.now, wall: WallClock::Unconfirmed, stamp };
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
        match rig.write(greedy, 0, file, written % (1 << 20), &big) {
            status::OK => written += big.len() as u64,
            refused => break refused,
        }
        assert!(written < 8 << 20, "never refused");
    };
    assert_eq!(refused, status::NO_SPACE);
    assert!((1 << 20..=4 << 20).contains(&written), "{written}");
    // A new session of the same grant has no more; another grant is not asked.
    let again = rig.open(capped(GREEDY, 4));
    assert_eq!(rig.call(again, op::CREATE, [ROOT_HANDLE, 0, 1, kind::FILE], b"x").0, status::OK, "a little is left");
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

#[test]
fn one_byte_at_a_time_is_no_way_round_the_cap() {
    let mut rig = Rig::new();
    let greedy = rig.open(capped(GREEDY, 1));
    let file = rig.create(greedy, 0, "f");
    let writes = (0..10_000).take_while(|n| rig.write(greedy, 0, file, n % 7, b"x") == status::OK).count();
    // Each stores a block at the least.
    assert!((50..=256).contains(&writes), "{writes}");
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
