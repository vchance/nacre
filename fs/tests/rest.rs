//! Full pools: what the second review of the full-pool removal found.

mod common;

use common::{options, pattern, sound};
use nacre_fs::device::{BLOCK, BlockDevice, Fate, FaultDevice, crash_image};
use nacre_fs::*;
use std::collections::BTreeMap;

fn put(fs: &mut Fs<MemDevice>, name: &str, bytes: usize, shift: Option<u32>) -> Result<(), Error> {
    let mut txn = fs.begin();
    let root = fs.root();
    let file = match shift {
        Some(shift) => fs.create_file_with(&mut txn, &root, name, shift as u8)?,
        None => fs.create_file(&mut txn, &root, name)?,
    };
    fs.write(&mut txn, &file, 0, &pattern(1, bytes))?;
    fs.commit(txn, Durability::Durable).map(drop)
}

fn remove(fs: &mut Fs<MemDevice>, name: &str, durability: Durability) -> Result<(), Error> {
    let mut txn = fs.begin();
    let root = fs.root();
    fs.remove(&mut txn, &root, name)?;
    fs.commit(txn, durability).map(drop)
}

fn again(fs: &Fs<MemDevice>) -> Fs<MemDevice> {
    Fs::open(MemDevice::from_image(fs.device().image().to_vec()), OpenOptions::default()).unwrap()
}

/// An append to a long file whose present version is itself not yet written:
/// making room writes it.
#[test]
fn an_append_never_fails_the_pool_when_making_room_ends_a_version() {
    let mut fs = Fs::format(MemDevice::new(4096), options()).unwrap();
    let root = fs.root();
    let mut txn = fs.begin();
    let file = fs.create_file_with(&mut txn, &root, "long", 12).unwrap();
    fs.commit(txn, Durability::Durable).unwrap();
    for at in (0..3000u64).step_by(50) {
        let mut txn = fs.begin();
        fs.write(&mut txn, &file, at * BLOCK as u64, &pattern(at, 50 * BLOCK)).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
    }
    let mut failed = Vec::new();
    let (mut made, mut refused) = (0, 0);
    // The cases lie where the last of the small files fill the rest.
    for files in 0..=400 {
        let sizes: &[usize] = if common::short() { &[120] } else { &[20, 120] };
        for &more in sizes.iter().filter(|_| files >= 60) {
            let mut fs = again(&fs);
            let head = fs.head();
            if fs.pin("all", head).and_then(|()| fs.checkpoint()).is_err() {
                continue;
            }
            let mut at = fs.stat(None, &file).unwrap().size;
            let mut how = String::new();
            let before = fs.info().sequence;
            for blocks in [1, more] {
                let mut txn = fs.begin();
                let done = fs
                    .write(&mut txn, &file, at, &pattern(at, blocks * BLOCK))
                    .and_then(|()| fs.commit(txn, Durability::Atomic));
                // Neither asked for a checkpoint: making room made it, and with
                // it the version of the first append.
                made += u64::from(blocks == more && fs.info().sequence > before);
                refused += u64::from(done == Err(Error::NoSpace));
                how += &format!(" {:?}", done.as_ref().map(|_| ()));
                at += (blocks * BLOCK) as u64;
            }
            let done = fs.checkpoint();
            if fs.info().failed {
                failed.push(format!("after {files} files, {more} chunks:{how}, checkpoint {done:?}"));
            } else {
                sound(&mut fs).unwrap_or_else(|e| panic!("{files}, {more}: {e}"));
            }
        }
        if put(&mut fs, &format!("f{files}"), 4 * BLOCK, None).is_err() {
            break;
        }
    }
    assert!(failed.is_empty(), "{} cases, among them {:#?}", failed.len(), &failed[..failed.len().min(4)]);
    println!("room was made {made} times, {refused} refused");
    assert!(made > 0, "room was never made: the case was not met");
}

/// The oldest commit may be one that cannot be given up for want of room while
/// later ones can.
#[test]
fn removals_go_on_while_history_is_left_to_give_up() {
    let mut fs = Fs::format(MemDevice::new(1024), options()).unwrap();
    let root = fs.root();
    let mut names = Vec::new();
    while names.len() < 6000 {
        let name = format!("e{}", names.len());
        let mut txn = fs.begin();
        if fs.create_file(&mut txn, &root, &name).is_err() || fs.commit(txn, Durability::Atomic).is_err() {
            break;
        }
        names.push(name);
        if names.len() % 20 == 0 {
            fs.checkpoint().unwrap();
        }
    }
    fs.checkpoint().unwrap();
    let count = names.len();
    let mut refused = Vec::new();
    for i in 0..count {
        let n = i * 7919 % count;
        match remove(&mut fs, &names[n], Durability::Atomic) {
            Ok(()) => {}
            Err(Error::NoSpace) => refused.push(n),
            Err(error) => panic!("removal {i}: {error:?}"),
        }
        assert!(!fs.info().failed, "removal {i}");
        if i % 100 == 99 {
            fs.checkpoint().unwrap();
        }
    }
    let first = refused.len();
    fs.checkpoint().unwrap();
    let mut fs = again(&fs);
    refused.retain(|&n| remove(&mut fs, &names[n], Durability::Durable).is_err());
    assert!(refused.is_empty() && first < 5, "{count} files: {first} refused, {} for good", refused.len());
    sound(&mut fs).unwrap();
}

/// Giving up the commit that a pin kept, with half of what it holds removed
/// since, never fails a full pool. Here there is always room for it; where
/// there is none is the case of `making_room_tries_only_a_few_commits_it_cannot_give_up`
/// (`src/fs.rs`).
#[test]
fn a_large_commit_given_up_does_not_fail_a_full_pool() {
    let (mut dropped, mut no_room) = (0, 0);
    // How much is free when nothing more is taken differs with the ballast.
    for ballast in 0..if common::short() { 4 } else { 24 } {
        let mut fs = Fs::format(MemDevice::new(2048), options()).unwrap();
        put(&mut fs, "ballast", (1 + ballast) * BLOCK, None).unwrap();
        let mut names = Vec::new();
        while put(&mut fs, &format!("s{}", names.len()), BLOCK, None).is_ok() {
            names.push(format!("s{}", names.len()));
        }
        let head = fs.head();
        if fs.pin("all", head).and_then(|()| fs.checkpoint()).is_err() {
            assert!(!fs.info().failed, "ballast {ballast}: the pin");
            continue;
        }
        for name in names.iter().step_by(2) {
            let _ = remove(&mut fs, name, Durability::Atomic);
        }
        let checkpointed = fs.checkpoint();
        if fs.unpin("all").is_err() {
            assert!(!fs.info().failed, "ballast {ballast}: the unpin, after {checkpointed:?}");
            continue;
        }
        for commit in fs.commits().unwrap().iter().map(|c| c.sequence).collect::<Vec<_>>() {
            let done = fs.drop_commit(commit);
            dropped += u64::from(done.is_ok());
            no_room += u64::from(done == Err(Error::NoSpace));
            assert!(!fs.info().failed, "ballast {ballast}, dropping {commit}: {done:?} ({} names, {checkpointed:?})", names.len());
        }
    }
    println!("{dropped} dropped, {no_room} without room");
    assert!(dropped > 0, "nothing was given up");
}

/// A pool as an older writer filled it, from its blocks that are not zero.
fn kept(text: &str, blocks: usize) -> Fs<MemDevice> {
    let mut image = vec![0; blocks * BLOCK];
    for line in text.lines().filter(|line| !line.starts_with('#')) {
        let (at, hex) = line.split_once(' ').unwrap();
        let block = &mut image[at.parse::<usize>().unwrap() * BLOCK..][..BLOCK];
        if hex == "P" {
            block.copy_from_slice(&pattern(1, BLOCK));
            continue;
        }
        for (i, byte) in block.iter_mut().take(hex.len() / 2).enumerate() {
            *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
        }
    }
    Fs::open(MemDevice::from_image(image), OpenOptions::default()).unwrap()
}

fn names(fs: &mut Fs<MemDevice>) -> Vec<String> {
    let root = fs.root();
    let mut txn = fs.begin();
    fs.list(Some(&mut txn), &root, None, 4000).unwrap().into_iter().map(|e| e.name).collect()
}

/// Small pools filled before removals needed less room: one node place short
/// of what was asked, so that nothing could be removed.
#[test]
fn a_small_pool_an_older_writer_filled_empties() {
    for (blocks, text) in [(280, include_str!("data/full-v1-280.txt")), (300, include_str!("data/full-v1-300.txt"))] {
        let mut fs = kept(text, blocks);
        sound(&mut fs).unwrap_or_else(|e| panic!("{blocks}: {e}"));
        let names = names(&mut fs);
        assert!(names.len() > 50, "{blocks}: {}", names.len());
        let refused = names.iter().filter(|name| remove(&mut fs, name, Durability::Durable).is_err()).count();
        assert_eq!(refused, 0, "{blocks} blocks, {} files: {:?}", names.len(), fs.info());
        sound(&mut fs).unwrap();
    }
}

// Power cuts, for each of the above, torn writes among them.

/// The files and their sizes.
type State = BTreeMap<String, u64>;

fn state<D: BlockDevice>(fs: &mut Fs<D>) -> State {
    let root = fs.root();
    let mut txn = fs.begin();
    let entries = fs.list(Some(&mut txn), &root, None, 8000).unwrap();
    entries
        .into_iter()
        .map(|entry| {
            let file = fs.lookup(Some(&mut txn), &root, &entry.name).unwrap();
            let size = fs.stat(Some(&mut txn), &file).unwrap().size;
            (entry.name, size)
        })
        .collect()
}

enum Op {
    Remove(String, Durability),
    Append(u64, Durability),
    Checkpoint,
    Pin,
    Unpin,
}

fn mix(mut x: u64) -> u64 {
    x ^= x >> 31;
    x = x.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x ^ (x >> 29)
}

/// Runs `ops` on a pool that holds `image`, cuts the power at every request,
/// with several fates for what was not flushed, and opens what is left. It has
/// to hold a state the run went through, no older than the last durable one,
/// be sound, take a removal, and let every commit be given up without failing.
///
/// `NACRE_CUTS=full` cuts at many more places, for hours in a debug build.
fn cut(context: &str, image: &[u8], ops: &[Op], pinned: bool) {
    let full = std::env::var("NACRE_CUTS").is_ok_and(|depth| depth == "full");
    let (points, fates) = if full { (200, 5) } else { (12, 3) };
    let mut cuts = 0;
    for fua in [true, false] {
        let device = FaultDevice::from_image(image.to_vec()).with_fua(fua);
        let base = device.base().to_vec();
        let mut fs = Fs::open(device, OpenOptions::default()).unwrap();
        // Where in the log, what was there, and whether it was durable.
        let mut seen = vec![(0, state(&mut fs), true)];
        let mut refused = 0;
        for op in ops {
            let done = match op {
                Op::Remove(name, durability) => {
                    let mut txn = fs.begin();
                    let root = fs.root();
                    fs.remove(&mut txn, &root, name).and_then(|()| fs.commit(txn, *durability)).map(drop)
                }
                Op::Append(blocks, durability) => {
                    let mut txn = fs.begin();
                    let root = fs.root();
                    let file = fs.lookup(Some(&mut txn), &root, "long").unwrap();
                    let at = fs.stat(Some(&mut txn), &file).unwrap().size;
                    fs.write(&mut txn, &file, at, &pattern(at, *blocks as usize * BLOCK))
                        .and_then(|()| fs.commit(txn, *durability))
                        .map(drop)
                }
                Op::Checkpoint => fs.checkpoint().map(drop),
                Op::Pin => {
                    let head = fs.head();
                    fs.pin("all", head).and_then(|()| fs.checkpoint()).map(drop)
                }
                Op::Unpin => fs.unpin("all").and_then(|()| fs.checkpoint()).map(drop),
            };
            match done {
                Ok(()) => {}
                Err(Error::NoSpace) => refused += 1,
                Err(error) => panic!("{context}: {error:?}"),
            }
            assert!(!fs.info().failed, "{context}: the pool failed");
            let durable = !fs.durable_pending();
            let now = state(&mut fs);
            seen.push((fs.device().log().len(), now, durable));
        }
        assert!(pinned || refused == 0, "{context}: {refused} refused");
        let log = fs.device().log().to_vec();
        // A long log is cut at so many of its requests, evenly.
        let step = (log.len() / points).max(1);
        for upto in (0..=log.len()).step_by(step).chain([log.len()]) {
            let from = seen.iter().rposition(|(mark, _, durable)| *durable && *mark <= upto).unwrap();
            let to = seen.iter().position(|(mark, _, _)| *mark > upto).unwrap_or(seen.len() - 1);
            for fate in 0..fates {
                let image = crash_image(&base, &log, upto, &mut |at| {
                    let roll = mix(fate << 40 ^ (upto as u64) << 20 ^ at as u64);
                    match (fate, roll % 8) {
                        (0, _) => Fate::Kept,
                        (1, _) => Fate::Lost,
                        (_, 0..=2) => Fate::Kept,
                        (_, 3..=5) => Fate::Lost,
                        (_, 6) => Fate::Prefix(1 + (roll >> 8) as usize % 8),
                        _ => Fate::Mixed(roll),
                    }
                });
                let context = format!("{context}, fua {fua}, cut at {upto} of {}, fate {fate}", log.len());
                let mut fs = Fs::open(MemDevice::from_image(image), OpenOptions::default())
                    .unwrap_or_else(|e| panic!("{context}: does not open: {e:?}"));
                cuts += 1;
                sound(&mut fs).unwrap_or_else(|e| panic!("{context}: {e}"));
                let found = state(&mut fs);
                assert!(seen[from..=to].iter().any(|(_, state, _)| *state == found), "{context}: holds no state of the run");
                // Not every image needs the whole of it.
                if (upto / step) % 7 != 0 {
                    continue;
                }
                let pins = !fs.pins().unwrap().is_empty();
                if let Some(name) = found.keys().find(|name| *name != "long") {
                    let done = remove(&mut fs, name, Durability::Durable);
                    assert!(done.is_ok() || (pins && done == Err(Error::NoSpace)), "{context}: remove: {done:?}");
                }
                if pins {
                    fs.unpin("all").and_then(|()| fs.checkpoint()).unwrap_or_else(|e| panic!("{context}: unpin: {e:?}"));
                }
                for commit in fs.commits().unwrap().iter().map(|c| c.sequence).collect::<Vec<_>>() {
                    let _ = fs.drop_commit(commit);
                    assert!(!fs.info().failed, "{context}: the drop of {commit} failed the pool");
                }
                fs.checkpoint().unwrap_or_else(|e| panic!("{context}: {e:?}"));
                sound(&mut fs).unwrap_or_else(|e| panic!("{context}: after the drops: {e}"));
            }
        }
    }
    println!("{context}: {cuts} cuts");
}

/// Removals of `names`, some durable, with a checkpoint now and then; with a
/// pin, taken away half way.
fn removals(names: &[String], pinned: bool) -> Vec<Op> {
    let mut ops = Vec::new();
    if pinned {
        ops.push(Op::Pin);
    }
    for (i, name) in names.iter().enumerate() {
        if pinned && i == names.len() / 2 {
            ops.push(Op::Unpin);
        }
        let durability = if i % 3 == 0 { Durability::Durable } else { Durability::Atomic };
        ops.push(Op::Remove(name.clone(), durability));
        if i % 7 == 6 {
            ops.push(Op::Checkpoint);
        }
    }
    ops.push(Op::Checkpoint);
    ops
}

#[test]
fn power_cuts_while_a_small_full_pool_empties() {
    for (blocks, text) in [(280, include_str!("data/full-v1-280.txt")), (300, include_str!("data/full-v1-300.txt"))] {
        let mut old = kept(text, blocks);
        let mut new = Fs::format(MemDevice::new(blocks as u64), options()).unwrap();
        let mut n = 0;
        while put(&mut new, &format!("s{n}"), BLOCK, Some(12)).is_ok() {
            n += 1;
        }
        while put(&mut new, &format!("e{n}"), 0, None).is_ok() {
            n += 1;
        }
        new.checkpoint().unwrap();
        for (writer, fs) in [("an older", &mut old), ("this", &mut new)] {
            let names: Vec<String> = names(fs).into_iter().take(40).collect();
            let image = fs.device().image().to_vec();
            for pinned in [false, true] {
                cut(&format!("{blocks} blocks, filled by {writer} writer, pinned {pinned}"), &image, &removals(&names, pinned), pinned);
            }
        }
    }
}

/// Minutes long: `cargo test -p nacre-fs --test rest -- --include-ignored`.
#[test]
#[ignore]
fn power_cuts_where_the_oldest_commit_cannot_be_given_up() {
    let mut fs = Fs::format(MemDevice::new(1024), options()).unwrap();
    let root = fs.root();
    let mut all = Vec::new();
    while all.len() < 6000 {
        let name = format!("e{}", all.len());
        let mut txn = fs.begin();
        if fs.create_file(&mut txn, &root, &name).is_err() || fs.commit(txn, Durability::Atomic).is_err() {
            break;
        }
        all.push(name);
        if all.len() % 20 == 0 {
            fs.checkpoint().unwrap();
        }
    }
    fs.checkpoint().unwrap();
    let count = all.len();
    let order: Vec<String> = (0..count).map(|i| all[i * 7919 % count].clone()).collect();
    // Past where the removals used to stop.
    let at = count * 3140 / 6000;
    for (i, name) in order[..at].iter().enumerate() {
        let _ = remove(&mut fs, name, Durability::Atomic);
        if i % 100 == 99 {
            fs.checkpoint().unwrap();
        }
    }
    fs.checkpoint().unwrap();
    let image = fs.device().image().to_vec();
    for pinned in [false, true] {
        cut(&format!("{count} files, pinned {pinned}"), &image, &removals(&order[at..at + 30], pinned), pinned);
    }
}

/// Minutes long: `cargo test -p nacre-fs --test rest -- --include-ignored`.
#[test]
#[ignore]
fn power_cuts_while_room_is_made_for_an_append() {
    let mut fs = Fs::format(MemDevice::new(4096), options()).unwrap();
    let root = fs.root();
    let mut txn = fs.begin();
    fs.create_file_with(&mut txn, &root, "long", 12).unwrap();
    fs.commit(txn, Durability::Durable).unwrap();
    for _ in 0..60 {
        let mut txn = fs.begin();
        let file = fs.lookup(Some(&mut txn), &root, "long").unwrap();
        let at = fs.stat(Some(&mut txn), &file).unwrap().size;
        fs.write(&mut txn, &file, at, &pattern(at, 50 * BLOCK)).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
    }
    for n in 0..67 {
        put(&mut fs, &format!("f{n}"), 4 * BLOCK, None).unwrap();
    }
    let image = fs.device().image().to_vec();
    for pinned in [false, true] {
        let mut ops = Vec::new();
        if pinned {
            ops.push(Op::Pin);
        }
        ops.extend([Op::Append(1, Durability::Atomic), Op::Append(120, Durability::Atomic), Op::Checkpoint]);
        if pinned {
            ops.push(Op::Unpin);
        }
        ops.extend([Op::Append(20, Durability::Durable), Op::Checkpoint]);
        cut(&format!("append, pinned {pinned}"), &image, &ops, pinned);
    }
}
