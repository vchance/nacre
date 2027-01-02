//! Power cuts (`docs/filesystem-format.md` 11, oracle 2).
//!
//! A scenario runs on a device that logs every request, with the reference
//! model beside it; the model is saved at every acknowledged checkpoint with
//! the length of the log at that moment. Then, for EVERY prefix of the log,
//! the disks a power cut could have left are built: the writes no flush
//! covered all kept, all lost, each one lost alone, each one kept alone,
//! every subset when they are few, random subsets when they are many, and
//! the write in flight torn at sector boundaries from either end or turned
//! partly to noise. Every such disk must
//!
//! 1. open,
//! 2. pass the checker,
//! 3. hold exactly the model's state at the last acknowledged checkpoint or
//!    at the one that was being made: the head, every kept commit and the
//!    pins. Nothing acknowledged is missing, and nothing is half there,
//! 4. take further writes: a sample is written to, checked and reopened,
//!    and a sample of those is cut again while that write runs.
//!
//! The default depth keeps `cargo host-test` short. `NACRE_FS_CRASH=full`
//! removes the bounds; `the_long_run` (ignored) adds random scenarios.

mod common;

use std::collections::BTreeSet;

use common::world::{End, Probe, Step, World, step};
use common::{options, pattern, same, sound, stamp};
use nacre_fs::device::{BLOCK, BatchOrder, Event, Fate, SECTOR, crash_image, unflushed};
use nacre_fs::model::{Model, Op};
use nacre_fs::*;
use proptest::strategy::{Strategy, ValueTree};
use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};

/// How far to go.
#[derive(Clone, Copy)]
struct Depth {
    /// Every subset of the pending writes when there are at most this many.
    subsets: usize,
    /// Otherwise: at most this many "lost alone" and "kept alone" each.
    singles: usize,
    /// And this many random fates.
    random: u64,
    /// A torn write is tried at every sector boundary when it has at most
    /// this many sectors, and at this many boundaries otherwise.
    tears: usize,
    /// One recovered disk in this many is written to again; 0 for none.
    again: u64,
    /// One of those in this many is cut again during that write.
    twice: u64,
}

impl Depth {
    const QUICK: Depth = Depth {
        subsets: 3,
        singles: 2,
        random: 2,
        tears: 3,
        again: 67,
        twice: 4,
    };
    const FULL: Depth = Depth {
        subsets: 10,
        singles: usize::MAX,
        random: 32,
        tears: usize::MAX,
        again: 7,
        twice: 11,
    };
    /// For the second cut: prefixes, with everything pending kept or lost.
    const INNER: Depth = Depth {
        subsets: 0,
        singles: 0,
        random: 1,
        tears: 0,
        again: 0,
        twice: 0,
    };

    fn chosen() -> Depth {
        match std::env::var("NACRE_FS_CRASH").as_deref() {
            Ok("full") => Depth::FULL,
            _ => Depth::QUICK,
        }
    }
}

#[derive(Default, Debug)]
struct Stats {
    scenarios: u64,
    /// Prefixes of a log: moments the power was cut.
    points: u64,
    /// Disks built, opened, checked and compared.
    images: u64,
    /// Of those, how many held the checkpoint that was in the making.
    newer: u64,
    /// Disks written to again after recovery.
    again: u64,
    /// Disks of the second cut.
    twice: u64,
    /// The most writes one cut had to decide about.
    widest: usize,
}

/// A scenario that ran: what the device held before, what it was asked, and
/// the model at each acknowledged checkpoint.
struct Run {
    name: String,
    base: Vec<u8>,
    log: Vec<Event>,
    snapshots: Vec<(usize, Model)>,
    /// A state that may be on the disk until the run's first state after it:
    /// the one read from a root the medium did not have.
    read: Option<Model>,
}

fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// What happens to the writes no flush covered.
#[derive(Clone, Copy, Debug)]
enum Pending {
    Kept,
    Lost,
    LostAlone(usize),
    KeptAlone(usize),
    /// Bit `j` set: the `j`th pending write arrived.
    Subset(u64),
    /// Each kept, lost or torn by the seed.
    Random(u64),
}

#[derive(Clone, Copy, Debug)]
struct Cut {
    pending: Pending,
    flight: Fate,
}

fn sectors(event: Option<&Event>) -> usize {
    match event {
        Some(Event::Write { data, .. }) => data.len() / SECTOR,
        _ => 0,
    }
}

/// The cuts to try at one point.
fn cuts(window: &[Event], upto: usize, depth: &Depth, salt: u64) -> Vec<Cut> {
    let pending = unflushed(window, upto);
    let n = pending.len();
    let flight = sectors(window.get(upto));
    let mut out = vec![Cut { pending: Pending::Kept, flight: Fate::Lost }];
    if n > 0 {
        out.push(Cut { pending: Pending::Lost, flight: Fate::Lost });
    }
    if 0 < n && n <= depth.subsets {
        for mask in 1..(1u64 << n) - 1 {
            out.push(Cut { pending: Pending::Subset(mask), flight: Fate::Lost });
        }
    } else if n > 1 {
        let stride = n.div_ceil(depth.singles.max(1)).max(1);
        if depth.singles > 0 {
            for j in (0..n).step_by(stride) {
                out.push(Cut { pending: Pending::LostAlone(j), flight: Fate::Lost });
                out.push(Cut { pending: Pending::KeptAlone(n - 1 - j), flight: Fate::Lost });
            }
        }
    }
    if n > depth.subsets {
        for seed in 0..depth.random {
            out.push(Cut { pending: Pending::Random(mix(salt ^ seed)), flight: Fate::Lost });
        }
    }
    if flight > 0 {
        // The write in flight arrived and those before it did not.
        if n > 0 {
            out.push(Cut { pending: Pending::Lost, flight: Fate::Kept });
        }
        let tears: Vec<usize> = if flight - 1 <= depth.tears {
            (1..flight).collect()
        } else {
            (0..depth.tears).map(|i| 1 + (mix(salt ^ i as u64) as usize) % (flight - 1)).collect()
        };
        for count in tears {
            out.push(Cut { pending: Pending::Kept, flight: Fate::Prefix(count) });
            out.push(Cut { pending: Pending::Kept, flight: Fate::Suffix(count) });
        }
        for seed in 0..depth.random.max(1) {
            let seed = mix(salt ^ seed ^ 0xfeed);
            out.push(Cut { pending: Pending::Kept, flight: Fate::Mixed(seed) });
            if n > 0 {
                out.push(Cut { pending: Pending::Random(seed), flight: Fate::Mixed(seed) });
            }
        }
    }
    out
}

fn image_of(stable: &[u8], window: &[Event], upto: usize, cut: Cut) -> Vec<u8> {
    let pending = unflushed(window, upto);
    crash_image(stable, window, upto, &mut |at| {
        if at == upto {
            return cut.flight;
        }
        let j = pending.binary_search(&at).unwrap();
        let kept = |yes: bool| if yes { Fate::Kept } else { Fate::Lost };
        match cut.pending {
            Pending::Kept => Fate::Kept,
            Pending::Lost => Fate::Lost,
            Pending::LostAlone(one) => kept(j != one),
            Pending::KeptAlone(one) => kept(j == one),
            Pending::Subset(mask) => kept(mask >> j & 1 == 1),
            Pending::Random(seed) => {
                let roll = mix(seed ^ (j as u64) << 20);
                match roll % 8 {
                    0..=2 => Fate::Kept,
                    3..=5 => Fate::Lost,
                    6 => Fate::Prefix(1 + (roll >> 8) as usize % sectors(window.get(at)).max(2)),
                    _ => Fate::Mixed(roll),
                }
            }
        }
    })
}

/// Opens a disk a cut left and says which of `allowed` it holds.
fn recovered(image: Vec<u8>, allowed: &[&Model]) -> Result<(Fs<MemDevice>, usize), String> {
    let mut fs = Fs::open(MemDevice::from_image(image), OpenOptions::default()).map_err(|e| format!("does not open: {e:?}"))?;
    sound(&mut fs)?;
    let mut said = Vec::new();
    for (which, model) in allowed.iter().enumerate().rev() {
        let mut model = (*model).clone();
        model.crash();
        match same(&mut fs, &model) {
            Ok(()) => return Ok((fs, which)),
            Err(why) => said.push(why),
        }
    }
    Err(format!("holds none of the {} allowed states: {said:?}", allowed.len()))
}

/// What is done to a recovered disk to see that it still takes writes.
fn afterwards(model: &Model) -> Vec<Step> {
    let mut ops = vec![
        Op::CreateFile { dir: String::new(), name: "after".into(), shift: 12 },
        Op::Write { path: "after".into(), offset: 0, data: pattern(7, 9000) },
    ];
    // And change something that was there.
    if let Some((path, _)) = model.tree().iter().find(|(_, e)| e.facts.kind == Kind::File) {
        ops.push(Op::Write { path: path.clone(), offset: 10, data: pattern(8, 3000) });
    }
    vec![
        Step::Txn(ops, End::Durable),
        Step::Txn(vec![Op::Remove { dir: String::new(), name: "after".into() }], End::Atomic),
        Step::Checkpoint,
    ]
}

thread_local!(
    /// The `DIRTY_LIMIT` of the scenarios of this test.
    static DIRTY: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) }
);

/// Content is written ahead of the checkpoint once it passes a limit that no
/// scenario reaches: here the limit is nothing, so that each commit writes,
/// and a few files, also across reopenings.
#[test]
fn content_written_ahead_of_the_checkpoint() {
    let mut reopened = everyday();
    reopened.push(Step::Reopen(false));
    reopened.extend(everyday());
    let limits: &[u64] = if common::short() { &[0] } else { &[0, 20_000, 150_000] };
    for &limit in limits {
        DIRTY.set(Some(limit));
        let mut stats = Stats::default();
        scenario(&format!("ahead of {limit}: everyday"), 512, &everyday(), &Depth::chosen(), &mut stats);
        scenario(&format!("ahead of {limit}: history"), 512, &history(), &Depth::chosen(), &mut stats);
        scenario(&format!("ahead of {limit}: reopened"), 1024, &reopened, &Depth::chosen(), &mut stats);
        println!("{stats:?}");
    }
}

/// Runs `steps` on a logging device that holds `image`, whose state is
/// `model`.
fn continued(name: String, image: Vec<u8>, fua: bool, model: &Model, steps: &[Step]) -> Result<Run, String> {
    continued_in(name, image, fua, BatchOrder::InOrder, model, steps)
}

/// As `continued`, on a device whose batches complete in `order`.
fn continued_in(name: String, image: Vec<u8>, fua: bool, order: BatchOrder, model: &Model, steps: &[Step]) -> Result<Run, String> {
    let device = FaultDevice::from_image(image).with_fua(fua).with_batch_order(order);
    let base = device.base().to_vec();
    let fs = Fs::open(device, OpenOptions::default()).map_err(|e| format!("{name}: open: {e:?}"))?;
    // The disk's numbering, which may be behind the model's where a root that
    // changed nothing was cut off: the content is the same.
    let sequence = fs.info().sequence;
    let mut world = World::new(fs);
    world.dirty_limit = DIRTY.get();
    if let Some(limit) = world.dirty_limit {
        world.fs().set_dirty_limit(limit);
    }
    let mut model = model.clone();
    model.crash();
    model.seq = sequence;
    world.model = model.clone();
    world.durable = model.clone();
    world.snapshots = vec![(world.fs().device().mark(), model)];
    for step in steps.iter().chain([&Step::Checkpoint]) {
        world.run(step).map_err(|e| format!("{name}: {step:?}: {e}"))?;
    }
    if world.reclaimed {
        return Err(format!("{name}: the device is too small for the scenario"));
    }
    let snapshots = std::mem::take(&mut world.snapshots);
    let mut fs = world.into_fs();
    sound(&mut fs).map_err(|e| format!("{name}: at the end: {e}"))?;
    let device = fs.into_device();
    if device.overlaps != 0 {
        return Err(format!("{name}: {} blocks were written twice between flushes", device.overlaps));
    }
    Ok(Run {
        name,
        base,
        log: device.log().to_vec(),
        snapshots,
        read: None,
    })
}

/// Cuts the power at every point of `run`.
fn explore(run: &Run, depth: &Depth, fua: bool, stats: &mut Stats) -> Result<(), String> {
    let inner = depth.again == 0;
    let mut stable = run.base.clone();
    let mut start = 0;
    let mut counter = 0u64;
    for upto in 0..=run.log.len() {
        let window = &run.log[start..];
        let rel = upto - start;
        let last = run.snapshots.iter().rposition(|(mark, _)| *mark <= upto).expect("a state before the first request");
        let mut allowed: Vec<&Model> = run.snapshots[last..].iter().take(2).map(|(_, model)| model).collect();
        if last == 0 {
            allowed.extend(&run.read);
        }
        let pending = unflushed(window, rel).len();
        stats.widest = stats.widest.max(pending);
        if inner {
            stats.twice += 0;
        } else {
            stats.points += 1;
        }
        for cut in cuts(window, rel, depth, mix(upto as u64)) {
            let image = image_of(&stable, window, rel, cut);
            let context = |why: String| format!("{}: cut before request {upto} of {} ({pending} pending) {cut:?}: {why}", run.name, run.log.len());
            let (fs, which) = recovered(image, &allowed).map_err(context)?;
            if inner {
                stats.twice += 1;
            } else {
                stats.images += 1;
                stats.newer += which as u64;
            }
            counter += 1;
            if depth.again != 0 && counter % depth.again == 0 {
                // The recovered disk takes writes, and survives a second cut
                // while it does.
                stats.again += 1;
                let image = fs.into_device().into_image();
                let name = format!("{} then {cut:?} before {upto}, then", run.name);
                let next = continued(name, image, fua, allowed[which], &afterwards(allowed[which])).map_err(context)?;
                let mut end = next.snapshots.last().unwrap().1.clone();
                end.crash();
                let mut last = Fs::open(MemDevice::from_image(crash_image(&next.base, &next.log, next.log.len(), &mut |_| Fate::Kept)), OpenOptions { read_only: true, ..OpenOptions::default() })
                    .map_err(|e| context(format!("after more writes: {e:?}")))?;
                same(&mut last, &end).map_err(context)?;
                sound(&mut last).map_err(context)?;
                if depth.twice != 0 && stats.again % depth.twice == 0 {
                    explore(&next, &Depth::INNER, fua, stats)?;
                }
            }
        }
        if run.log.get(upto) == Some(&Event::Flush) {
            stable = crash_image(&stable, window, rel, &mut |_| Fate::Kept);
            start = upto + 1;
        }
    }
    Ok(())
}

fn formatted(blocks: u64) -> Vec<u8> {
    Fs::format(MemDevice::new(blocks), options()).unwrap().into_device().into_image()
}

fn scenario(name: &str, blocks: u64, steps: &[Step], depth: &Depth, stats: &mut Stats) {
    scenario_in(name, blocks, steps, depth, stats, BatchOrder::InOrder);
}

fn scenario_in(name: &str, blocks: u64, steps: &[Step], depth: &Depth, stats: &mut Stats, order: BatchOrder) {
    for fua in [true, false] {
        let name = format!("{name} ({}, batches {order:?})", if fua { "FUA" } else { "no FUA" });
        let run = continued_in(name, formatted(blocks), fua, order, &Model::new(), steps).unwrap_or_else(|e| panic!("{e}"));
        explore(&run, depth, fua, stats).unwrap_or_else(|e| panic!("{e}"));
        stats.scenarios += 1;
    }
}

fn txn(ops: Vec<Op>) -> Step {
    Step::Txn(ops, End::Durable)
}

fn quiet(ops: Vec<Op>) -> Step {
    Step::Txn(ops, End::Atomic)
}

fn create(path: &str) -> Op {
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    Op::CreateFile { dir: dir.into(), name: name.into(), shift: 12 }
}

fn write(path: &str, offset: u64, seed: u64, length: usize) -> Op {
    Op::Write { path: path.into(), offset, data: pattern(seed, length) }
}

fn remove(path: &str) -> Op {
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    Op::Remove { dir: dir.into(), name: name.into() }
}

/// Every kind of change, each in a durable transaction of its own or riding
/// on a later checkpoint.
fn everyday() -> Vec<Step> {
    vec![
        txn(vec![create("small"), write("small", 0, 1, 300)]),
        txn(vec![Op::Mkdir { dir: String::new(), name: "d".into() }, create("d/chunked"), write("d/chunked", 0, 2, 40_000)]),
        // Inline to chunked, and a hole.
        txn(vec![write("small", 1000, 3, 5000), write("d/chunked", 100_000, 4, 5000)]),
        quiet(vec![Op::SetAttr { path: "small".into(), name: "user.tag".into(), value: Some(pattern(5, 3000)) }]),
        quiet(vec![Op::Link { file: "small".into(), dir: "d".into(), name: "alias".into() }]),
        Step::Checkpoint,
        // Overwrite in the middle of chunks; shrink; chunked to inline.
        txn(vec![write("d/chunked", 6000, 6, 10_000), Op::Truncate { path: "small".into(), size: 100 }]),
        txn(vec![Op::Rename { from: "d".into(), name: "chunked".into(), to: String::new(), to_name: "moved".into() }]),
        // Replace a file by renaming over it; its blocks go to the dead list.
        txn(vec![create("new"), write("new", 0, 7, 20_000), Op::Rename { from: String::new(), name: "new".into(), to: String::new(), to_name: "moved".into() }]),
        txn(vec![remove("d/alias"), remove("d")]),
        Step::Txn(vec![create("never"), write("never", 0, 8, 9000)], End::Abort),
        txn(vec![Op::Truncate { path: "moved".into(), size: 0 }, remove("small")]),
        Step::Checkpoint,
    ]
}

/// Pins and dropped commits: blocks pass through the dead list, the waiting
/// list and the free table and are written again.
fn history() -> Vec<Step> {
    let mut steps = vec![txn(vec![create("a"), write("a", 0, 1, 100_000), create("b"), write("b", 0, 2, 30_000)])];
    for round in 0..14u64 {
        steps.push(txn(vec![write("a", 0, 10 + round, 100_000)]));
        match round {
            1 => steps.push(Step::Pin(0, 1)),
            3 => steps.push(txn(vec![remove("b")])),
            5 => steps.push(Step::Unpin(0)),
            _ => {}
        }
        // Drop the oldest commit that is not pinned (a pinned one answers
        // PINNED and stays).
        steps.push(Step::Drop(0));
        steps.push(Step::Drop(1));
    }
    steps.push(Step::Checkpoint);
    steps
}

/// More checkpoints than the ring has slots.
fn around_the_ring() -> Vec<Step> {
    let mut steps = vec![txn(vec![create("counter")])];
    for round in 0..70u64 {
        steps.push(txn(vec![write("counter", 0, round, 24)]));
        if round % 3 == 0 {
            steps.push(Step::Drop(0));
        }
    }
    steps
}

/// A tree with interior nodes: hundreds of entries, removed again.
fn many_files() -> Vec<Step> {
    let mut steps = Vec::new();
    for batch in 0..6u64 {
        let mut ops = Vec::new();
        for i in 0..90 {
            let name = format!("f{batch}-{i}");
            ops.push(create(&name));
            ops.push(write(&name, 0, batch * 100 + i, 700));
        }
        steps.push(txn(ops));
    }
    steps.push(txn((0..90).map(|i| remove(&format!("f2-{i}"))).collect()));
    steps.push(Step::Drop(0));
    steps.push(txn((0..90).map(|i| remove(&format!("f4-{i}"))).collect()));
    steps
}

/// Marked files (`docs/filesystem-format.md` 6.1): one that keeps no
/// history is rewritten, removed and made again, so that its blocks are freed
/// under commits that still name them and are written again; one that is
/// never purged holds its commits against the drops.
fn marked() -> Vec<Step> {
    let flagged = |name: &str, flags| Op::CreateFlagged { dir: String::new(), name: name.into(), shift: 12, flags };
    let mut steps = vec![txn(vec![
        flagged("log", FileFlags::NO_HISTORY),
        write("log", 0, 1, 30_000),
        flagged("deed", FileFlags::NEVER_PURGE),
        write("deed", 0, 2, 9000),
        create("plain"),
        write("plain", 0, 3, 9000),
    ])];
    for round in 0..12u64 {
        steps.push(txn(vec![write("log", 0, 10 + round, 80_000), write("plain", 100, 30 + round, 6000)]));
        match round {
            1 => steps.push(txn(vec![write("deed", 0, 50, 9000)])),
            3 => steps.push(quiet(vec![Op::SetNeverPurge { path: "deed".into(), on: false }])),
            5 => steps.push(txn(vec![remove("log")])),
            6 => steps.push(txn(vec![flagged("log", FileFlags::ALL), write("log", 0, 60, 2000)])),
            8 => steps.push(txn(vec![Op::Truncate { path: "log".into(), size: 500 }, Op::SetNeverPurge { path: "deed".into(), on: true }])),
            _ => {}
        }
        // The oldest commits, where nothing holds them.
        steps.push(Step::Drop(0));
        steps.push(Step::Drop(1));
        steps.push(Step::Drop(2));
    }
    steps.push(Step::Checkpoint);
    steps
}

/// Whether a scenario writes some block of the data area a second time.
fn reuses(blocks: u64, steps: &[Step]) -> bool {
    let run = continued("reuse".into(), formatted(blocks), true, &Model::new(), steps).unwrap();
    let mut seen = BTreeSet::new();
    let mut again = false;
    for event in &run.log {
        if let Event::Write { block, data, .. } = event {
            for b in *block..*block + (data.len() / BLOCK) as u64 {
                // Label and rings aside.
                if (65..blocks - 65).contains(&b) {
                    again |= !seen.insert(b);
                }
            }
        }
    }
    again
}

#[test]
fn shrink_and_regrow_across_checkpoint() {
    // A hole in the new version must not expose bytes from the old tail.
    let steps = [
        txn(vec![create("tail"), write("tail", 0, 7, 40_000)]),
        Step::Checkpoint,
        quiet(vec![Op::Truncate { path: "tail".into(), size: 4095 }]),
        quiet(vec![write("tail", 32_769, 8, 17)]),
        Step::Checkpoint,
        txn(vec![write("tail", 4094, 9, 4)]),
    ];
    scenario("regrow", 512, &steps, &Depth::chosen(), &mut Stats::default());
}

#[test]
fn everyday_changes() {
    let mut stats = Stats::default();
    scenario("everyday", 512, &everyday(), &Depth::chosen(), &mut stats);
    println!("{stats:?}");
}

#[test]
fn history_and_reuse() {
    assert!(reuses(512, &history()), "the scenario must write freed blocks again");
    let mut stats = Stats::default();
    scenario("history", 512, &history(), &Depth::chosen(), &mut stats);
    println!("{stats:?}");
}

#[test]
fn marked_files() {
    assert!(reuses(512, &marked()), "the scenario must write freed blocks again");
    let mut stats = Stats::default();
    scenario("marked", 512,&marked(), &Depth::chosen(), &mut stats);
    println!("{stats:?}");
}

/// The store hands a checkpoint's writes to the device in batches, and a
/// device completes a batch's extents in any order (`BlockDevice::write_many`,
/// `docs/design-storage-perf.md` section 9). The device is cut before every
/// extent of every batch, the extents in the last first, rotated and shuffled
/// orders as well as the given one; for each cut every subset (or sample) of
/// the writes no flush covered has landed. Every disk must open, check, and
/// hold exactly an acknowledged checkpoint or the one in the making: a batch
/// that went out after the flush it had to precede, or a root that went before
/// its nodes, would show here as a torn state or a lost acknowledged commit.
fn batches_in(order: BatchOrder, many: bool) {
    let mut stats = Stats::default();
    scenario_in("batch everyday", 512, &everyday(), &Depth::chosen(), &mut stats, order);
    // In the short form the other two orders have the first scenario only, and
    // none has the many files, which `a_tree_with_levels` has in order.
    if !common::short() || many {
        scenario_in("batch history", 512, &history(), &Depth::chosen(), &mut stats, order);
    }
    if many && !common::short() {
        scenario_in("batch many files", 1024, &many_files(), &Depth::chosen(), &mut stats, order);
    }
    println!("{stats:?}");
    assert!(stats.widest > 2, "a checkpoint left more than the roots unflushed");
}

#[test]
fn batches_cut_at_every_extent_last_first() {
    batches_in(BatchOrder::Reversed, false);
}

#[test]
fn batches_cut_at_every_extent_rotated() {
    batches_in(BatchOrder::Rotated(3), false);
}

#[test]
fn batches_cut_at_every_extent_shuffled() {
    batches_in(BatchOrder::Shuffled(1), true);
}

#[test]
fn around_the_ring_of_roots() {
    let mut stats = Stats::default();
    scenario("ring", 1024, &around_the_ring(), &Depth::chosen(), &mut stats);
    println!("{stats:?}");
}

#[test]
fn a_tree_with_levels() {
    let mut stats = Stats::default();
    scenario("many files", 1024, &many_files(), &Depth::chosen(), &mut stats);
    println!("{stats:?}");
}

/// A power cut while a device is being formatted, over nothing and over an
/// older pool: it opens as the new empty pool or it does not open; it never
/// opens as anything else.
#[test]
fn during_format() {
    let depth = Depth::chosen();
    let mut old = Fs::format(
        MemDevice::new(300),
        FormatOptions { pool: *b"the pool before!", ..options() },
    )
    .unwrap();
    common::with(&mut old, Durability::Durable, |fs, t| {
        let root = fs.root();
        let file = fs.create_file(t, &root, "old")?;
        fs.write(t, &file, 0, &pattern(1, 50_000))
    })
    .unwrap();
    let mut before = Model::new();
    before.apply(&create("old")).unwrap();
    before.apply(&write("old", 0, 1, 50_000)).unwrap();
    before.checkpointed(2);
    let old = old.into_device().into_image();
    let empty = Model::new();
    let (mut images, mut opened) = (0u64, 0u64);
    for (base, fua) in [(vec![0u8; 300 * BLOCK], true), (vec![0u8; 300 * BLOCK], false), (old.clone(), true), (old, false)] {
        let device = FaultDevice::from_image(base.clone()).with_fua(fua);
        let device = Fs::format(device, options()).unwrap().into_device();
        assert_eq!(device.overlaps, 0);
        let log = device.log().to_vec();
        let mut stable = base;
        let mut start = 0;
        for upto in 0..=log.len() {
            let window = &log[start..];
            let rel = upto - start;
            for cut in cuts(window, rel, &depth, mix(upto as u64)) {
                images += 1;
                let image = image_of(&stable, window, rel, cut);
                match Fs::open(MemDevice::from_image(image), OpenOptions::default()) {
                    Err(_) => assert!(upto < log.len(), "a formatted device does not open"),
                    Ok(mut fs) => {
                        opened += 1;
                        // The old pool, whole, as long as the format was not
                        // acknowledged; or the new one, empty.
                        let new = fs.info().pool == options().pool;
                        assert!(new || upto < log.len(), "the old pool opened after the format");
                        sound(&mut fs).unwrap_or_else(|e| panic!("cut before {upto} {cut:?}: {e}"));
                        same(&mut fs, if new { &empty } else { &before }).unwrap_or_else(|e| panic!("cut before {upto} {cut:?}: {e}"));
                    }
                }
            }
            if log.get(upto) == Some(&Event::Flush) {
                stable = crash_image(&stable, window, rel, &mut |_| Fate::Kept);
                start = upto + 1;
            }
        }
    }
    println!("format: {images} images, {opened} opened");
}

/// Random scenarios, from the generator of the property tests.
fn random_scenarios(count: u64, depth: &Depth, stats: &mut Stats) {
    let mut skipped = 0;
    for seed in 0..count {
        let mut bytes = [0u8; 32];
        bytes[..8].copy_from_slice(&mix(seed).to_le_bytes());
        let mut runner = TestRunner::new_with_rng(Config::default(), TestRng::from_seed(RngAlgorithm::ChaCha, &bytes));
        let steps = proptest::collection::vec(step(), 4..14).new_tree(&mut runner).unwrap().current();
        let fua = seed % 2 == 0;
        // A scenario that fills the device is not followed: the store then
        // makes checkpoints the model does not see one by one.
        match continued(format!("random {seed}"), formatted(1536), fua, &Model::new(), &steps) {
            Ok(run) => {
                explore(&run, depth, fua, stats).unwrap_or_else(|e| panic!("{e}\nsteps: {steps:#?}"));
                stats.scenarios += 1;
            }
            Err(why) if why.contains("too small") => skipped += 1,
            Err(why) => panic!("{why}\nsteps: {steps:#?}"),
        }
    }
    println!("{skipped} random scenarios skipped");
}

#[test]
fn random_changes() {
    let mut stats = Stats::default();
    let full = std::env::var("NACRE_FS_CRASH").as_deref() == Ok("full");
    random_scenarios(if full { 40 } else { 6 }, &Depth::chosen(), &mut stats);
    println!("{stats:?}");
}

/// `cargo test -p nacre-fs --test crash -- --ignored --nocapture`: many
/// random scenarios at the quick depth. `NACRE_FS_CRASH_RUNS` sets how many.
#[test]
#[ignore = "minutes"]
fn the_long_run() {
    let count = std::env::var("NACRE_FS_CRASH_RUNS").ok().and_then(|s| s.parse().ok()).unwrap_or(400);
    let mut stats = Stats::default();
    let start = std::time::Instant::now();
    random_scenarios(count, &Depth::QUICK, &mut stats);
    println!("{stats:?} in {:?}", start.elapsed());
    let _ = stamp(0);
}

/// Every fate of one block of a root record: kept, lost, each prefix and suffix
/// of its sectors, and mixed ones.
fn block_fates() -> Vec<Fate> {
    let mut fates = vec![Fate::Kept, Fate::Lost];
    fates.extend((1..8).flat_map(|n| [Fate::Prefix(n), Fate::Suffix(n)]));
    fates.extend((0..6).map(|seed| Fate::Mixed(mix(seed))));
    fates
}

/// The two root records of a checkpoint are one batch, which a drive with a queue
/// may have in flight together: every pair of fates of the two.
#[test]
fn both_root_records_in_flight_with_every_pair_of_fates() {
    // In its own slot: a take-over writes a spare copy to another.
    let geometry = nacre_fs::format::Geometry::new(formatted(512).len() as u64 / BLOCK as u64).unwrap();
    let is_root = |e: &Event| {
        let Event::Write { block, data, .. } = e else { return false };
        let record = nacre_fs::format::RootRecord::decode(data, true).ok().flatten();
        record.is_some_and(|r| (0..2).any(|ring| geometry.slot(ring, r.sequence % nacre_fs::format::SLOTS) == *block))
    };
    let mut pairs = 0;
    for (name, steps) in [("everyday", everyday()), ("history", history())] {
        let run = continued_in(name.into(), formatted(512), false, BatchOrder::InOrder, &Model::new(), &steps).unwrap();
        for at in 1..run.log.len().saturating_sub(2) {
            if !(is_root(&run.log[at]) && is_root(&run.log[at + 1]) && run.log[at + 2] == Event::Flush) {
                continue;
            }
            pairs += 1;
            assert_eq!(run.log[at - 1], Event::Flush, "the roots went out before what they name was durable");
            let last = run.snapshots.iter().rposition(|(m, _)| *m <= at).unwrap();
            let allowed: Vec<&Model> = run.snapshots[last..].iter().take(2).map(|(_, m)| m).collect();
            for a in block_fates() {
                for b in block_fates() {
                    let image = crash_image(&run.base, &run.log, at + 2, &mut |i| if i == at { a } else { b });
                    let (_, which) =
                        recovered(image, &allowed).unwrap_or_else(|e| panic!("{name}, event {at}, {a:?} {b:?}: {e}"));
                    if a == Fate::Kept || b == Fate::Kept {
                        assert_eq!(which, allowed.len() - 1, "a whole new root was not taken");
                    }
                }
            }
        }
    }
    assert!(pairs > 10, "{pairs}");
}

/// Any part of the node writes of a checkpoint, torn ones too, before their
/// flush: the state before it.
#[test]
fn a_batch_of_nodes_torn_anywhere_leaves_the_old_state() {
    let mut images = 0;
    for steps in [everyday(), history(), marked()] {
        let order = BatchOrder::Shuffled(5);
        let run = continued_in("nodes".into(), formatted(512), false, order, &Model::new(), &steps).unwrap();
        for at in 0..run.log.len() {
            if run.log[at] != Event::Flush || unflushed(&run.log, at).len() < 3 {
                continue;
            }
            let last = run.snapshots.iter().rposition(|(m, _)| *m <= at).unwrap();
            for seed in 0..40u64 {
                let image = crash_image(&run.base, &run.log, at, &mut |i| match mix(seed << 32 ^ i as u64) % 5 {
                    0 => Fate::Lost,
                    1 | 2 => Fate::Kept,
                    3 => Fate::Prefix(1 + seed as usize % 7),
                    _ => Fate::Mixed(mix(seed ^ i as u64)),
                });
                recovered(image, &[&run.snapshots[last].1]).unwrap_or_else(|e| panic!("event {at}, seed {seed}: {e}"));
                images += 1;
            }
        }
    }
    assert!(images > 500, "{images}");
}

/// A drive whose failed flush gave writes up: reads still show them, the
/// medium (and so every disk a later power cut leaves) does not have them.
struct Doubtful {
    medium: FaultDevice,
    given_up: std::collections::BTreeMap<u64, Vec<u8>>,
}

impl BlockDevice for Doubtful {
    fn info(&self) -> DeviceInfo {
        self.medium.info()
    }
    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        self.medium.read(block, buffer)?;
        for (n, part) in buffer.chunks_mut(BLOCK).enumerate() {
            if let Some(held) = self.given_up.get(&(block + n as u64)) {
                part.copy_from_slice(held);
            }
        }
        Ok(())
    }
    fn write(&mut self, block: u64, data: &[u8], fua: bool) -> Result<(), DeviceError> {
        for n in 0..(data.len() / BLOCK) as u64 {
            self.given_up.remove(&(block + n));
        }
        self.medium.write(block, data, fua)
    }
    fn flush(&mut self) -> Result<(), DeviceError> {
        self.medium.flush()
    }
}

impl Probe for Doubtful {
    fn mark(&self) -> usize {
        self.medium.log().len()
    }
}

/// The run that follows an opening in doubt: `steps[at]` made root `k`, which
/// the drive gave up, so that the medium holds root `k - 1` while the opening
/// reads `k`. Then `then` is run.
fn after_a_lost_root(name: String, blocks: u64, steps: &[Step], at: usize, then: &[Step], fua: bool) -> Run {
    let device = FaultDevice::from_image(formatted(blocks)).with_fua(fua);
    let mut world = World::new(Fs::open(device, OpenOptions::default()).unwrap());
    for step in steps[..at].iter().chain([&Step::Checkpoint]) {
        world.run(step).unwrap_or_else(|e| panic!("{name}: {step:?}: {e}"));
    }
    let older = world.durable.clone();
    let before = world.fs().info().sequence;
    world.run(&steps[at]).unwrap_or_else(|e| panic!("{name}: {e}"));
    let newer = world.durable.clone();
    assert_eq!(world.fs().info().sequence, before + 1, "{name}: the step must make one root");
    let device = world.into_fs().into_device();
    // The root records are the last writes: they, and the flush after them,
    // never reached the medium.
    let log = device.log();
    let end = log.len() - usize::from(log.last() == Some(&Event::Flush));
    let roots = end - 2;
    let medium = crash_image(device.base(), &log[..roots], roots, &mut |_| Fate::Kept);
    let mut given_up = std::collections::BTreeMap::new();
    for event in &log[roots..end] {
        let Event::Write { block, data, .. } = event else { panic!("{name}: not a root write") };
        assert_eq!(data.len(), BLOCK);
        given_up.insert(*block, data.clone());
    }

    let medium = FaultDevice::from_image(medium).with_fua(fua);
    let base = medium.base().to_vec();
    let fs = Fs::open(Doubtful { medium, given_up }, OpenOptions::default()).unwrap();
    assert_eq!(fs.info().sequence, before + 1, "{name}: root k is read");
    assert!(fs.durable_pending() && !fs.unsaved());
    let mut world = World::new(fs);
    // The instance may write roots of what it read before it changes anything,
    // where the step's own root is not the first.
    let read = Some(newer.clone());
    let mut model = newer;
    model.crash();
    world.model = model.clone();
    world.durable = model;
    let mut older = older;
    older.crash();
    world.snapshots = vec![(0, older)];
    for step in then.iter().chain([&Step::Checkpoint]) {
        world.run(step).unwrap_or_else(|e| panic!("{name}: {step:?}: {e}"));
    }
    assert!(!world.reclaimed, "{name}: the device is too small");
    let snapshots = std::mem::take(&mut world.snapshots);
    let mut fs = world.into_fs();
    sound(&mut fs).unwrap_or_else(|e| panic!("{name}: at the end: {e}"));
    let device = fs.into_device();
    assert_eq!(device.medium.overlaps, 0, "{name}");
    Run { name, base, log: device.medium.log().to_vec(), snapshots, read }
}

/// An opening that reads a root the medium does not have, then a power cut
/// at every write of what follows. Every disk holds the root before it, whole
/// (none of its blocks written over too soon), or what this opening made: it
/// writes its first root for a `SYNC`, or with its first change.
#[test]
fn a_root_the_opening_read_and_the_medium_lost() {
    let depth = Depth::chosen();
    let mut stats = Stats::default();
    for (name, steps) in [("history", history()), ("marked", marked())] {
        let durable: Vec<usize> = (1..steps.len()).filter(|&i| matches!(steps[i], Step::Txn(_, End::Durable))).collect();
        for &at in durable.iter().step_by(if common::short() { 6 } else { 3 }) {
            let rest = &steps[at + 1..(at + 9).min(steps.len())];
            for sync_first in [true, false] {
                let then: Vec<Step> = sync_first.then_some(Step::Checkpoint).into_iter().chain(rest.iter().cloned()).collect();
                for fua in [true, false] {
                    let name = format!("{name} lost at {at} (sync first {sync_first}, FUA {fua})");
                    let run = after_a_lost_root(name, 512, &steps, at, &then, fua);
                    explore(&run, &depth, fua, &mut stats).unwrap_or_else(|e| panic!("{e}"));
                    stats.scenarios += 1;
                }
            }
        }
    }
    println!("{stats:?}");
    assert!(stats.scenarios >= if common::short() { 8 } else { 16 });
}

/// A drive for runs of lost roots: what a successful flush covered, a volatile
/// cache, and what a failed flush gave up (reads go on showing it; it never
/// reaches the medium). The instance on it can be reset at any write or flush.
#[derive(Clone, Default)]
struct Flaky {
    stable: Vec<u8>,
    cache: std::collections::BTreeMap<u64, Vec<u8>>,
    given_up: std::collections::BTreeMap<u64, Vec<u8>>,
    /// Writes and flushes since the instance began.
    ops: u64,
    /// The reset: the operation it comes at, whether that one is applied (a
    /// write) and which cached writes it gives up (a flush).
    reset: Option<(u64, bool, u64)>,
    gone: bool,
    /// Root records flushed before the one that is lost.
    lose_root: Option<u32>,
    root_cached: bool,
    /// A write with `fua` is on the medium when it returns.
    fua: bool,
    /// A root record written to another slot than its own goes nowhere, and
    /// the drive says that it was done.
    no_spare: bool,
}

impl Flaky {
    fn begin(&mut self) {
        (self.ops, self.reset, self.gone, self.lose_root, self.root_cached) = (0, None, false, None, false);
    }

    fn give_up(&mut self, mask: u64) {
        for (n, (block, data)) in std::mem::take(&mut self.cache).into_iter().enumerate() {
            let to = if mask >> (n % 64) & 1 == 1 { &mut self.given_up } else { &mut self.cache };
            to.insert(block, data);
        }
    }

    fn settle_cache(&mut self) {
        for (block, data) in std::mem::take(&mut self.cache) {
            let at = block as usize * BLOCK;
            self.stable[at..at + BLOCK].copy_from_slice(&data);
        }
        self.root_cached = false;
    }

    /// The medium after the power went: each cached block is there, is not,
    /// is torn at a sector, or (`fates` 2) holds nothing that was ever
    /// written (rule 2 of the block service: it may hold anything).
    fn power_cut(&self, fates: u64) -> Vec<u8> {
        let mut image = self.stable.clone();
        for (&block, data) in &self.cache {
            let dice = if fates < 3 { 0 } else { mix(fates ^ block.wrapping_mul(0x9E37_79B9)) };
            let kept: u64 = match fates {
                0 => 0xff,
                1 => 0,
                _ => match dice % 3 {
                    0 => 0xff,
                    1 => 0,
                    _ => dice >> 8,
                },
            };
            if fates == 2 {
                image[block as usize * BLOCK..][..BLOCK].fill(0xa5);
                continue;
            }
            for sector in 0..BLOCK / SECTOR {
                if kept >> sector & 1 == 1 {
                    let at = sector * SECTOR;
                    image[block as usize * BLOCK + at..][..SECTOR].copy_from_slice(&data[at..at + SECTOR]);
                }
            }
        }
        image
    }
}

impl BlockDevice for Flaky {
    fn info(&self) -> DeviceInfo {
        DeviceInfo { fua: self.fua, ..MemDevice::new((self.stable.len() / BLOCK) as u64).info() }
    }

    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        if self.gone {
            return Err(DeviceError::Gone);
        }
        for (n, part) in buffer.chunks_mut(BLOCK).enumerate() {
            let at = block + n as u64;
            match self.cache.get(&at).or_else(|| self.given_up.get(&at)) {
                Some(held) => part.copy_from_slice(held),
                None => part.copy_from_slice(&self.stable[at as usize * BLOCK..][..BLOCK]),
            }
        }
        Ok(())
    }

    fn write(&mut self, block: u64, data: &[u8], fua: bool) -> Result<(), DeviceError> {
        if self.gone {
            return Err(DeviceError::Gone);
        }
        let reset = self.reset.filter(|r| r.0 == self.ops);
        self.ops += 1;
        if let (true, Ok(Some(root))) = (self.no_spare, nacre_fs::format::RootRecord::decode(data, true)) {
            let geometry = nacre_fs::format::Geometry::new((self.stable.len() / BLOCK) as u64).unwrap();
            if (0..2).all(|ring| geometry.slot(ring, root.sequence % nacre_fs::format::SLOTS) != block) {
                return Ok(());
            }
        }
        if reset.is_none_or(|r| r.1) {
            for (n, part) in data.chunks(BLOCK).enumerate() {
                self.given_up.remove(&(block + n as u64));
                self.cache.insert(block + n as u64, part.to_vec());
            }
            self.root_cached |= data.len() == BLOCK && matches!(nacre_fs::format::RootRecord::decode(data, true), Ok(Some(_)));
        }
        if reset.is_some() {
            self.gone = true;
            return Err(DeviceError::Gone);
        }
        if fua {
            for (n, part) in data.chunks(BLOCK).enumerate() {
                self.cache.remove(&(block + n as u64));
                self.stable[(block as usize + n) * BLOCK..][..BLOCK].copy_from_slice(part);
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        if self.gone {
            return Err(DeviceError::Gone);
        }
        let reset = self.reset.filter(|r| r.0 == self.ops);
        self.ops += 1;
        if let Some((_, _, mask)) = reset {
            self.give_up(mask);
            self.gone = true;
            return Err(DeviceError::Gone);
        }
        if self.root_cached {
            match self.lose_root {
                Some(0) => {
                    self.give_up(u64::MAX);
                    self.gone = true;
                    return Err(DeviceError::Timeout);
                }
                Some(n) => self.lose_root = Some(n - 1),
                None => {}
            }
        }
        self.settle_cache();
        Ok(())
    }
}

/// The files of the runs of lost roots, and what each holds (the byte it is
/// filled with).
const FILES: usize = 5;
type Held = [u8; FILES];

fn held<D: BlockDevice>(fs: &mut Fs<D>) -> Result<Held, String> {
    let root = fs.root();
    let mut held = [0; FILES];
    for (n, byte) in held.iter_mut().enumerate() {
        let file = fs.lookup(None, &root, &format!("f{n}")).map_err(|e| format!("f{n}: {e:?}"))?;
        let data = fs.read(None, &file, 0, 6 * BLOCK).map_err(|e| format!("f{n}: {e:?}"))?;
        if data.len() != 6 * BLOCK || data.iter().any(|&b| b != data[0]) {
            return Err(format!("f{n} is not what was written"));
        }
        *byte = data[0];
    }
    Ok(held)
}

fn rewrite<D: BlockDevice>(fs: &mut Fs<D>, files: u64, byte: u8) -> Result<(), Error> {
    let mut txn = fs.begin();
    let root = fs.root();
    for n in 0..FILES {
        if files >> n & 1 == 1 {
            let file = fs.lookup(Some(&mut txn), &root, &format!("f{n}"))?;
            fs.write(&mut txn, &file, 0, &vec![byte; 6 * BLOCK])?;
        }
    }
    fs.commit(txn, Durability::Durable).map(drop)
}

#[derive(Clone)]
struct Lineage {
    drive: Flaky,
    /// The last state a durable commit answered for, and every one attempted
    /// since: an opening, also after the power went, finds one of them.
    allowed: BTreeSet<Held>,
    id: u8,
}

impl Lineage {
    fn new() -> Self {
        let mut fs = Fs::format(MemDevice::new(448), options()).unwrap();
        let mut txn = fs.begin();
        let root = fs.root();
        for n in 0..FILES {
            let file = fs.create_file(&mut txn, &root, &format!("f{n}")).unwrap();
            fs.write(&mut txn, &file, 0, &vec![1; 6 * BLOCK]).unwrap();
        }
        fs.commit(txn, Durability::Durable).unwrap();
        let mut id = 1;
        // Until history has to go for new data.
        for _ in 0..12 {
            id += 1;
            rewrite(&mut fs, 0b11111, id).unwrap();
        }
        let now = held(&mut fs).unwrap();
        Lineage {
            drive: Flaky { stable: fs.into_device().image().to_vec(), ..Flaky::default() },
            allowed: BTreeSet::from([now]),
            id,
        }
    }

    /// One instance: after a restart, or (`rewired`) after a flush, as a new
    /// driver gets. It rewrites `files` (none: a `SYNC`), and meets what
    /// `fault` sets on the drive.
    fn instance(&mut self, rewired: bool, files: u64, fault: impl FnOnce(&mut Flaky)) -> Result<(), String> {
        self.drive.begin();
        if rewired {
            self.drive.settle_cache();
        }
        fault(&mut self.drive);
        let mut fs = match Fs::open(&mut self.drive, OpenOptions::default()) {
            Ok(fs) => fs,
            Err(Error::Device(_)) => return Ok(()),
            Err(e) => return Err(format!("the pool does not open: {e:?}")),
        };
        let found = match held(&mut fs) {
            Ok(found) => found,
            Err(_) if fs.device().gone => return Ok(()),
            Err(e) => return Err(e),
        };
        if !self.allowed.contains(&found) {
            return Err(format!("opened {found:?}, allowed {:?}", self.allowed));
        }
        if fs.device().reset.is_none() {
            sound(&mut fs).map_err(|e| format!("at the opening: {e}"))?;
        }
        self.id += 1;
        let mut new = found;
        for (n, byte) in new.iter_mut().enumerate() {
            if files >> n & 1 == 1 {
                *byte = self.id;
            }
        }
        self.allowed.insert(new);
        let done = if files == 0 { fs.checkpoint().map(drop) } else { rewrite(&mut fs, files, self.id) };
        match done {
            Ok(()) => self.allowed = BTreeSet::from([new]),
            Err(e) if fs.device().gone => drop(e),
            Err(e) => return Err(format!("{e:?}")),
        }
        Ok(())
    }

    fn after_power_cut(&self, fates: u64) -> Result<(), String> {
        let image = self.drive.power_cut(fates);
        let mut fs = Fs::open(MemDevice::from_image(image), OpenOptions::default())
            .map_err(|e| format!("after the power cut ({fates}) the pool does not open: {e:?}"))?;
        let found = held(&mut fs).map_err(|e| format!("after the power cut ({fates}): {e}"))?;
        if !self.allowed.contains(&found) {
            return Err(format!("after the power cut ({fates}) {found:?}, allowed {:?}", self.allowed));
        }
        sound(&mut fs).map_err(|e| format!("after the power cut ({fates}): {e}"))
    }
}

/// How an instance ends: the drive is reset at an operation, which is a write
/// or a flush.
#[derive(Clone, Copy, Debug)]
enum Ending {
    /// The write was not done; the flush failed, and nothing was given up.
    Not,
    /// The write was done; the flush failed and gave up all.
    Done,
    /// As `Done`, and some of what a flush had was given up.
    Some,
    /// As `Done`, and then the power went: some of what was not flushed is on
    /// the medium.
    Power,
}

/// Every two instances in a row, each ended at each of its operations (each
/// `step`-th, and others for each way to end), in every way of [`Ending`]. After
/// them, and after a third that says that what it found is durable, the power
/// goes. `files` is what the two of them write, 0 for a `SYNC`. The first ends
/// at each `first.1`-th operation from `first.0` on. Answers how many pairs
/// there were.
fn pairs(base: &Lineage, files: [u64; 2], first: (u64, u64), step: u64) -> Result<u64, String> {
    let ended = |from: &Lineage, files: u64, at: u64, end: Ending| -> Result<Lineage, String> {
        let mut run = from.clone();
        let dice = mix(at ^ files << 32 ^ 0xe4d);
        let (done, mask) = match end {
            Ending::Not => (false, 0),
            Ending::Done => (true, u64::MAX),
            Ending::Some | Ending::Power => (true, dice),
        };
        run.instance(false, files, |drive| drive.reset = Some((at, done, mask)))?;
        if matches!(end, Ending::Power) {
            run.after_power_cut(dice | 4)?;
            run.drive.stable = run.drive.power_cut(dice | 4);
            run.drive.cache.clear();
            run.drive.given_up.clear();
        }
        Ok(run)
    };
    let ends = [Ending::Not, Ending::Done, Ending::Some, Ending::Power];
    let mut count = 0;
    for (n, end) in (0..).zip(ends) {
        for at in (first.0 + n % step..).step_by(first.1 as usize) {
            let one = ended(base, files[0], at, end).map_err(|e| format!("the first, {end:?} at {at}: {e}"))?;
            for (m, then) in (0..).zip(ends) {
                for second in ((at + m) % step..).step_by(step as usize) {
                    let context = |e| format!("{end:?} at {at}, {then:?} at {second}: {e}");
                    let two = ended(&one, files[1], second, then).map_err(context)?;
                    two.after_power_cut(1).map_err(context)?;
                    two.after_power_cut(mix(second) | 4).map_err(context)?;
                    let mut three = two.clone();
                    three.instance(false, 0, |_| {}).map_err(context)?;
                    three.after_power_cut(1).map_err(context)?;
                    three.instance(false, 31, |_| {}).map_err(context)?;
                    three.after_power_cut(1).map_err(context)?;
                    count += 1;
                    if !two.drive.gone {
                        break;
                    }
                }
            }
            if !one.drive.gone {
                break;
            }
        }
    }
    Ok(count)
}

/// The engine's own run of the format note's 7.5: what `tests/rings.rs` does
/// with root records alone, over small trees whose freed blocks are used
/// again, and with what the files hold compared with what was confirmed.
///
/// `NACRE_FS_CRASH=full` takes every one. That is long, so there is a test for
/// each case, and `NACRE_FS_PART=k/n` takes of the first openings' ends each
/// `n`-th from `k` on: the parts from 0 to `n - 1` are together all.
fn two_openings(doubtful: bool, fua: bool, files: [u64; 2]) {
    let step = if Depth::chosen().random > Depth::QUICK.random {
        1
    } else if common::short() {
        17
    } else {
        7
    };
    let part = std::env::var("NACRE_FS_PART").ok().map(|part| {
        let (k, n) = part.split_once('/').expect("NACRE_FS_PART is k/n");
        (k.parse().unwrap(), n.parse().unwrap())
    });
    let (k, n): (u64, u64) = part.unwrap_or((0, 1));
    assert!(k < n, "NACRE_FS_PART is {k}/{n}");
    let mut base = Lineage::new();
    base.drive.fua = fua;
    if doubtful {
        // After an instance whose own root was given up by the drive, and is
        // shown all the same.
        base.instance(false, 5, |drive| drive.lose_root = Some(1)).unwrap();
    }
    let count = pairs(&base, files, (k * step, n * step), step).unwrap();
    println!("{count} pairs of openings: doubtful {doubtful}, FUA {fua}, files {files:?}, part {k}/{n}");
    assert!(count > 20, "{count}");
}

macro_rules! two_openings_in_a_row_cut_anywhere {
    ($($name:ident: $files:expr;)*) => {
        mod two_openings_in_a_row_cut_anywhere {
            $(mod $name {
                #[test]
                fn clean() { super::super::two_openings(false, false, $files); }
                #[test]
                fn clean_fua() { super::super::two_openings(false, true, $files); }
                #[test]
                fn doubtful() { super::super::two_openings(true, false, $files); }
                #[test]
                fn doubtful_fua() { super::super::two_openings(true, true, $files); }
            })*
        }
    };
}
two_openings_in_a_row_cut_anywhere! {
    sync_sync: [0, 0];
    sync_write: [0, 3];
    write_sync: [9, 0];
    write_write: [3, 31];
}

/// The same finds out a take-over that makes no spare copy: on this drive it
/// says that it did, and nothing is there.
#[test]
fn a_take_over_without_its_spare_copy_is_found_out() {
    let mut base = Lineage::new();
    base.instance(false, 5, |drive| drive.lose_root = Some(1)).unwrap();
    base.drive.no_spare = true;
    let found = pairs(&base, [0, 0], (0, 1), 1);
    println!("{found:?}");
    assert!(found.is_err());
}

/// Six roots and more lost in a row, by restarts and rewires mixed: the spare
/// copy each instance writes for its opening, or its commit's own. Then one more
/// instance is reset at every write and flush in turn, and the power goes,
/// with cached writes kept, dropped or torn.
#[test]
fn roots_lost_in_a_row() {
    let depth = Depth::chosen();
    let seeds = if depth.random > Depth::QUICK.random { 400 } else { 24 };
    let base = Lineage::new();
    let (mut cuts, mut lost) = (0, 0);
    for seed in 0..seeds {
        let mut run = base.clone();
        run.drive.fua = seed % 4 >= 2;
        let rounds = 6 + seed % 5;
        for round in 0..rounds {
            let dice = mix(seed * 1000 + round);
            // Seeds 0 and 1 lose the same root every time.
            let which = if seed < 2 { seed as u32 } else { (dice % 3 / 2) as u32 };
            let files = if dice >> 8 & 7 == 0 { 0 } else { (dice >> 16 & 31).max(1) };
            let rewired = dice >> 32 & 1 == 1;
            // One in five is reset anywhere instead of losing a root.
            let anywhere = seed >= 2 && (dice >> 40) % 5 == 0;
            run.instance(rewired, files, |drive| {
                if anywhere {
                    drive.reset = Some(((dice >> 44) % 24, dice >> 50 & 1 == 1, mix(dice)));
                } else {
                    drive.lose_root = Some(which);
                }
            })
            .unwrap_or_else(|e| panic!("seed {seed}, round {round}: {e}"));
            lost += 1;
            for fates in [1, mix(dice) | 4] {
                run.after_power_cut(fates).unwrap_or_else(|e| panic!("seed {seed}, after round {round}: {e}"));
                cuts += 1;
            }
        }
        // The last one, reset at each of its operations in turn.
        let dice = mix(seed + 0x5eed);
        for at in 0.. {
            let mut last = run.clone();
            let files = (dice & 31).max(1);
            last.instance(dice >> 8 & 1 == 1, files, |drive| drive.reset = Some((at, at & 1 == 0, mix(dice ^ at))))
                .unwrap_or_else(|e| panic!("seed {seed}, reset at {at}: {e}"));
            for fates in [0, 1, 2, mix(dice ^ at) | 4, mix(dice ^ at.wrapping_mul(7)) | 4] {
                last.after_power_cut(fates).unwrap_or_else(|e| panic!("seed {seed}, reset at {at}: {e}"));
                cuts += 1;
            }
            // And the next instance, on what the drive still shows.
            let mut next = last.clone();
            next.instance(false, 31, |_| {}).unwrap_or_else(|e| panic!("seed {seed}, after a reset at {at}: {e}"));
            next.after_power_cut(1).unwrap_or_else(|e| panic!("seed {seed}, after a reset at {at}: {e}"));
            if !last.drive.gone {
                break;
            }
        }
    }
    println!("{seeds} runs, {lost} instances lost, {cuts} power cuts");
}

/// Take-overs in a row that each lose the spare copy they wrote, until every
/// slot for one shows a copy that is not on the medium, and a few more.
#[test]
fn more_spare_copies_lost_than_there_are_slots_for() {
    for fua in [false, true] {
        let mut run = Lineage::new();
        run.drive.fua = fua;
        // With FUA a copy that was written is on the medium, and only the
        // flushes around it can be lost.
        for n in 0..12 {
            run.instance(false, 1, |drive| drive.lose_root = Some(0)).unwrap_or_else(|e| panic!("FUA {fua}, {n}: {e}"));
            for at in 0.. {
                let mut last = run.clone();
                last.instance(false, 3, |drive| drive.reset = Some((at, true, 0)))
                    .unwrap_or_else(|e| panic!("FUA {fua}, {n} lost, reset at {at}: {e}"));
                for fates in [0, 1, 2] {
                    last.after_power_cut(fates).unwrap_or_else(|e| panic!("FUA {fua}, {n} lost, reset at {at}: {e}"));
                }
                if !last.drive.gone {
                    break;
                }
            }
        }
    }
}
