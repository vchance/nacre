//! `WRITER` (`docs/design-pearl-sticks.md` 7.1, the writer of a stick): who wrote the newest root an opening of the pool found, and whether
//! this opening has written one since. It reads only, and the root folder's `HISTORY` is needed for it.

use nacre_files::proto::{self, ROOT_HANDLE, kind, op, status, writer};
use nacre_files::service::{Clock, Config, Service};
use nacre_fs::format::TimeKind;
use nacre_fs::{FaultDevice, FormatOptions, Fs, Retention, Rights, Stamp, WallClock};

const SECOND: u64 = 1_000_000_000;
const EPOCH: i64 = 1_800_000_000;
const POOL: [u8; 16] = *b"file service pl!";

/// One start of a machine: a service on a pool, every request stamped with this start's boot identifier.
struct Start {
    service: Service<FaultDevice>,
    boot: [u8; 16],
    now: u64,
    buffer: Vec<u8>,
}

impl Start {
    fn of(fs: Fs<FaultDevice>, boot: [u8; 16]) -> Self {
        Start { service: Service::new(fs, Config::F3).hold_until_change(), boot, now: SECOND, buffer: vec![0; proto::BUFFER] }
    }

    fn format(boot: [u8; 16]) -> Self {
        let options = FormatOptions { pool: POOL, retention: Retention::DEFAULT, ..FormatOptions::default() };
        Self::of(Fs::format(FaultDevice::new(1024), options).unwrap(), boot)
    }

    /// The same medium, read by another start.
    fn opened_by(&mut self, boot: [u8; 16]) -> Self {
        let image = self.service.fs().unwrap().device().image().to_vec();
        Self::of(Fs::open(FaultDevice::from_image(image), Default::default()).unwrap(), boot)
    }

    fn clock(&self) -> Clock {
        let wall = EPOCH + (self.now / SECOND) as i64;
        Clock {
            time: TimeKind::Unknown.into(),
            monotonic: self.now,
            wall: WallClock::Confirmed(wall),
            stamp: Stamp { boot: self.boot, monotonic: self.now, wall: Some(wall) },
        }
    }

    fn open(&mut self, rights: Rights) -> usize {
        self.service.open(0x1_0000 | u64::from(rights.0), proto::VERSION, self.now).map(|opened| opened.slot).unwrap()
    }

    fn call(&mut self, slot: usize, label: u32, words: [u64; 4], input: &[u8]) -> (u32, [u64; 4], Vec<u8>) {
        self.now += SECOND;
        self.buffer.fill(0xee);
        self.buffer[..input.len()].copy_from_slice(input);
        let clock = self.clock();
        let reply = self.service.request(slot, label, words, &mut self.buffer, &clock);
        (reply.status, reply.words, self.buffer[..reply.out].to_vec())
    }

    /// `WRITER`: (sequence, flags, pool, boot, wall).
    fn writer(&mut self, slot: usize) -> (u64, u64, [u8; 16], [u8; 16], i64) {
        let (status, words, out) = self.call(slot, op::WRITER, [ROOT_HANDLE, 0, 0, 0], &[]);
        assert_eq!(status, status::OK);
        assert_eq!(out.len(), proto::WRITER_BYTES);
        (words[0], words[1], out[..16].try_into().unwrap(), out[16..32].try_into().unwrap(), i64::from_le_bytes(out[32..40].try_into().unwrap()))
    }

    fn change(&mut self, slot: usize, name: &str) {
        let (status, ..) = self.call(slot, op::CREATE | proto::DURABLE, [ROOT_HANDLE, 0, name.len() as u64, kind::FILE], name.as_bytes());
        assert_eq!(status, status::OK);
    }
}

const A: [u8; 16] = [0xa; 16];
const B: [u8; 16] = [0xb; 16];

#[test]
fn a_pool_written_by_another_start_says_so_and_nothing_is_written_to_ask() {
    let mut first = Start::format(A);
    let s = first.open(Rights::ALL);
    first.change(s, "mine");
    let mut second = first.opened_by(B);
    let s = second.open(Rights::ALL);
    let writes = second.service.fs().unwrap().device().counts.writes;
    let (sequence, flags, pool, boot, wall) = second.writer(s);
    assert_eq!(pool, POOL);
    assert_eq!(boot, A, "the writer of the newest root");
    assert!(sequence > 0 && wall > EPOCH);
    assert_eq!(flags & (writer::THIS_START | writer::WRITTEN_HERE | writer::ROLLED_BACK | writer::READ_ONLY), 0, "another start wrote it, and this opening has not");
    // Asked again, and after a read: the same, and not a block written.
    let (again, ..) = second.writer(s);
    assert_eq!(again, sequence);
    assert_eq!(second.service.fs().unwrap().device().counts.writes, writes, "WRITER wrote");
}

#[test]
fn the_same_start_is_known_again_and_a_write_makes_the_newest_root_this_openings() {
    let mut first = Start::format(A);
    let s = first.open(Rights::ALL);
    first.change(s, "mine");
    // Opened again within the same start (a stick pulled and plugged in again): the writer is this start, this opening has written nothing.
    let mut again = first.opened_by(A);
    let s = again.open(Rights::ALL);
    let (before, flags, _, boot, _) = again.writer(s);
    assert_eq!((flags & writer::THIS_START, flags & writer::WRITTEN_HERE, boot), (writer::THIS_START, 0, A));
    // The all-zero boot identifier is nobody's start.
    let mut nobody = first.opened_by([0; 16]);
    let s = nobody.open(Rights::ALL);
    assert_eq!(nobody.writer(s).1 & writer::THIS_START, 0);
    // Another start writes: its root is the newest from then on, and it says so.
    let mut other = first.opened_by(B);
    let s = other.open(Rights::ALL);
    assert_eq!(other.writer(s).1 & writer::WRITTEN_HERE, 0);
    other.change(s, "theirs");
    let (after, flags, _, boot, _) = other.writer(s);
    assert_eq!(flags & (writer::THIS_START | writer::WRITTEN_HERE), writer::THIS_START | writer::WRITTEN_HERE);
    assert_eq!(boot, B);
    assert!(after > before);
    // A plug-in of what the other start left: newer, and not this start's.
    let mut later = other.opened_by(A);
    let s = later.open(Rights::ALL);
    let (seen, flags, _, boot, _) = later.writer(s);
    assert_eq!((seen, boot, flags & writer::THIS_START), (after, B, 0));
}

#[test]
fn an_older_copy_of_the_medium_says_an_older_sequence() {
    let mut first = Start::format(A);
    let s = first.open(Rights::ALL);
    first.change(s, "one");
    let mut clone = first.opened_by(A);
    let cs = clone.open(Rights::ALL);
    let (old, ..) = clone.writer(cs);
    first.change(s, "two");
    let mut now = first.opened_by(A);
    let ns = now.open(Rights::ALL);
    let (new, ..) = now.writer(ns);
    assert!(old < new, "a copy from before the second change is older: {old} and {new}");
}

#[test]
fn only_the_root_folder_with_history_may_ask() {
    let mut start = Start::format(A);
    let plain = start.open(Rights::ALL.without(Rights::HISTORY));
    assert_eq!(start.call(plain, op::WRITER, [ROOT_HANDLE, 0, 0, 0], &[]).0, status::DENIED);
    let admin = start.open(Rights::ALL);
    let (made, ..) = start.call(admin, op::CREATE | proto::DURABLE, [ROOT_HANDLE, 0, 3, kind::DIR], b"sub");
    assert_eq!(made, status::OK);
    let sub = start.call(admin, op::LOOKUP, [ROOT_HANDLE, 0, 3, 0], b"sub").1[0];
    assert_eq!(start.call(admin, op::WRITER, [sub, 0, 0, 0], &[]).0, status::DENIED, "a folder below the root");
}
