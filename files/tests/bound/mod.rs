//! Giving up history on the service's heap (`budget/`) with much else held:
//! the drive's free space in very many pieces, the map of them badly thinned,
//! every session's transactions holding as much as they may, and, with them
//! open, a commit of nearly as many runs as the service gives up being given
//! up. 4 MiB of the heap are never used.

use crate::budget::{self, SPARE, said};
use nacre_files::open::GIVE_UP_RUNS;
use nacre_files::proto::{BUFFER, DURABLE, ROOT_HANDLE, SESSIONS, TXN_SHARE, TXN_SHARED, TXNS, kind, op, status};
use nacre_files::service::{Clock, Config};
use nacre_fs::{CHANGED_LIMIT, DIRTY_LIMIT, Durability, FormatOptions, Fs, Retention, Stamp, WallClock};

/// The free and waiting runs of the drive as the commit is given up: a level
/// the test sets, for nothing bounds their number.
const RUNS: u64 = 600_000;
/// Free runs of one block and of two made at the start, mixed all through the
/// map. Half of the second are filled again through the service, which leaves
/// about [`RUNS`] and the map's slices partly empty.
const ONES: u64 = RUNS * 5 / 8;
const TWOS: u64 = RUNS / 2;
/// Data one transaction is given at most, under `proto::TXN_BYTES`.
const PER_TXN: u64 = (2 << 20) - (128 << 10);
/// Room left below a bound on what transactions hold, for one more request.
const MARGIN: u64 = 96 << 10;
/// Runs the commit given up alone holds, a little under the bound.
const HELD: u64 = GIVE_UP_RUNS - 500;
/// The service's time, and the pool's: long enough after for every old commit
/// to be given up by age.
const NOW: i64 = 1_800_000_000;
const MADE: i64 = NOW - 500 * 86_400;

/// The conflict log, with names as long as they may be from every grant, and
/// every session's mappings, filled with what is not written back.
fn log_and_mappings(rig: &mut budget::Rig) {
    let folders: Vec<u64> = (0..SESSIONS).map(|s| rig.create(s, ROOT_HANDLE, 0, &format!("folder{s}"), kind::DIR)).collect();
    for n in 0..1500 {
        for s in 0..SESSIONS {
            let file = rig.create(s, folders[s], 0, &format!("{n:0>240}"), kind::FILE);
            rig.ok(s, op::RELEASE, [file, 0, 0, 0], &[]);
        }
    }
    said("long names");
    for s in 0..SESSIONS {
        let file = rig.create(s, ROOT_HANDLE, 0, &format!("mapped{s}"), kind::FILE);
        rig.ok(s, op::TRUNCATE, [file, 0, 1 << 20, 0], &[]);
        let map = rig.ok(s, op::MAP, [file, 1, 0, 1 << 20], &[])[0];
        for at in (0..1 << 20).step_by(128 << 10) {
            let (status, _) = rig.call(s, op::MAP_STORE, [map, 0, at, 1], b"x");
            assert!(status == status::OK || status == status::FULL, "{status}");
        }
    }
    said("mappings");
}

fn settle(fs: &mut Fs<budget::Drive>) {
    let mut n = 0;
    while n < 4 || (n < 64 && fs.info().waiting_blocks > 1000) {
        let (mut txn, root) = (fs.begin(), fs.root());
        fs.create_file(&mut txn, &root, &format!("s{}.{n}", fs.head())).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        n += 1;
    }
}

fn create(fs: &mut Fs<budget::Drive>, name: &str, shift: u8) -> nacre_fs::Handle {
    let root = fs.root();
    let mut txn = fs.begin();
    let file = fs.create_file_with(&mut txn, &root, name, shift).unwrap();
    fs.commit(txn, Durability::Atomic).unwrap();
    file
}

/// Writes chunk `n * step` of `file`, for `n` in `part`.
fn write(fs: &mut Fs<budget::Drive>, (file, shift): (&nacre_fs::Handle, u8), step: u64, part: core::ops::Range<u64>) {
    let chunk = vec![0; 1 << shift];
    let mut txn = fs.begin();
    for n in part {
        fs.write(&mut txn, file, (n * step) << shift, &chunk).unwrap();
    }
    fs.commit(txn, Durability::Atomic).unwrap();
}

/// Files with every second chunk written again, which leaves a hole of a chunk
/// each. A few chunks of one, then of the next, each written down before the
/// other's: their holes lie mixed in the map.
fn pieces(fs: &mut Fs<budget::Drive>, files: &[(&str, u8, u64)]) {
    const BATCHES: u64 = 2048;
    let handles: Vec<_> = files.iter().map(|&(name, shift, runs)| (create(fs, name, shift), shift, runs)).collect();
    for step in [1, 2] {
        for batch in 0..BATCHES {
            for (file, shift, runs) in &handles {
                let count = 2 * runs / step;
                let each = count.div_ceil(BATCHES);
                write(fs, (file, *shift), step, (batch * each).min(count)..((batch + 1) * each).min(count));
                fs.checkpoint().unwrap();
            }
        }
    }
}

fn drop_all_but_head(fs: &mut Fs<budget::Drive>) {
    for commit in fs.commits().unwrap() {
        if commit.sequence != fs.head() {
            fs.drop_commit(commit.sequence).unwrap();
        }
    }
    settle(fs);
}

/// `full`: the conflict log, every session's mappings and content not yet
/// written are filled too.
pub fn run(full: bool) {
    let drive = budget::drive(ONES * 4 + TWOS * 7 + HELD * 5 + 200_000, *b"file bound pool!");
    let options = FormatOptions { pool: *b"file bound pool!", retention: Retention::DEFAULT, ..FormatOptions::default() };
    let mut fs = Fs::format(drive, options).unwrap();
    fs.set_time(Stamp { boot: [7; 16], monotonic: 1, wall: Some(MADE) });
    pieces(&mut fs, &[("ones", 12, ONES), ("twos", 13, TWOS)]);
    drop_all_but_head(&mut fs);
    // Every block of it is a run of its own, lying in the others' holes.
    pieces(&mut fs, &[("held", 12, HELD / 2)]);
    drop_all_but_head(&mut fs);
    drop_all_but_head(&mut fs);
    let held = fs.head();
    let (mut txn, root) = (fs.begin(), fs.root());
    fs.remove(&mut txn, &root, "held").unwrap();
    fs.commit(txn, Durability::Durable).unwrap();
    drop(fs);

    // Nothing ages while the test fills: the commit stays until the time is
    // vouched for.
    let config = Config { txn_age: u64::MAX / 2, ..Config::F3 };
    let mut rig = budget::start_with(drive, config);
    rig.unconfirmed = true;
    rig.now = 100_000_000_000;
    said("opened");
    println!("{} runs at the opening", rig.service.fs().unwrap().free_pieces());
    // Chunks of two blocks go to the holes of two, all through the map, and
    // leave its slices partly empty: the worst case for what a run costs.
    let file = rig.create(0, ROOT_HANDLE, 0, "thin", kind::FILE | 13 << 16);
    let data = vec![0; BUFFER];
    let mut at = 0;
    while at < TWOS / 2 * 8192 {
        rig.now += 100_000_000;
        let (st, _) = rig.call(0, op::WRITE, [file, 0, at, BUFFER as u64], &data);
        if st == status::LATER {
            rig.now += 3_000_000_000;
        } else {
            assert_eq!(st, status::OK, "at {at}");
            at += BUFFER as u64;
            if at % (4 << 20) == 0 {
                let fs = rig.service.fs().unwrap();
                println!("at {} MiB: {} runs, held kept {}", at >> 20, fs.free_pieces(), fs.commits().unwrap().iter().any(|c| c.sequence == held));
                said("thinning");
            }
        }
    }
    rig.ok(0, op::RELEASE, [file, 0, 0, 0], &[]);
    println!("{} runs after thinning", rig.service.fs().unwrap().free_pieces());
    said("thinned");
    if full {
        log_and_mappings(&mut rig);
    }
    let data = vec![9; BUFFER];
    let changed = |rig: &mut budget::Rig| rig.service.fs().unwrap().changed_held();
    let (mut file, mut passed, mut written) = (0, 0, 0);
    if full {
        // The pool holds so much content not written back, and so much of
        // changed nodes, and past either writes a checkpoint, which takes both
        // off the heap. How near the steps before came to that is chance: from
        // a checkpoint on, both are filled to just under what they may be. The
        // nodes now: with transactions open the conflict log has no room for
        // so many names. The content once those hold what they may.
        file = rig.create(0, ROOT_HANDLE, 0, "unwritten", kind::FILE);
        println!("changed nodes before: {} KiB", changed(&mut rig) >> 10);
        // A retention pass now, which gives nothing up without a known time, and
        // this checkpoint shortly before the next: so that one comes due while
        // no checkpoint is, and with both still on the heap.
        rig.now += Config::F3.retention_every;
        rig.ok(0, op::STAT, [file, 0, 0, 0], &[]);
        passed = rig.now;
        rig.now += Config::F3.retention_every - Config::F3.checkpoint_every / 2;
        rig.ok(0, op::WRITE | DURABLE, [file, 0, 0, 4096], &data[..4096]);
        written = rig.now;
        assert!(changed(&mut rig) < CHANGED_LIMIT / 4, "no checkpoint was made");
        let mut more = 0;
        while changed(&mut rig) + (128 << 10) < CHANGED_LIMIT {
            // By all in turn: where one has its share of the conflict log and no
            // transaction is open, the whole log is emptied.
            let slot = more % SESSIONS;
            let made = rig.create(slot, ROOT_HANDLE, 0, &format!("{more:0>240}"), kind::FILE);
            rig.ok(slot, op::RELEASE, [made, 0, 0, 0], &[]);
            more += 1;
            assert!(more < 20_000, "changed nodes stay at {} KiB", changed(&mut rig) >> 10);
        }
        println!("changed nodes: {} KiB of {}, {more} files", changed(&mut rig) >> 10, CHANGED_LIMIT >> 10);
        said("changed nodes");
    }
    // Every session's transactions, filled to just under what they may hold:
    // one write more would abort one, and then it would hold nothing.
    let mut bytes = 0;
    for slot in 0..SESSIONS {
        for n in 0..TXNS {
            let over: u64 = (0..SESSIONS).filter(|&s| s != slot).map(|s| rig.service.transactions_hold(s).saturating_sub(TXN_SHARE)).sum();
            let most = TXN_SHARE + TXN_SHARED.saturating_sub(over);
            if rig.service.transactions_hold(slot) + MARGIN > most {
                break;
            }
            let txn = rig.ok(slot, op::BEGIN, [0; 4], &[])[0];
            let name = format!("c{slot}.{n}");
            let file = rig.create(slot, ROOT_HANDLE, txn, &name, kind::FILE | 12 << 16);
            let mut at = 0;
            while at < PER_TXN && rig.service.transactions_hold(slot) + MARGIN <= most {
                rig.ok(slot, op::WRITE, [file, txn, at, BUFFER as u64], &data);
                at += BUFFER as u64;
            }
            bytes += at;
        }
    }
    let hold = |rig: &budget::Rig| (0..SESSIONS).map(|s| rig.service.transactions_hold(s)).sum::<u64>();
    println!("clients hold {} KiB of data in transactions, {} KiB of heap", bytes >> 10, hold(&rig) >> 10);
    said("clients hold");
    assert!(hold(&rig) >= 8 << 20);
    if full {
        // Content not written back, outside any transaction.
        let unwritten = |rig: &mut budget::Rig| rig.service.fs().unwrap().dirty_held();
        let mut at = 0;
        loop {
            let before = unwritten(&mut rig);
            rig.ok(0, op::WRITE, [file, 0, at, BUFFER as u64], &data);
            at += BUFFER as u64;
            let after = unwritten(&mut rig);
            assert!(after > before, "written out at {before} bytes of {DIRTY_LIMIT}");
            if after + (after - before) > DIRTY_LIMIT {
                break;
            }
        }
        println!("unwritten: {} bytes of {DIRTY_LIMIT}, {} buffers", unwritten(&mut rig), at / BUFFER as u64);
        println!("changed nodes: {} KiB of {}", changed(&mut rig) >> 10, CHANGED_LIMIT >> 10);
        said("unwritten content");
        assert!(changed(&mut rig) + (256 << 10) > CHANGED_LIMIT, "a checkpoint took the changed nodes");
        // Not a part has gone empty unseen: transactions, log, mappings and
        // this content together. Without the mappings it is under this.
        assert!(budget::live() >= 26 << 20, "{} KiB live", budget::live() >> 10);
    }
    let gone = |rig: &mut budget::Rig| !rig.service.fs().unwrap().commits().unwrap().iter().any(|c| c.sequence == held);
    assert!(!gone(&mut rig), "the commit was given up early");
    println!("{} runs as the commit is given up", rig.service.fs().unwrap().free_pieces());
    assert!(rig.service.fs().unwrap().free_pieces() >= RUNS * 98 / 100);
    for pass in 1..=200 {
        let now = passed + Config::F3.retention_every;
        if full && pass == 1 {
            assert!(rig.now < now && now < written + Config::F3.checkpoint_every, "a checkpoint is due before the pass");
            rig.now = now;
        } else {
            rig.now += 61_000_000_000;
        }
        // Not earlier than any commit's stamp, or nothing is dropped by age.
        let wall = NOW + (rig.now / 1_000_000_000) as i64;
        let clock = Clock { time: Default::default(), monotonic: rig.now, wall: WallClock::Confirmed(wall), stamp: Stamp { boot: [7; 16], monotonic: rig.now, wall: Some(wall) } };
        rig.service.tick(&clock);
        if gone(&mut rig) {
            println!("given up in pass {pass}");
            // With all the rest still held, or that would be another peak.
            assert!(!full || pass == 1, "not in the pass that found everything full");
            break;
        }
    }
    said("given up");
    assert!(hold(&rig) >= 8 << 20, "the transactions ended");
    println!("{} runs after it", rig.service.fs().unwrap().free_pieces());
    let fs = rig.service.fs().unwrap();
    println!("held {held}; kept as too large {}; commits {:?}", fs.take_kept_commits(), fs.commits().unwrap().iter().map(|c| c.sequence).rev().take(8).collect::<Vec<_>>());
    assert!(gone(&mut rig), "the commit is kept");
    assert_eq!(rig.service.fs().unwrap().take_kept_commits(), 0);
    rig.now += 61_000_000_000;
    let last = rig.create(0, ROOT_HANDLE, 0, "after", kind::FILE);
    rig.ok(0, op::WRITE | DURABLE, [last, 0, 0, 4096], &[1; 4096]);
    said("served");
    let (ever, heap) = budget::ever();
    assert!(ever + SPARE.max(4 << 20) <= heap, "{} KiB of heap were used, of {} KiB", ever >> 10, heap >> 10);
}
