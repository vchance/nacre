//! A kept (never-purge) file: it is not removed, and no version of it is given
//! up, from before the mark or after, until the mark is taken away.

mod common;
use common::{fresh, sound, stamp, with};
use nacre_fs::device::{Fate, FaultDevice, MemDevice, crash_image};
use nacre_fs::*;

type Pool = Fs<MemDevice>;

/// The checker takes a pool with nothing unsaved.
fn saved_and_sound(fs: &mut Pool) {
    fs.checkpoint().unwrap();
    sound(fs).unwrap();
}

fn put(fs: &mut Pool, name: &str, byte: u8, len: usize) -> Result<Handle, Error> {
    let root = fs.root();
    with(fs, Durability::Durable, |fs, t| {
        let file = match fs.lookup(Some(t), &root, name) {
            Ok(file) => file,
            Err(Error::NotFound) => fs.create_file_with(t, &root, name, 12)?,
            Err(error) => return Err(error),
        };
        fs.write(t, &file, 0, &vec![byte; len])?;
        Ok(file)
    })
}

fn mark(fs: &mut Pool, file: &Handle, on: bool) -> Result<(), Error> {
    with(fs, Durability::Durable, |fs, t| fs.set_never_purge(t, file, on))
}

fn remove(fs: &mut Pool, name: &str) -> Result<(), Error> {
    let root = fs.root();
    with(fs, Durability::Durable, |fs, t| fs.remove(t, &root, name))
}

fn head(fs: &mut Pool) -> u64 {
    fs.commits().unwrap().last().unwrap().sequence
}

#[test]
fn versions_from_before_the_mark_are_held_until_it_is_taken_away() {
    let mut fs = fresh(2048);
    let file = put(&mut fs, "deed", 1, 9000).unwrap();
    let first = head(&mut fs);
    put(&mut fs, "deed", 2, 9000).unwrap();
    let second = head(&mut fs);
    mark(&mut fs, &file, true).unwrap();
    put(&mut fs, "deed", 3, 9000).unwrap();
    put(&mut fs, "other", 4, 100).unwrap();
    assert_eq!(fs.drop_commit(first), Err(Error::NeverPurge));
    assert_eq!(fs.drop_commit(second), Err(Error::NeverPurge));

    // Without the right to the history the mark stays.
    let writer = file.derive(Rights::READ.with(Rights::WRITE));
    assert_eq!(mark(&mut fs, &writer, false), Err(Error::Denied));
    mark(&mut fs, &writer.derive(Rights::READ), false).unwrap_err();
    assert_eq!(fs.drop_commit(first), Err(Error::NeverPurge));
    mark(&mut fs, &file.derive(Rights::WRITE.with(Rights::HISTORY)), false).unwrap();
    fs.drop_commit(first).unwrap();
    fs.drop_commit(second).unwrap();
    saved_and_sound(&mut fs);
}

#[test]
fn a_kept_file_is_not_removed_and_not_shortened_for_it() {
    let mut fs = fresh(2048);
    let root = fs.root();
    let file = put(&mut fs, "deed", 1, 40_000).unwrap();
    mark(&mut fs, &file, true).unwrap();
    assert_eq!(remove(&mut fs, "deed"), Err(Error::NeverPurge));
    assert!(fs.cuts_of_removed(None, &root, "deed", 64).unwrap().is_none());
    // Inside a transaction with others it is refused too, and the rest stands.
    put(&mut fs, "other", 2, 100).unwrap();
    with(&mut fs, Durability::Durable, |fs, t| {
        fs.remove(t, &root, "other")?;
        assert_eq!(fs.remove(t, &root, "deed"), Err(Error::NeverPurge));
        Ok(())
    })
    .unwrap();
    // Nothing takes its name: a rename replaces nothing.
    put(&mut fs, "new", 3, 100).unwrap();
    assert_eq!(with(&mut fs, Durability::Durable, |fs, t| fs.rename(t, &root, "new", &root, "deed")), Err(Error::Exists));
    // Its content changes, it moves, and a second name may go.
    put(&mut fs, "deed", 4, 100).unwrap();
    with(&mut fs, Durability::Durable, |fs, t| fs.link(t, &file, &root, "again")).unwrap();
    remove(&mut fs, "deed").unwrap();
    assert_eq!(remove(&mut fs, "again"), Err(Error::NeverPurge));
    with(&mut fs, Durability::Durable, |fs, t| fs.rename(t, &root, "again", &root, "moved")).unwrap();
    mark(&mut fs, &file, false).unwrap();
    remove(&mut fs, "moved").unwrap();
    saved_and_sound(&mut fs);
}

#[test]
fn what_was_kept_is_given_up_after_the_mark_goes_and_then_the_file() {
    let mut fs = fresh(2048);
    let file = put(&mut fs, "deed", 1, 9000).unwrap();
    mark(&mut fs, &file, true).unwrap();
    let marked = head(&mut fs);
    put(&mut fs, "deed", 2, 9000).unwrap();
    assert_eq!(fs.drop_commit(marked), Err(Error::NeverPurge));
    mark(&mut fs, &file, false).unwrap();
    remove(&mut fs, "deed").unwrap();
    fs.drop_commit(marked).unwrap();
    saved_and_sound(&mut fs);
}

/// Every commit but the newest can be given up.
fn nothing_is_held(fs: &mut Pool) {
    let newest = head(fs);
    for commit in fs.commits().unwrap() {
        if commit.sequence != newest {
            fs.drop_commit(commit.sequence).unwrap();
        }
    }
    saved_and_sound(fs);
}

/// The commit that says the mark was taken away may itself be given up: a
/// file that is gone holds nothing by the marks of its older versions.
#[test]
fn a_removed_file_holds_nothing() {
    let mut fs = fresh(2048);
    let file = put(&mut fs, "deed", 1, 9000).unwrap();
    mark(&mut fs, &file, true).unwrap();
    put(&mut fs, "deed", 2, 9000).unwrap();
    mark(&mut fs, &file, false).unwrap();
    let off = head(&mut fs);
    remove(&mut fs, "deed").unwrap();
    fs.drop_commit(off).unwrap();
    nothing_is_held(&mut fs);
}

/// The same with the mark taken away and the file removed between two
/// checkpoints, so that no kept commit has it without the mark.
#[test]
fn a_file_unmarked_and_removed_at_once_holds_nothing() {
    let mut fs = fresh(2048);
    let root = fs.root();
    let file = put(&mut fs, "deed", 1, 9000).unwrap();
    mark(&mut fs, &file, true).unwrap();
    put(&mut fs, "deed", 2, 9000).unwrap();
    with(&mut fs, Durability::Atomic, |fs, t| {
        fs.set_never_purge(t, &file, false)?;
        fs.remove(t, &root, "deed")
    })
    .unwrap();
    put(&mut fs, "other", 3, 100).unwrap();
    nothing_is_held(&mut fs);
}

/// Retention keeps the newest commit of an interval: the marked version of
/// an earlier one stays, and the commit between the mark's going and the
/// removal does not.
#[test]
fn retention_leaves_nothing_held_of_a_removed_file() {
    let mut fs = fresh(2048);
    fs.set_time(stamp(100));
    let file = put(&mut fs, "deed", 1, 9000).unwrap();
    mark(&mut fs, &file, true).unwrap();
    fs.set_time(stamp(150));
    put(&mut fs, "deed", 2, 9000).unwrap();
    fs.set_time(stamp(210));
    mark(&mut fs, &file, false).unwrap();
    let off = head(&mut fs);
    fs.set_time(stamp(220));
    remove(&mut fs, "deed").unwrap();
    fs.set_time(stamp(400));
    put(&mut fs, "other", 3, 100).unwrap();
    let none = Tier { age: 0, interval: 0 };
    fs.set_retention(Retention([Tier { age: 1_000_000, interval: 100 }, none, none, none])).unwrap();
    let pass = fs.apply_retention(WallClock::Confirmed(500), 100).unwrap();
    assert!(pass.dropped.contains(&off), "{:?}", pass.dropped);
    nothing_is_held(&mut fs);
}

/// The mark is taken away and a version given up, and the power goes at any
/// write of it: the mark is there and so is the version, or the mark is gone.
#[test]
fn a_power_cut_keeps_the_version_while_the_mark_is_there() {
    for durability in [Durability::Atomic, Durability::Durable] {
        let mut fs = fresh(512);
        let file = put(&mut fs, "deed", 1, 9000).unwrap();
        mark(&mut fs, &file, true).unwrap();
        let first = head(&mut fs);
        put(&mut fs, "deed", 2, 9000).unwrap();
        fs.checkpoint().unwrap();
        let base = fs.into_device().image().to_vec();

        let mut fs = Fs::open(FaultDevice::from_image(base.clone()), OpenOptions::default()).unwrap();
        with(&mut fs, durability, |fs, t| fs.set_never_purge(t, &file, false)).unwrap();
        fs.drop_commit(first).unwrap();
        fs.checkpoint().unwrap();
        let log = fs.device().log().to_vec();
        for cut in 0..=log.len() {
            for how in [Fate::Lost, Fate::Kept, Fate::Prefix(1)] {
                let image = crash_image(&base, &log, cut, &mut |_| how);
                let mut fs = Fs::open(MemDevice::from_image(image), OpenOptions::default()).unwrap();
                if fs.stat(None, &file).unwrap().flags.has(FileFlags::NEVER_PURGE) {
                    let then = fs.open_at(&file, first).unwrap_or_else(|e| panic!("cut {cut}, {how:?}: {e:?}"));
                    assert_eq!(fs.read(None, &then, 0, 9000).unwrap(), vec![1; 9000], "cut {cut}, {how:?}");
                }
                sound(&mut fs).unwrap_or_else(|e| panic!("cut {cut}, {how:?}: {e}"));
            }
        }
    }
}

/// A kept file rewritten until the drive is full: every write says so, the
/// mark still comes off and files are still removed, and then there is room.
#[test]
fn a_drive_full_of_kept_history_can_be_undone() {
    for (blocks, len) in [(300, 4096), (512, 40_000), (1024, 100_000), (4096, 300_000)] {
        let mut fs = fresh(blocks);
        let other = put(&mut fs, "other", 9, 4096).unwrap();
        let file = put(&mut fs, "deed", 0, len).unwrap();
        mark(&mut fs, &file, true).unwrap();
        let mut n = 0u8;
        loop {
            n = n.wrapping_add(1);
            match put(&mut fs, "deed", n, len) {
                Ok(_) => {}
                Err(Error::NoSpace) => break,
                Err(error) => panic!("{blocks}: {error:?}"),
            }
        }
        // Down to the last block.
        let mut size = len;
        while size > 512 {
            match put(&mut fs, "deed", 1, size) {
                Ok(_) => {}
                Err(Error::NoSpace) => size /= 2,
                Err(error) => panic!("{blocks}: {error:?}"),
            }
        }
        assert_eq!(put(&mut fs, "big", 1, len).err(), Some(Error::NoSpace), "{blocks}");
        fs.read(None, &other, 0, 10).unwrap();
        remove(&mut fs, "other").unwrap_or_else(|e| panic!("{blocks}: remove: {e:?}"));
        mark(&mut fs, &file, false).unwrap_or_else(|e| panic!("{blocks}: unkeep: {e:?}"));
        remove(&mut fs, "deed").unwrap_or_else(|e| panic!("{blocks}: remove the kept: {e:?}"));
        put(&mut fs, "big", 1, len).unwrap_or_else(|e| panic!("{blocks}: after: {e:?}"));
        assert!(!fs.info().failed);
        saved_and_sound(&mut fs);
    }
}

/// What asking costs: the reads of the drive to say what giving up a commit
/// would free, where that commit changed 1,000 files of 10,000 and one file of
/// the pool is kept. Run with `--ignored --nocapture`.
#[test]
#[ignore = "a measurement"]
fn what_asking_whether_it_is_kept_costs() {
    for kept in [false, true] {
        let mut fs = fresh(65_536);
        let root = fs.root();
        let marked = put(&mut fs, "deed", 1, 100).unwrap();
        for part in 0..10u32 {
            with(&mut fs, Durability::Durable, |fs, t| {
                for n in 0..1000u32 {
                    let file = fs.create_file_with(t, &root, &format!("f{}", part * 1000 + n), 12)?;
                    fs.write(t, &file, 0, b"one")?;
                }
                Ok(())
            })
            .unwrap();
        }
        if kept {
            mark(&mut fs, &marked, true).unwrap();
        }
        let before = head(&mut fs);
        with(&mut fs, Durability::Durable, |fs, t| {
            for n in 0..1000u32 {
                let file = fs.lookup(Some(t), &root, &format!("f{}", n * 10))?;
                fs.write(t, &file, 0, b"two")?;
            }
            Ok(())
        })
        .unwrap();
        put(&mut fs, "last", 1, 1).unwrap();
        fs.checkpoint().unwrap();
        let mut fs = Fs::open(fs.into_device(), OpenOptions::default()).unwrap();
        // What the file service holds of the tree.
        fs.set_cache_limit(CACHE_BYTES);
        let reads = fs.device_reads();
        fs.would_free(before).unwrap();
        println!("kept feature {kept}: {} reads", fs.device_reads() - reads);
    }
}
