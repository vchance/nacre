//! The most the service says it carries, at once, on its heap (`budget/`):
//! the drive's free space in nearly as many pieces as it takes more small
//! chunks at, the map of them badly thinned, every session holding as much as
//! it may, and a commit of nearly as many runs as the service gives up being
//! given up.
//!
//! No test harness.

mod budget;

use budget::{SPARE, said};
use nacre_files::open::{GIVE_UP_RUNS, MOST_PIECES};
use nacre_files::proto::{BUFFER, DURABLE, ROOT_HANDLE, SESSIONS, kind, op, status};
use nacre_files::service::Clock;
use nacre_fs::{Durability, FormatOptions, Fs, Retention, Stamp, WallClock};

/// Free runs the drive has whatever else: of one block and of two, mixed all
/// through the map.
const ONES: u64 = MOST_PIECES[1] * 2 / 5;
const TWOS: u64 = MOST_PIECES[1] * 3 / 5 - 2 * GIVE_UP_RUNS;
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

    let mut rig = budget::start(drive);
    rig.now = 100_000_000_000;
    said("opened");
    println!("{} runs at the opening", rig.service.fs().unwrap().free_pieces());
    assert!(rig.service.fs().unwrap().free_pieces() > MOST_PIECES[1] - 3 * GIVE_UP_RUNS);
    // Chunks of two blocks go to the holes of two, all through the map, and
    // leave its slices partly empty: the worst case for what a run costs.
    let file = rig.create(0, ROOT_HANDLE, 0, "thin", kind::FILE | 13 << 16);
    let data = vec![0; BUFFER];
    let mut at = 0;
    while at < TWOS * 6 / 10 * 8192 {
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
    // Each session holds two transactions as full as they may be.
    let data = vec![9; BUFFER];
    let mut bytes = 0;
    for slot in 0..SESSIONS {
        for n in 0..2 {
            let txn = rig.ok(slot, op::BEGIN, [0; 4], &[])[0];
            let name = format!("c{slot}.{n}");
            let file = rig.create(slot, ROOT_HANDLE, txn, &name, kind::FILE | 12 << 16);
            let mut at = 0;
            while rig.call(slot, op::WRITE, [file, txn, at, BUFFER as u64], &data).0 == status::OK {
                at += BUFFER as u64;
            }
            bytes += at;
        }
    }
    println!("clients hold {} KiB of data in transactions", bytes >> 10);
    said("clients hold");
    let gone = |rig: &mut budget::Rig| !rig.service.fs().unwrap().commits().unwrap().iter().any(|c| c.sequence == held);
    for _ in 0..200 {
        rig.now += 61_000_000_000;
        let clock = Clock { monotonic: rig.now, wall: WallClock::Confirmed(NOW), stamp: Stamp { boot: [7; 16], monotonic: rig.now, wall: Some(NOW) } };
        rig.service.tick(&clock);
        if gone(&mut rig) {
            break;
        }
    }
    said("given up");
    let fs = rig.service.fs().unwrap();
    println!("held {held}; kept as too large {}; commits {:?}", fs.take_kept_commits(), fs.commits().unwrap().iter().map(|c| c.sequence).rev().take(8).collect::<Vec<_>>());
    assert!(gone(&mut rig), "the commit is kept");
    assert_eq!(rig.service.fs().unwrap().take_kept_commits(), 0);
    rig.now += 61_000_000_000;
    let last = rig.create(0, ROOT_HANDLE, 0, "after", kind::FILE);
    rig.ok(0, op::WRITE | DURABLE, [last, 0, 0, 4096], &[1; 4096]);
    said("served");
    let (ever, heap) = budget::ever();
    // At the guard's level 4 MiB stay free.
    assert!(ever + SPARE.max(4 << 20) <= heap, "{} KiB of heap were used, of {} KiB", ever >> 10, heap >> 10);
}
