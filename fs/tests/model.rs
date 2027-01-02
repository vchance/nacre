//! The store against the reference model (`docs/filesystem-format.md` 11,
//! oracles 1 and 3): random transactions, checkpoints, pins, dropped commits,
//! clean and unclean reopenings and two transactions racing. After every
//! step the head must equal the model's; at every checkpoint, and at the end,
//! so must every kept commit, and the checker must pass.

mod common;

use common::world::{BLOCKS, Step, World, fail, step, step_or_parts};
use common::{fresh, pattern, same, sound, stamp};
use nacre_fs::model::Op;
use nacre_fs::*;
use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};
use std::cell::Cell;

/// A volume with enough in it that its tree has interior nodes, the pool
/// tree has a dead list of several nodes, and there are a dozen commits.
fn populated() -> World<MemDevice> {
    let mut world = World::new(fresh(BLOCKS));
    let root = world.fs().root();
    let mut ops = Vec::new();
    for d in 0..4 {
        ops.push(Op::Mkdir { dir: String::new(), name: format!("d{d}") });
    }
    for i in 0..220u64 {
        let dir = format!("d{}", i % 4);
        let name = format!("p{i}");
        let path = format!("{dir}/{name}");
        ops.push(Op::CreateFile { dir, name, shift: 12 });
        ops.push(Op::Write { path: path.clone(), offset: 0, data: pattern(i, 900 + (i as usize * 37) % 1100) });
        if i % 3 == 0 {
            ops.push(Op::SetAttr { path: path.clone(), name: "user.note".into(), value: Some(pattern(i, 700)) });
        }
        if i % 40 == 7 {
            // A file of a few hundred chunks.
            ops.push(Op::Write { path, offset: 3000, data: pattern(i, 700_000) });
        }
    }
    for i in 0..220u64 {
        // Rewrite, so that the dead list fills.
        if i % 2 == 0 {
            ops.push(Op::Write { path: format!("d{}/p{i}", i % 4), offset: 100, data: pattern(i + 1000, 1500) });
        }
        if i % 40 == 7 {
            ops.push(Op::Write { path: format!("d{}/p{i}", i % 4), offset: 0, data: pattern(i + 2000, 500_000) });
        }
    }
    for batch in ops.chunks(60) {
        let mut txn = world.fs().begin();
        for op in batch {
            assert_eq!(op.run(world.fs(), &mut txn, &root), world.model.apply(op), "{op:?}");
        }
        world.clock += 5;
        let now = stamp(world.clock);
        world.fs().set_time(now);
        let sequence = world.fs().commit(txn, Durability::Durable).unwrap();
        world.checkpointed(sequence);
    }
    world
}

fn finish(mut world: World<MemDevice>, steps: &[Step]) -> Result<(), TestCaseError> {
    {
        for step in steps {
            world.run(step)?;
        }
        let sequence = world.fs().checkpoint().map_err(|e| fail(format!("checkpoint: {e:?}")))?;
        world.checkpointed(sequence);
        { let model = world.model.clone(); same(world.fs(), &model) }.map_err(fail)?;
        sound(world.fs()).map_err(fail)?;
        let scrub = world.fs().scrub().unwrap();
        prop_assert!(scrub.errors.is_empty(), "{:?}", scrub.errors);
        if std::env::var_os("NACRE_FS_SHOW").is_some() {
            let report = world.fs().check().unwrap();
            eprintln!("steps {} files {} commits {} nodes {} chunks {} pool {} seq {}", steps.len(), world.model.tree().len(),
                report.commits, report.nodes, report.chunks, report.pool_blocks / 4, world.fs().info().sequence);
        }
        // And once more from the device alone.
        let model = world.model.clone();
        let devices = world.into_fs().into_devices();
        prop_assert!(devices.iter().all(|device| device.counts.flushes > 0));
        let mut fs = Fs::open_parts(devices, OpenOptions { read_only: true, ..OpenOptions::default() }).unwrap();
        same(&mut fs, &model).map_err(fail)?;
        sound(&mut fs).map_err(fail)?;
    }
    Ok(())
}

proptest! {
    #[test]
    fn the_store_is_the_model(steps in prop::collection::vec(step(), 1..60)) {
        finish(World::new(fresh(BLOCKS)), &steps)?;
    }
}

/// Partitions join and leave among everything else, and the files know nothing
/// of it. The first is so small that it is full before the next one comes.
#[test]
fn a_volume_whose_partitions_come_and_go_is_the_model() {
    let (left, joined) = (Cell::new(0), Cell::new(0));
    let mut runner = TestRunner::new(ProptestConfig { source_file: Some(file!()), ..ProptestConfig::default() });
    let done = runner.run(&(0usize..160, prop::collection::vec(step_or_parts(), 1..120)), |(pins, steps)| {
        let mut world = World::new(fresh(700));
        world.spare = [2000, 256, 3000, 1500].map(MemDevice::new).into();
        // So that the pool's tree has one leaf or several, and a change leaves
        // none of them as it is, or one, or most.
        let head = world.fs().head();
        for n in 0..pins {
            let name = format!("{n:0200}");
            world.fs().pin(&name, head).unwrap();
            world.model.pins.insert(name, head);
        }
        world.run(&Step::Checkpoint)?;
        for step in &steps {
            world.run(step)?;
        }
        left.set(left.get() + world.left);
        joined.set(joined.get() + u32::from(world.joined));
        finish(world, &[])
    });
    done.unwrap_or_else(|e| panic!("{e}"));
    println!("{} joinings, {} separations", joined.get(), left.get());
    assert!(left.get() > 20, "{} separations came to their end", left.get());
}

proptest! {
    #![proptest_config(ProptestConfig { cases: ProptestConfig::default().cases / if common::short() { 48 } else { 16 }, ..ProptestConfig::default() })]
    #[test]
    fn a_large_volume_is_the_model(steps in prop::collection::vec(step(), 1..40)) {
        finish(populated(), &steps)?;
    }
}
