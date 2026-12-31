//! A kept (never-purge) file: it is not removed, and no version of it is given
//! up, from before the mark or after, until the mark is taken away.

mod common;
use common::{fresh, sound, with};
use nacre_fs::device::MemDevice;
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
        let reads = fs.device_reads();
        fs.would_free(before).unwrap();
        println!("kept feature {kept}: {} reads", fs.device_reads() - reads);
    }
}
