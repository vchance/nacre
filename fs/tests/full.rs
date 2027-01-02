//! A nearly full pool that is opened again (format note, sections 7 and 8):
//! the root the opening owes takes no block where there is no room for a tree,
//! and the runs that wait are free once it is flushed, so nothing can be done less than by the instance that
//! filled the pool.

mod common;

use common::{options, pattern, sound};
use nacre_fs::device::BLOCK;
use nacre_fs::format::{DATA_FIRST, RootRecord, SLOTS, UNIT};
use nacre_fs::*;

fn put(fs: &mut Fs<MemDevice>, name: &str, bytes: usize) -> Result<(), Error> {
    let mut txn = fs.begin();
    let root = fs.root();
    let file = fs.create_file(&mut txn, &root, name)?;
    fs.write(&mut txn, &file, 0, &pattern(bytes as u64, bytes))?;
    fs.commit(txn, Durability::Durable).map(drop)
}

fn remove(fs: &mut Fs<MemDevice>, name: &str) -> Result<(), Error> {
    let mut txn = fs.begin();
    let root = fs.root();
    fs.remove(&mut txn, &root, name)?;
    fs.commit(txn, Durability::Durable).map(drop)
}

fn again(fs: &Fs<MemDevice>) -> Fs<MemDevice> {
    Fs::open(MemDevice::from_image(fs.device().image().to_vec()), OpenOptions::default()).unwrap()
}

#[test]
fn a_full_pool_opened_again_at_every_fill_level() {
    let mut levels = 0;
    for ballast in 0..200 {
        let mut fs = Fs::format(MemDevice::new(384), options()).unwrap();
        if ballast > 0 && put(&mut fs, "ballast", ballast * BLOCK).is_err() {
            break;
        }
        let mut files = 0;
        while files < 400 && put(&mut fs, &format!("s{files}"), BLOCK).is_ok() {
            files += 1;
        }
        levels += 1;
        let context = format!("ballast {ballast}, {files} files");
        // Also with a new instance for each of several removals.
        for n in 0..files.min(6) {
            let mut reopened = again(&fs);
            let stayed = remove(&mut fs, &format!("s{n}"));
            let reopened_did = remove(&mut reopened, &format!("s{n}"));
            assert!(!fs.info().failed && !reopened.info().failed, "{context}");
            assert!(stayed.is_err() || reopened_did.is_ok(), "{context}: remove {n}: {reopened_did:?}");
            fs = reopened;
        }
        for _ in 0..3 {
            fs = again(&fs);
            let before = fs.info().sequence;
            fs.checkpoint().unwrap_or_else(|e| panic!("{context}: {e:?}"));
            assert!(fs.info().sequence == before && !fs.durable_pending(), "{context}");
            sound(&mut fs).unwrap_or_else(|e| panic!("{context}: {e}"));
        }
    }
    assert!(levels > 20, "{levels}");
}

/// Taking a pool over writes root slots and no block of the data area, so that
/// a pool without a free block can be taken over and said to be durable. It is
/// not a checkpoint ([`Fs::checkpointed`]), and is done once.
#[test]
fn a_pool_is_taken_over_without_a_block_of_the_data_area() {
    let mut fs = Fs::format(MemDevice::new(384), options()).unwrap();
    let mut n = 0;
    while put(&mut fs, &format!("s{n}"), BLOCK).is_ok() {
        n += 1;
    }
    let image = fs.device().image().to_vec();
    let mut fs = again(&fs);
    assert!(fs.durable_pending() && fs.device().image() == &image[..]);
    let before = fs.info();
    fs.checkpoint().unwrap();
    assert!(!fs.durable_pending());
    // What was due was counted as free before, and is.
    assert_eq!((fs.info(), fs.checkpointed()), (before, 0));
    let data = DATA_FIRST as usize * BLOCK..(384 - DATA_FIRST as usize) * BLOCK;
    let after = fs.device().image().to_vec();
    assert!(after[data.clone()] == image[data] && after != image);
    assert_eq!(fs.written().total(), 18 * BLOCK as u64);
    sound(&mut fs).unwrap();
    fs.checkpoint().unwrap();
    assert!(fs.device().image() == &after[..]);
}

/// The root in the newest slot with a damaged tree: what a pool that was only
/// opened and synced, `quiet` times over, still has to step back to.
#[test]
fn quiet_openings_leave_an_older_tree_to_step_back_to() {
    let mut fs = Fs::format(MemDevice::new(1024), options()).unwrap();
    put(&mut fs, "a", 3 * BLOCK).unwrap();
    put(&mut fs, "b", 3 * BLOCK).unwrap();
    for quiet in 0..=70 {
        let newest = fs.info().sequence;
        let mut image = fs.device().image().to_vec();
        let slot = 1 + (newest % SLOTS) as usize;
        let root = RootRecord::decode(&image[slot * BLOCK..][..BLOCK], true).unwrap().unwrap();
        assert_eq!(root.sequence, newest);
        image[(DATA_FIRST + root.tree.address - UNIT) as usize * BLOCK + 9] ^= 1;
        let context = format!("{quiet} quiet openings");
        let refused = Fs::open(MemDevice::from_image(image.clone()), OpenOptions::default());
        assert!(matches!(refused, Err(Error::OlderRoot { readable, .. }) if readable + 1 == newest), "{context}: {:?}", refused.err());
        let options = OpenOptions { allow_rollback: true, ..OpenOptions::default() };
        let mut older = Fs::open(MemDevice::from_image(image), options).unwrap_or_else(|e| panic!("{context}: {e:?}"));
        let root = older.root();
        assert!(older.lookup(None, &root, "a").is_ok(), "{context}");
        older.checkpoint().unwrap();
        sound(&mut older).unwrap_or_else(|e| panic!("{context}: {e}"));
        // The next quiet opening.
        fs = again(&fs);
        fs.checkpoint().unwrap();
    }
}

/// What a dropped commit frees is recorded at that checkpoint, also when the
/// volume did not change, or a restart forgets it and it has no owner.
#[test]
fn a_dropped_commit_leaves_no_block_without_an_owner_after_a_restart() {
    let mut fs = Fs::format(MemDevice::new(1024), options()).unwrap();
    for n in 0..12 {
        put(&mut fs, &format!("f{n}"), 2 * BLOCK).unwrap();
        remove(&mut fs, &format!("f{n}")).unwrap();
    }
    for round in 0..6 {
        let oldest = fs.commits().unwrap().first().unwrap().sequence;
        fs.drop_commit(oldest).unwrap();
        fs.checkpoint().unwrap();
        fs = again(&fs);
        sound(&mut fs).unwrap_or_else(|e| panic!("round {round}: {e}"));
    }
}

/// On a full pool whose present content is kept, so that a removal frees
/// nothing, each still has room, and leaves the counts right.
#[test]
fn every_removal_on_a_full_pool_has_room_and_leaves_no_block_without_an_owner() {
    let (mut done, mut refused) = (0, 0);
    for ballast in 0..60 {
        let mut fs = Fs::format(MemDevice::new(384), options()).unwrap();
        if ballast > 0 && put(&mut fs, "ballast", ballast * BLOCK).is_err() {
            break;
        }
        let mut files = 0;
        while files < 400 && put(&mut fs, &format!("s{files}"), BLOCK).is_ok() {
            files += 1;
        }
        // While all of this is kept a removal frees nothing, and each needs
        // blocks of its own.
        let head = fs.head();
        if fs.pin("all", head).and_then(|()| fs.checkpoint()).is_err() {
            continue;
        }
        let before = refused;
        for n in (0..files).take_while(|n| *n < 400) {
            fs = again(&fs);
            match remove(&mut fs, &format!("s{n}")) {
                Ok(()) => done += 1,
                Err(Error::NoSpace) => refused += 1,
                Err(e) => panic!("ballast {ballast}, remove {n}: {e:?}"),
            }
            sound(&mut fs).unwrap_or_else(|e| panic!("ballast {ballast}, remove {n}: {e}"));
            if refused > before + 3 {
                break;
            }
        }
    }
    println!("{done} removals done, {refused} refused");
    assert!(done > 1000 && refused == 0);
}

/// A file of one 4 KiB chunk that holds 4 KiB.
fn put_small_chunk(fs: &mut Fs<MemDevice>, name: &str) -> Result<(), Error> {
    let mut txn = fs.begin();
    let root = fs.root();
    let file = fs.create_file_with(&mut txn, &root, name, 12)?;
    fs.write(&mut txn, &file, 0, &pattern(1, BLOCK))?;
    fs.commit(txn, Durability::Durable).map(drop)
}

/// Fills the pool until nothing more is taken, one way of several, and answers
/// the names there are.
fn fill(fs: &mut Fs<MemDevice>, way: usize) -> Vec<String> {
    let mut names = Vec::new();
    let sizes: &[usize] = match way {
        // Small files only.
        0 => &[BLOCK],
        // Empty files: names and records.
        1 => &[0],
        // Large files, then ever smaller ones.
        2 => &[64 * BLOCK, 32 * BLOCK, 16 * BLOCK, 4 * BLOCK, BLOCK],
        // In their records, and mixed.
        3 => &[1500, 5 * BLOCK, 100, 33 * BLOCK],
        4 => &[usize::MAX],
        // One chunk of 4 KiB each.
        _ => &[BLOCK],
    };
    if way == 4 {
        // One file, as long as it gets, a chunk at a time.
        let mut txn = fs.begin();
        let root = fs.root();
        let file = fs.create_file(&mut txn, &root, "one").unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        names.push("one".to_string());
        for size in [32, 8, 1] {
            let mut at = fs.stat(None, &file).unwrap().size;
            loop {
                let mut txn = fs.begin();
                let bytes = pattern(at, size * BLOCK);
                let wrote = fs.write(&mut txn, &file, at, &bytes).and_then(|()| fs.commit(txn, Durability::Durable));
                if wrote.is_err() {
                    break;
                }
                at += bytes.len() as u64;
            }
        }
    }
    let mut smallest = 0;
    let mut n = 0;
    while way != 4 && smallest < sizes.len() && names.len() < 3000 {
        let name = format!("s{n}");
        n += 1;
        // Each size in turn while it fits.
        let size = sizes[if way == 2 { smallest } else { (n + smallest) % sizes.len() }];
        let done = if way >= 5 { put_small_chunk(fs, &name) } else { put(fs, &name, size) };
        match done {
            Ok(()) => names.push(name),
            Err(Error::NoSpace) => smallest += 1,
            Err(error) => panic!("way {way}: {error:?}"),
        }
    }
    // And what is left, in empty files, except in the last way.
    while way != 6 && names.len() < 4000 {
        let name = format!("e{n}");
        n += 1;
        match put(fs, &name, 0) {
            Ok(()) => names.push(name),
            Err(Error::NoSpace) => break,
            Err(error) => panic!("way {way}: {error:?}"),
        }
    }
    assert!(!fs.info().failed);
    names
}

/// Changes a byte of a few blocks that hold the content of files: blocks the
/// drive no longer reads rightly. A removal reads no content.
fn damage_content(fs: &Fs<MemDevice>, few: usize) -> Fs<MemDevice> {
    let mut image = fs.device().image().to_vec();
    let mut left = few;
    for block in image.chunks_mut(BLOCK).skip(DATA_FIRST as usize) {
        if left > 0 && block[..] == pattern(BLOCK as u64, BLOCK)[..] {
            block[7] ^= 1;
            left -= 1;
        }
    }
    Fs::open(MemDevice::from_image(image), OpenOptions::default()).unwrap()
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Then {
    /// Remove one after another.
    Remove,
    /// And open the pool again every few removals.
    Reopen,
    /// With bad blocks in what the files hold.
    Damaged,
    /// With the full pool held by a pin, which is taken away after the first
    /// refusal.
    Pinned,
}

/// What the files hold, in blocks, and one for each file. Their number alone
/// says little: the same space takes many small files or few large ones.
fn held(fs: &mut Fs<MemDevice>, names: &[String]) -> u64 {
    let root = fs.root();
    names
        .iter()
        .map(|name| {
            let mut txn = fs.begin();
            let file = fs.lookup(Some(&mut txn), &root, name).unwrap();
            1 + fs.stat(Some(&mut txn), &file).unwrap().size.div_ceil(BLOCK as u64)
        })
        .sum()
}

/// Fills a pool and removes every file again. Answers what was refused, and
/// whether a pin was made.
fn fill_and_empty(blocks: u64, way: usize, then: Then) -> (Option<String>, bool) {
    let context = format!("{blocks} blocks, way {way}, {then:?}");
    let mut fs = Fs::format(MemDevice::new(blocks), options()).unwrap();
    let mut names = fill(&mut fs, way);
    let went_in = held(&mut fs, &names);
    let mut pinned = false;
    if then == Then::Pinned {
        // A pool filled to the last block may refuse a pin: then with as few
        // files less as it takes.
        for _ in 0..=names.len() / 2 {
            let head = fs.commits().unwrap().last().unwrap().sequence;
            match fs.pin("all", head) {
                Ok(()) => {
                    fs.checkpoint().unwrap_or_else(|e| panic!("{context}: after the pin: {e:?}"));
                    pinned = true;
                    break;
                }
                Err(Error::NoSpace) => {}
                Err(error) => panic!("{context}: the pin: {error:?}"),
            }
            let name = names.pop().unwrap();
            remove(&mut fs, &name).unwrap_or_else(|e| panic!("{context}: {name} removed for a pin: {e:?}"));
            fs.checkpoint().unwrap();
        }
        assert!(!fs.info().failed, "{context}");
    }
    let made = pinned;
    if then == Then::Damaged {
        fs = damage_content(&fs, 3);
    }
    let mut refused = 0;
    let mut first = None;
    for (n, name) in names.iter().enumerate() {
        if then == Then::Reopen && n % 5 == 4 {
            fs = again(&fs);
        }
        match remove(&mut fs, name) {
            Ok(()) => continue,
            Err(Error::NoSpace) => {}
            Err(error) => panic!("{context}: removal {n}: {error:?}"),
        }
        if pinned {
            // What is pinned is not given up: that may refuse a removal,
            // and the pin can always be taken away.
            pinned = false;
            fs.unpin("all").and_then(|()| fs.checkpoint().map(drop)).unwrap_or_else(|e| panic!("{context}: unpin: {e:?}"));
            if remove(&mut fs, name).is_ok() {
                continue;
            }
        }
        refused += 1;
        first.get_or_insert(n);
    }
    assert!(!fs.info().failed, "{context}");
    if pinned {
        fs.unpin("all").unwrap_or_else(|e| panic!("{context}: unpin at the end: {e:?}"));
    }
    fs.checkpoint().unwrap_or_else(|e| panic!("{context}: {e:?}"));
    if then != Then::Damaged {
        sound(&mut fs).unwrap_or_else(|e| panic!("{context}: {e}"));
    }
    // And the space is there again: as much goes in as before, about.
    // (A pool that held next to nothing is at the edge of holding anything.)
    if refused == 0 && then == Then::Remove && way != 4 && names.len() >= 8 {
        for name in fs.commits().unwrap().iter().map(|c| c.sequence).collect::<Vec<_>>() {
            let _ = fs.drop_commit(name);
        }
        let again = fill(&mut fs, way);
        let now = held(&mut fs, &again);
        assert!(now * 4 >= went_in * 3, "{context}: {went_in} blocks went in, then {now}");
    }
    ((refused > 0).then(|| format!("{context}: {refused} of {} removals refused, the first is number {first:?}; {:?}", names.len(), fs.info())), made)
}

fn empties(sizes: &[u64]) {
    let mut worst = Vec::new();
    for &blocks in sizes {
        let mut pins = 0;
        for way in 0..7 {
            for then in [Then::Remove, Then::Reopen, Then::Damaged, Then::Pinned] {
                let (refused, pinned) = fill_and_empty(blocks, way, then);
                worst.extend(refused);
                pins += u64::from(pinned);
            }
        }
        println!("{blocks} blocks: {pins} of 7 were pinned");
        assert!(pins >= 6, "{blocks} blocks: {pins} of 7 were pinned, the others are no case with a pin");
    }
    assert!(worst.is_empty(), "{:#?}", worst);
}

#[test]
fn every_removal_succeeds_on_a_full_pool() {
    let sizes: &[u64] = &[256, 280, 300, 384, 512];
    empties(if common::short() { &sizes[..3] } else { sizes });
}

/// Minutes long, in release: `cargo test --release -p nacre-fs --test full --
/// --ignored`.
#[test]
#[ignore]
fn every_removal_succeeds_on_a_full_pool_of_more_sizes() {
    empties(&[640, 768, 1000, 1024, 2048, 4096]);
}

/// Dropping the commits around a pin leaves a removed file's version with a
/// death no kept commit has: the checker knows it only as between two.
#[test]
fn check_after_the_commits_around_a_pin_are_dropped() {
    for (files, removed) in [(2, 1), (5, 3), (30, 10)] {
        let mut fs = Fs::format(MemDevice::new(4096), options()).unwrap();
        let root = fs.root();
        for n in 0..files {
            let mut txn = fs.begin();
            let f = fs.create_file(&mut txn, &root, &format!("f{n}")).unwrap();
            fs.write(&mut txn, &f, 0, &vec![1; BLOCK]).unwrap();
            fs.commit(txn, Durability::Durable).unwrap();
        }
        let head = fs.commits().unwrap().last().unwrap().sequence;
        fs.pin("all", head).unwrap();
        fs.checkpoint().unwrap();
        for n in 0..removed {
            let mut txn = fs.begin();
            fs.remove(&mut txn, &root, &format!("f{n}")).unwrap();
            fs.commit(txn, Durability::Durable).unwrap();
        }
        sound(&mut fs).unwrap_or_else(|e| panic!("{files}: before drops: {e}"));
        let commits: Vec<u64> = fs.commits().unwrap().iter().map(|c| c.sequence).collect();
        for c in commits {
            let done = fs.drop_commit(c);
            fs.checkpoint().unwrap();
            sound(&mut fs).unwrap_or_else(|e| panic!("{files}: after drop of {c} (pin {head}) {done:?}: {e}"));
        }
    }
}

/// One file of 4 KiB chunks, `chunks` long as far as it fits, and the rest of
/// the pool filled with other files, whose names are answered. With `holes` every
/// hundredth chunk is never written.
fn long_file_in_a_full_pool(blocks: u64, chunks: u64, holes: bool) -> (Fs<MemDevice>, Handle, Vec<String>) {
    let mut fs = Fs::format(MemDevice::new(blocks), options()).unwrap();
    let root = fs.root();
    let mut txn = fs.begin();
    let file = fs.create_file_with(&mut txn, &root, "long", 12).unwrap();
    fs.commit(txn, Durability::Durable).unwrap();
    let mut at = 0;
    while at < chunks {
        let n = (chunks - at).min(50);
        let hole = u64::from(holes && at % APART == 0);
        let mut txn = fs.begin();
        fs.write(&mut txn, &file, (at + hole) * BLOCK as u64, &pattern(at, (n - hole) as usize * BLOCK)).unwrap();
        if fs.commit(txn, Durability::Durable).is_err() {
            break;
        }
        at += n;
    }
    let mut names = Vec::new();
    let mut size = 64 * BLOCK;
    while size >= BLOCK {
        let name = format!("fill{}", names.len());
        match put(&mut fs, &name, size) {
            Ok(()) => names.push(name),
            Err(Error::NoSpace) => size /= 2,
            Err(error) => panic!("{error:?}"),
        }
    }
    (fs, file, names)
}

/// A change to a long file, where there is hardly room for its nodes: done or
/// refused.
#[test]
fn a_change_to_a_long_file_in_a_full_pool_never_fails_the_pool() {
    let pools: &[(u64, u64)] = &[(2048, 1500), (4096, 2000), (4096, 3000)];
    for &(blocks, chunks) in if common::short() { &pools[..1] } else { pools } {
        let (mut fs, file, names) = long_file_in_a_full_pool(blocks, chunks, false);
        let size = fs.stat(None, &file).unwrap().size;
        for new in [size - BLOCK as u64, size + BLOCK as u64] {
            let mut txn = fs.begin();
            let done = fs.truncate(&mut txn, &file, new).and_then(|()| fs.commit(txn, Durability::Durable));
            assert!(matches!(done, Ok(_) | Err(Error::NoSpace)) && !fs.info().failed, "{blocks}, {chunks}: {new}: {done:?}");
        }
        // With the other files gone there is room for all of it.
        for name in &names {
            remove(&mut fs, name).unwrap_or_else(|e| panic!("{blocks}, {chunks}: {name}: {e:?}"));
        }
        let mut txn = fs.begin();
        fs.truncate(&mut txn, &file, BLOCK as u64).unwrap();
        fs.commit(txn, Durability::Durable).unwrap_or_else(|e| panic!("{blocks}, {chunks}: the cut: {e:?} {:?}", fs.info()));
        remove(&mut fs, "long").unwrap_or_else(|e| panic!("{blocks}, {chunks}: the removal: {e:?}"));
        fs.checkpoint().unwrap();
        sound(&mut fs).unwrap_or_else(|e| panic!("{blocks}, {chunks}: {e}"));
    }
}

/// From one chunk to the next that is changed: there is another leaf between them.
const APART: u64 = 100;

/// Commits that are not durable, each to a chunk in another leaf of the tree,
/// where there is little room: the leaves are copied only when the checkpoint
/// writes the chunks, and whoever lets such a commit in has to count them.
/// Chunks that are written over, and chunks that were never there: those add
/// items, and a full leaf splits. One commit for each, and one for all.
#[test]
fn commits_to_many_leaves_leave_room_for_their_checkpoint() {
    let (blocks, chunks) = if common::short() { (4096, 2800) } else { (8192, 6000) };
    for (holes, each) in [(false, 1), (true, 1), (false, 1000), (true, 1000)] {
        let (full, file, names) = long_file_in_a_full_pool(blocks, chunks, holes);
        let mut fs = again(&full);
        let size = fs.stat(None, &file).unwrap().size / BLOCK as u64;
        let places: Vec<u64> = (0..size).step_by(APART as usize).collect();
        let mut let_in = 0;
        for gone in 0..=names.len() {
            let mut fs = again(&full);
            for name in names.iter().rev().take(gone) {
                remove(&mut fs, name).unwrap();
            }
            let context = format!("holes {holes}, {each} in a commit, {gone} files gone, {} free", fs.info().free_blocks);
            let mut done = 0;
            for some in places.chunks(each) {
                let mut txn = fs.begin();
                for &at in some {
                    fs.write(&mut txn, &file, at * BLOCK as u64, &pattern(at + 7, BLOCK)).unwrap();
                }
                match fs.commit(txn, Durability::Atomic) {
                    Ok(_) => done += some.len(),
                    Err(Error::NoSpace) => break,
                    Err(error) => panic!("{context}: after {done}: {error:?}"),
                }
            }
            fs.checkpoint().unwrap_or_else(|e| panic!("{context}: the checkpoint of {done} changes: {e:?}"));
            let mut fs = again(&fs);
            for &at in &places[..done] {
                assert!(fs.read(None, &file, at * BLOCK as u64, BLOCK).unwrap() == pattern(at + 7, BLOCK), "{context}: {at}, {done} changed");
            }
            sound(&mut fs).unwrap_or_else(|e| panic!("{context}: {e}"));
            let_in = let_in.max(done);
        }
        assert!(let_in == places.len(), "holes {holes}: {let_in} of {}", places.len());
    }
}

/// What a commit that is not durable costs, where there is room: 4 KiB written
/// over, each in another place of a large file, and 4 KiB at the end of one.
/// The best of some rounds, the checkpoints not counted.
#[test]
#[ignore = "a measurement"]
fn what_a_small_commit_costs() {
    let mut fs = Fs::format(MemDevice::new(40_000), options()).unwrap();
    let root = fs.root();
    let mut txn = fs.begin();
    let file = fs.create_file_with(&mut txn, &root, "long", 12).unwrap();
    fs.write(&mut txn, &file, 0, &pattern(1, 8000 * BLOCK)).unwrap();
    fs.commit(txn, Durability::Durable).unwrap();
    let data = pattern(2, BLOCK);
    for (what, apart) in [("over", 97), ("at the end", 0)] {
        let mut best = u128::MAX;
        for round in 0..12 {
            let start = std::time::Instant::now();
            for n in 0..256 {
                let at = if apart == 0 { fs.stat(None, &file).unwrap().size } else { (n * apart + round) % 8000 * BLOCK as u64 };
                let mut txn = fs.begin();
                fs.write(&mut txn, &file, at, &data).unwrap();
                fs.commit(txn, Durability::Atomic).unwrap();
            }
            best = best.min(start.elapsed().as_nanos() / 256);
            let start = std::time::Instant::now();
            fs.checkpoint().unwrap();
            if round == 11 {
                println!("4 KiB {what}: {best} ns a commit at best; the checkpoint of 256: {} ns", start.elapsed().as_nanos());
            }
        }
    }
}

/// Removals that are not durable, with a checkpoint now and then: what waits
/// for it must not take what the checkpoint needs.
#[test]
fn removals_in_batches_never_fail_a_full_pool() {
    for (blocks, count, every) in [(896, 5000, 200), (1024, 6000, 200)] {
        let context = format!("{blocks} blocks, every {every}");
        let mut fs = Fs::format(MemDevice::new(blocks), options()).unwrap();
        let root = fs.root();
        let mut names = Vec::new();
        while names.len() < count {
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
        let mut size = 64 * BLOCK;
        let mut n = 0;
        while size >= BLOCK {
            n += 1;
            if put(&mut fs, &format!("fill{n}"), size).is_err() {
                size /= 2;
            }
        }
        let mut refused = 0;
        for n in 0..names.len() {
            let mut txn = fs.begin();
            // Here and there, so that many leaves change.
            fs.remove(&mut txn, &root, &names[n * 97 % names.len()]).unwrap();
            match fs.commit(txn, Durability::Atomic) {
                Ok(_) => {}
                Err(Error::NoSpace) => refused += 1,
                Err(error) => panic!("{context}: removal {n}: {error:?}"),
            }
            assert!(!fs.info().failed, "{context}: the pool failed at removal {n}");
            if n % every == every - 1 {
                fs.checkpoint().unwrap_or_else(|e| panic!("{context}: checkpoint at removal {n}: {e:?}"));
            }
        }
        // A rare one may be refused; it does not stay so.
        assert!(refused < 5, "{context}: {refused} of {} refused", names.len());
        fs.checkpoint().unwrap();
        sound(&mut fs).unwrap_or_else(|e| panic!("{context}: {e}"));
    }
}

/// Versions that died between a pinned commit and later ones: with the commits
/// between dropped, no kept commit has the number of their death.
#[test]
fn check_after_the_commits_between_versions_are_dropped() {
    let mut fs = Fs::format(MemDevice::new(4096), options()).unwrap();
    let root = fs.root();
    let mut txn = fs.begin();
    let file = fs.create_file(&mut txn, &root, "f").unwrap();
    fs.write(&mut txn, &file, 0, &pattern(0, 3 * BLOCK)).unwrap();
    fs.commit(txn, Durability::Durable).unwrap();
    let head = fs.commits().unwrap().last().unwrap().sequence;
    fs.pin("p", head).unwrap();
    fs.checkpoint().unwrap();
    for n in 1..5 {
        let mut txn = fs.begin();
        fs.write(&mut txn, &file, 0, &pattern(n, 3 * BLOCK)).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
    }
    let commits: Vec<u64> = fs.commits().unwrap().iter().map(|c| c.sequence).collect();
    for c in commits {
        let done = fs.drop_commit(c);
        fs.checkpoint().unwrap();
        sound(&mut fs).unwrap_or_else(|e| panic!("after drop of {c} (pin {head}) {done:?}: {e}"));
    }
}

/// A full pool whose free space is to be places of 4 blocks with something
/// between them: `gaps` files of 4 blocks, one block after each, `small` files of
/// 3 blocks, no older version, and the rest filled. Each gap that is removed is
/// such a place.
fn gaps_in_a_full_pool(blocks: u64, gaps: u64, small: u64) -> Fs<MemDevice> {
    gaps_beside_a_long_file(blocks, gaps, small, 0)
}

/// The same with a file `long` of so many chunks of 4 KiB, written from its
/// start to its end, which leaves the leaves that name them half full.
fn gaps_beside_a_long_file(blocks: u64, gaps: u64, small: u64, long: u64) -> Fs<MemDevice> {
    let mut fs = Fs::format(MemDevice::new(blocks), options()).unwrap();
    let root = fs.root();
    if long != 0 {
        let mut txn = fs.begin();
        let file = fs.create_file_with(&mut txn, &root, "long", 12).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        for from in (0..long).step_by(100) {
            let mut txn = fs.begin();
            let count = (long - from).min(100) as usize;
            fs.write(&mut txn, &file, from * BLOCK as u64, &pattern(from, count * BLOCK)).unwrap();
            fs.commit(txn, Durability::Durable).unwrap();
        }
    }
    let mut make = |names: &mut dyn Iterator<Item = (String, usize)>| {
        let mut txn = fs.begin();
        for (name, size) in names {
            let file = fs.create_file(&mut txn, &root, &name).unwrap();
            fs.write(&mut txn, &file, 0, &pattern(size as u64, size)).unwrap();
        }
        fs.commit(txn, Durability::Durable).unwrap();
    };
    make(&mut (0..small).map(|n| (format!("small{n}"), 3 * BLOCK)));
    for from in (0..gaps).step_by(20) {
        make(&mut (from..gaps.min(from + 20)).flat_map(|n| [(format!("gap{n}"), 4 * BLOCK), (format!("sep{n}"), BLOCK)]));
    }
    let (mut n, mut size) = (0, 64 * BLOCK);
    while size >= BLOCK {
        match put(&mut fs, &format!("fill{n}"), size) {
            Ok(()) => n += 1,
            // What was held by older versions, and what waits, is filled too.
            Err(Error::NoSpace) => {
                let old: Vec<u64> = fs.commits().unwrap().iter().map(|commit| commit.sequence).filter(|&commit| commit != fs.head()).collect();
                for commit in old {
                    fs.drop_commit(commit).unwrap();
                }
                size /= 2;
            }
            Err(error) => panic!("{error:?}"),
        }
    }
    fs
}

/// Files of 3 blocks written over, each in a commit that is not durable, where
/// the free space is places of 4 blocks: the block that is left of each is of no
/// use to the next, nor to a node.
#[test]
fn small_runs_in_small_places_leave_room_for_their_checkpoint() {
    const SMALL: u64 = 128;
    let full = gaps_in_a_full_pool(4200, 400, SMALL);
    let (mut all, mut refused, mut early) = (0, 0, 0);
    for gone in (20..=400).step_by(if common::short() { 20 } else { 4 }) {
        let mut fs = again(&full);
        for n in 0..gone {
            remove(&mut fs, &format!("gap{n}")).unwrap();
        }
        let old: Vec<u64> = fs.commits().unwrap().iter().map(|commit| commit.sequence).filter(|&commit| commit != fs.head()).collect();
        for commit in old {
            fs.drop_commit(commit).unwrap();
        }
        fs.checkpoint().unwrap();
        let context = format!("{gone} gaps, {} free", fs.info().free_blocks);
        let root = fs.root();
        let before = fs.info().sequence;
        let mut done = 0;
        for n in 0..SMALL {
            let mut txn = fs.begin();
            let file = fs.lookup(None, &root, &format!("small{n}")).unwrap();
            fs.write(&mut txn, &file, 0, &pattern(n + 7, 3 * BLOCK)).unwrap();
            match fs.commit(txn, Durability::Atomic) {
                Ok(_) => done += 1,
                Err(Error::NoSpace) => break,
                Err(error) => panic!("{context}: after {done}: {error:?}"),
            }
        }
        early += u64::from(fs.info().sequence != before);
        fs.checkpoint().unwrap_or_else(|e| panic!("{context}: the checkpoint of {done} changes: {e:?}"));
        let mut fs = again(&fs);
        let root = fs.root();
        for n in 0..done {
            let file = fs.lookup(None, &root, &format!("small{n}")).unwrap();
            assert!(fs.read(None, &file, 0, 3 * BLOCK).unwrap() == pattern(n + 7, 3 * BLOCK), "{context}: small{n} of {done}");
        }
        sound(&mut fs).unwrap_or_else(|e| panic!("{context}: {e}"));
        all += u64::from(done == SMALL);
        refused += u64::from(done < SMALL);
    }
    // Where the room does not hold them all, a checkpoint between two of them
    // makes what the first ones replaced free, or one is refused.
    println!("{all} took all changes, {refused} refused one, {early} made a checkpoint before the last");
    assert!(all > early && early + refused > 0, "{all} took all changes, {refused} refused one, {early} early");
}

/// A chunk of 4 KiB written over in leaf after leaf of a large file, each in a
/// commit that is not durable, where the free space is places of 4 blocks. Each
/// takes a leaf along. Were a place taken for a chunk, then for its leaf, then for
/// the next chunk, each would begin a place of its own, and what is left of a
/// chunk's would be of no use to a leaf.
#[test]
fn small_chunks_in_many_leaves_leave_room_for_their_checkpoint() {
    const LEAVES: u64 = 150;
    // About what a leaf names that was filled from one side.
    const APART: u64 = 70;
    let full = gaps_beside_a_long_file(15_500, 360, 0, LEAVES * APART);
    let (mut all, mut refused, mut early) = (0, 0, 0);
    for gone in (40..=360).step_by(if common::short() { 10 } else { 2 }) {
        let mut fs = again(&full);
        for n in 0..gone {
            remove(&mut fs, &format!("gap{n}")).unwrap();
        }
        let old: Vec<u64> = fs.commits().unwrap().iter().map(|commit| commit.sequence).filter(|&commit| commit != fs.head()).collect();
        for commit in old {
            fs.drop_commit(commit).unwrap();
        }
        fs.checkpoint().unwrap();
        let context = format!("{gone} gaps, {} free", fs.info().free_blocks);
        let root = fs.root();
        let file = fs.lookup(None, &root, "long").unwrap();
        let before = fs.info().sequence;
        let mut done = 0;
        for n in 0..LEAVES {
            let mut txn = fs.begin();
            fs.write(&mut txn, &file, n * APART * BLOCK as u64, &pattern(n + 7, BLOCK)).unwrap();
            match fs.commit(txn, Durability::Atomic) {
                Ok(_) => done += 1,
                Err(Error::NoSpace) => break,
                Err(error) => panic!("{context}: after {done}: {error:?}"),
            }
        }
        early += u64::from(fs.info().sequence != before);
        fs.checkpoint().unwrap_or_else(|e| panic!("{context}: the checkpoint of {done} changes: {e:?}"));
        let mut fs = again(&fs);
        let root = fs.root();
        let file = fs.lookup(None, &root, "long").unwrap();
        for n in 0..done {
            assert!(fs.read(None, &file, n * APART * BLOCK as u64, BLOCK).unwrap() == pattern(n + 7, BLOCK), "{context}: {n} of {done}");
        }
        sound(&mut fs).unwrap_or_else(|e| panic!("{context}: {e}"));
        all += u64::from(done == LEAVES);
        refused += u64::from(done < LEAVES);
    }
    println!("{all} took all changes, {refused} refused one, {early} made a checkpoint before the last");
    assert!(all > early && early + refused > 0, "{all} took all changes, {refused} refused one, {early} early");
}

/// Pins, pins removed and the retention set, on a pool with hardly any room and
/// with changes that wait: done or refused, and the next checkpoint has its room.
/// Once made one by one between checkpoints, and once all before one.
#[test]
fn pins_in_a_full_pool_leave_room_for_the_checkpoint() {
    let full = gaps_in_a_full_pool(4200, 100, 20);
    let (mut made, mut refused) = (0, 0);
    for gone in [0, 1, 5, 20, 60] {
        for each in [1, 7, usize::MAX] {
            let mut fs = again(&full);
            for n in 0..gone {
                remove(&mut fs, &format!("gap{n}")).unwrap();
            }
            let context = format!("{gone} gaps, {each} to a checkpoint, {} free", fs.info().free_blocks);
            // What waits is let in up to the edge.
            let root = fs.root();
            for n in 0..20 {
                let mut txn = fs.begin();
                let file = fs.lookup(None, &root, &format!("small{n}")).unwrap();
                fs.write(&mut txn, &file, 0, &pattern(n + 7, 3 * BLOCK)).unwrap();
                match fs.commit(txn, Durability::Atomic) {
                    Ok(_) => {}
                    Err(Error::NoSpace) => break,
                    Err(error) => panic!("{context}: {error:?}"),
                }
            }
            let head = fs.head();
            // Names all over the table, and long, so that it grows.
            let name = |n: usize| format!("{:03}{}", n * 389 % 1000, "x".repeat(200));
            let mut pins = 0;
            for n in 0..1000 {
                match fs.pin(&name(n), head) {
                    Ok(()) => pins += 1,
                    Err(Error::NoSpace) => {
                        refused += 1;
                        break;
                    }
                    Err(error) => panic!("{context}: pin {n}: {error:?}"),
                }
                if n % each == each - 1 {
                    fs.checkpoint().unwrap_or_else(|e| panic!("{context}: the checkpoint after pin {n}: {e:?}"));
                }
            }
            fs.checkpoint().unwrap_or_else(|e| panic!("{context}: the checkpoint after {pins} pins: {e:?}"));
            sound(&mut fs).unwrap_or_else(|e| panic!("{context}: {pins} pins: {e}"));
            // What takes away is never refused for room.
            for n in 0..pins {
                fs.unpin(&name(n)).unwrap_or_else(|e| panic!("{context}: unpin {n} of {pins}: {e:?}"));
                fs.set_retention(Retention::DEFAULT).unwrap_or_else(|e| panic!("{context}: the retention after unpin {n}: {e:?}"));
                if n % each == each - 1 {
                    fs.checkpoint().unwrap_or_else(|e| panic!("{context}: the checkpoint after unpin {n} of {pins}: {e:?}"));
                }
            }
            fs.checkpoint().unwrap_or_else(|e| panic!("{context}: the last checkpoint: {e:?}"));
            assert_eq!(fs.pins().unwrap().len(), 0);
            sound(&mut fs).unwrap_or_else(|e| panic!("{context}: {e}"));
            made += pins;
        }
    }
    println!("{made} pins made, {refused} times one was refused");
    assert!(made > 0);
}

/// Old versions fill a volume that is in use, up to what is kept back. A pin finds
/// room in it as a write does, by giving up the oldest of them, and never the one
/// that it names.
#[test]
fn a_pin_finds_room_where_old_versions_fill_the_volume() {
    let mut fs = Fs::format(MemDevice::new(2048), options()).unwrap();
    let root = fs.root();
    put(&mut fs, "f", 20 * BLOCK).unwrap();
    let write = |fs: &mut Fs<MemDevice>, n: u64| {
        let mut txn = fs.begin();
        let file = fs.lookup(Some(&mut txn), &root, "f").unwrap();
        fs.write(&mut txn, &file, 0, &pattern(n, 20 * BLOCK)).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
    };
    let mut n = 0;
    for round in 0..4 {
        // Until a write has given versions up, and a little further each time.
        let before = fs.info().given_up_for_room;
        while fs.info().given_up_for_room == before {
            write(&mut fs, n);
            n += 1;
        }
        for _ in 0..round {
            write(&mut fs, n);
            n += 1;
        }
        // The oldest, which is the next that would be given up.
        let pinned: Vec<u64> = fs.pins().unwrap().into_iter().map(|(_, sequence)| sequence).collect();
        let oldest = fs.commits().unwrap().iter().map(|c| c.sequence).find(|c| !pinned.contains(c)).unwrap();
        // Its names, long ones, take what is left, until one of them has to find room.
        let before = fs.info().given_up_for_room;
        let mut pins = 0;
        while fs.info().given_up_for_room == before {
            assert!(pins < 20_000, "round {round}: no pin had to find room: {:?}", fs.info());
            fs.pin(&format!("{round}-{pins}{}", "x".repeat(200)), oldest).unwrap_or_else(|e| panic!("round {round}, pin {pins}: {e:?}, {:?}", fs.info()));
            pins += 1;
            if pins % 50 == 0 {
                fs.checkpoint().unwrap();
            }
        }
        fs.checkpoint().unwrap();
        assert!(fs.commits().unwrap().iter().any(|c| c.sequence == oldest), "round {round}: the pinned one was given up");
        sound(&mut fs).unwrap();
        // The next round has the room again.
        for pin in 1..pins {
            fs.unpin(&format!("{round}-{pin}{}", "x".repeat(200))).unwrap();
        }
    }
    assert_eq!(fs.pins().unwrap().len(), 4);
}
