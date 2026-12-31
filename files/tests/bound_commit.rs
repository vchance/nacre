//! Giving up history on the service's heap (`budget/`) with much else held:
//! the drive's free space in very many pieces, the map of them badly thinned,
//! every session's transactions holding as much as they may, and, with them
//! open, a commit of nearly as many runs as the service gives up being given
//! up. 4 MiB of the heap are never used. Transactions only: the mappings and
//! the conflict log are empty.
//!
//! No test harness.

mod budget;

use budget::{SPARE, said};
use nacre_files::open::GIVE_UP_RUNS;
use nacre_files::proto::{BUFFER, DURABLE, ROOT_HANDLE, SESSIONS, TXN_SHARE, TXN_SHARED, TXNS, kind, op, status};
use nacre_files::service::{Clock, Config};
use nacre_fs::{Durability, FormatOptions, Fs, Retention, Stamp, WallClock};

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

fn main() {
    // Minutes on a drive of gigabytes: with the daily run, not a pull request's.
    if std::env::var("NACRE_SHORT").is_ok_and(|short| short == "1") {
        println!("bound_commit: left to the daily run");
        return;
    }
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
    // Every session's transactions, filled to just under what they may hold:
    // one write more would abort one, and then it would hold nothing.
    let data = vec![9; BUFFER];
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
    let gone = |rig: &mut budget::Rig| !rig.service.fs().unwrap().commits().unwrap().iter().any(|c| c.sequence == held);
    assert!(!gone(&mut rig), "the commit was given up early");
    println!("{} runs as the commit is given up", rig.service.fs().unwrap().free_pieces());
    assert!(rig.service.fs().unwrap().free_pieces() >= RUNS * 98 / 100);
    for _ in 0..200 {
        rig.now += 61_000_000_000;
        // Not earlier than any commit's stamp, or nothing is dropped by age.
        let wall = NOW + (rig.now / 1_000_000_000) as i64;
        let clock = Clock { monotonic: rig.now, wall: WallClock::Confirmed(wall), stamp: Stamp { boot: [7; 16], monotonic: rig.now, wall: Some(wall) } };
        rig.service.tick(&clock);
        if gone(&mut rig) {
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
