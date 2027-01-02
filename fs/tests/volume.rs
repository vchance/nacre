//! The volume's rules one at a time: rights, names, read-only pools, format
//! versions and feature flags, space and history, device faults, and the
//! byte-exact image of a new pool.

mod common;

use std::collections::BTreeSet;

use common::{fresh, options, pattern, sound, stamp, with};
use nacre_fs::device::BLOCK;
use nacre_fs::format::{self, Geometry, Items, Label, NodeImage, PartEntry, PartTable, RootRecord, SLOTS, VolumeRecord};
use nacre_fs::rings::Why;
use nacre_fs::*;

fn file<D: BlockDevice>(fs: &mut Fs<D>, name: &str, bytes: &[u8]) -> Result<Handle, Error> {
    let root = fs.root();
    with(fs, Durability::Durable, |fs, t| {
        let handle = match fs.lookup(Some(t), &root, name) {
            Ok(handle) => handle,
            Err(Error::NotFound) => fs.create_file_with(t, &root, name, 12)?,
            Err(error) => return Err(error),
        };
        fs.truncate(t, &handle, 0)?;
        fs.write(t, &handle, 0, bytes)?;
        Ok(handle)
    })
}

#[test]
fn rights_only_shrink() {
    let mut fs = fresh(512);
    let root = fs.root();
    let f = file(&mut fs, "f", b"content").unwrap();
    let mut t = fs.begin();
    fs.create_dir(&mut t, &root, "d").unwrap();
    fs.commit(t, Durability::Atomic).unwrap();

    // derive cannot add.
    let reader = f.derive(Rights::READ);
    assert_eq!(reader.rights(), Rights::READ);
    assert_eq!(reader.derive(Rights::ALL).rights(), Rights::READ);

    let mut t = fs.begin();
    assert_eq!(fs.read(Some(&mut t), &reader, 0, 10).unwrap(), b"content");
    assert_eq!(fs.write(&mut t, &reader, 0, b"x"), Err(Error::Denied));
    assert_eq!(fs.truncate(&mut t, &reader, 0), Err(Error::Denied));
    assert_eq!(fs.append(&mut t, &reader, b"x"), Err(Error::Denied));
    assert_eq!(fs.set_attr(&mut t, &reader, "user.a", Some(b"x")), Err(Error::Denied));
    let appender = f.derive(Rights::APPEND);
    assert_eq!(fs.read(Some(&mut t), &appender, 0, 10), Err(Error::Denied));
    assert_eq!(fs.write(&mut t, &appender, 0, b"x"), Err(Error::Denied));
    assert_eq!(fs.append(&mut t, &appender, b"!").unwrap(), 7);

    // A directory handle without the right does not look up, list, create
    // or remove; and what it looks up has no more rights than it has.
    let blind = root.derive(Rights::LIST);
    assert_eq!(fs.lookup(Some(&mut t), &blind, "f").err(), Some(Error::Denied));
    let looker = root.derive(Rights::LOOKUP.with(Rights::READ));
    assert_eq!(fs.list(Some(&mut t), &looker, None, 10).err(), Some(Error::Denied));
    assert_eq!(fs.create_file(&mut t, &looker, "g").err(), Some(Error::Denied));
    assert_eq!(fs.remove(&mut t, &looker, "f"), Err(Error::Denied));
    let found = fs.lookup(Some(&mut t), &looker, "f").unwrap();
    assert!(looker.rights().has(found.rights()));
    assert_eq!(fs.write(&mut t, &found, 0, b"x"), Err(Error::Denied));

    // A link must not hand a directory's holders more than the file's holder
    // had.
    let d = fs.lookup(Some(&mut t), &root, "d").unwrap();
    assert_eq!(fs.link(&mut t, &reader, &d, "alias"), Err(Error::Denied));
    fs.link(&mut t, &f, &d, "alias").unwrap();

    // Downward only.
    for path in ["..", ".", "d/..", "d/../f", "/f", "d//alias", ""] {
        let got = fs.lookup(Some(&mut t), &root, path);
        assert_eq!(got.err(), Some(Error::InvalidName), "{path:?}");
    }
    for name in ["", ".", "..", "a/b", "a\0b", &"n".repeat(256)] {
        assert_eq!(fs.create_file(&mut t, &root, name).err(), Some(Error::InvalidName), "{name:?}");
    }
    fs.create_file(&mut t, &root, &"n".repeat(255)).unwrap();
    fs.commit(t, Durability::Durable).unwrap();

    // The past cannot be changed: a handle on a commit has no changing right.
    let old = fs.open_at(&root, fs.head()).unwrap();
    assert_eq!(old.rights().and(Rights::CHANGING), Rights(0));
    let mut t = fs.begin();
    assert_eq!(fs.create_file(&mut t, &old, "g").err(), Some(Error::Denied));
    let old_f = fs.lookup(None, &old, "f").unwrap();
    assert_eq!(fs.write(&mut t, &old_f, 0, b"x"), Err(Error::Denied));
    assert_eq!(fs.open_at(&root.derive(Rights::READ), 1).err(), Some(Error::Denied));
    sound(&mut fs).unwrap();
}

#[test]
fn history_reads_and_time() {
    let mut fs = fresh(1024);
    let root = fs.root();
    let mut at = Vec::new();
    for n in 0..6u64 {
        fs.set_time(stamp(1000 + n * 100));
        fs.set_note(&format!("version {n}")).unwrap();
        file(&mut fs, "f", &pattern(n, 3000 + 4000 * n as usize)).unwrap();
        at.push(fs.head());
    }
    for (n, &sequence) in at.iter().enumerate() {
        let old = fs.open_at(&root, sequence).unwrap();
        let f = fs.lookup(None, &old, "f").unwrap();
        assert_eq!(fs.read(None, &f, 0, 1 << 20).unwrap(), pattern(n as u64, 3000 + 4000 * n));
        let info = fs.commit_info(sequence).unwrap();
        assert_eq!(info.note, format!("version {n}"));
        assert_eq!(info.stamp.wall, Some(1000 + n as i64 * 100));
        // The newest commit at or before a time.
        assert_eq!(fs.commit_at_time(1000 + n as i64 * 100 + 50).unwrap(), Some(sequence));
    }
    assert_eq!(fs.commit_at_time(0).unwrap(), None);
    // The chain: each commit names its parent by number and by identifier.
    let commits = fs.commits().unwrap();
    for pair in commits.windows(2) {
        assert_eq!(pair[1].parent, pair[0].sequence);
        assert_eq!(pair[1].parent_id, pair[0].id);
    }
    let f = fs.lookup(None, &root, "f").unwrap();
    assert_eq!(fs.versions(&f).unwrap().len(), 6);
    assert_eq!(fs.open_at(&root, 999).err(), Some(Error::NotFound));

    // A dropped commit is gone; its neighbours are whole.
    fs.drop_commit(at[2]).unwrap();
    assert_eq!(fs.open_at(&root, at[2]).err(), Some(Error::NotFound));
    fs.checkpoint().unwrap();
    for n in [1usize, 3] {
        let old = fs.open_at(&root, at[n]).unwrap();
        let f = fs.lookup(None, &old, "f").unwrap();
        assert_eq!(fs.read(None, &f, 0, 1 << 20).unwrap(), pattern(n as u64, 3000 + 4000 * n));
    }
    sound(&mut fs).unwrap();
}

#[test]
fn retention_thins_by_tier() {
    let hour = 3600i64;
    let day = 24 * hour;
    let now = 400 * day;
    // One commit every ten minutes for three days, then one a day for 500.
    let mut commits = Vec::new();
    let mut sequence = 1u64;
    for d in (3..500).rev() {
        commits.push((sequence, Some(now - d * day)));
        sequence += 1;
    }
    for m in (0..3 * 24 * 6).rev() {
        commits.push((sequence, Some(now - m * 600)));
        sequence += 1;
    }
    let head = sequence - 1;
    let pinned = BTreeSet::from([5u64]);
    let drops: BTreeSet<u64> = retention_drops(&Retention::DEFAULT, &commits, head, &pinned, now).into_iter().collect();
    let kept: Vec<(u64, i64)> = commits.iter().filter(|c| !drops.contains(&c.0)).map(|c| (c.0, now - c.1.unwrap())).collect();
    assert!(!drops.contains(&head) && !drops.contains(&5));
    // Everything of the last hour.
    assert_eq!(kept.iter().filter(|c| c.1 < hour).count(), 6);
    // About one an hour to two days, one a day to thirty, one a week to a
    // year, nothing older but the pin.
    let between = |from: i64, to: i64| kept.iter().filter(|c| c.1 >= from && c.1 < to).count() as i64;
    assert!((46..=48).contains(&between(hour, 2 * day)), "{}", between(hour, 2 * day));
    assert!((27..=29).contains(&between(2 * day, 30 * day)), "{}", between(2 * day, 30 * day));
    assert!((47..=49).contains(&between(30 * day, 365 * day)), "{}", between(30 * day, 365 * day));
    assert_eq!(between(365 * day, i64::MAX), 1);
    // Applying it again drops nothing more.
    let left: Vec<_> = commits.iter().copied().filter(|c| !drops.contains(&c.0)).collect();
    assert!(retention_drops(&Retention::DEFAULT, &left, head, &pinned, now).is_empty());
    // No retention: the head and the pins.
    let all = retention_drops(&Retention::NONE, &commits, head, &pinned, now);
    assert_eq!(all.len(), commits.len() - 2);
    // A commit without a wall clock is never thinned by age.
    assert!(retention_drops(&Retention::DEFAULT, &[(1, None), (2, Some(0))], 2, &BTreeSet::new(), now).is_empty());

    // And on a store.
    let mut fs = fresh(1024);
    for n in 0..30u64 {
        fs.set_time(stamp(1 + n * 1200));
        file(&mut fs, "f", &pattern(n, 5000)).unwrap();
    }
    let before = fs.commits().unwrap().len();
    let dropped = fs.apply_retention(WallClock::Confirmed(30 * 1200), 100).unwrap().dropped;
    assert!(!dropped.is_empty());
    assert_eq!(fs.commits().unwrap().len(), before - dropped.len());
    fs.checkpoint().unwrap();
    sound(&mut fs).unwrap();
    fs.set_retention(Retention::NONE).unwrap();
    // A policy of no history asks no clock and has no share.
    fs.apply_retention(WallClock::Unconfirmed, 1).unwrap();
    fs.checkpoint().unwrap();
    assert_eq!(fs.commits().unwrap().len(), 1);
    let mut fs = Fs::open(fs.into_device(), OpenOptions::default()).unwrap();
    assert_eq!(fs.retention(), Retention::NONE);
    sound(&mut fs).unwrap();
}

/// The owner's rule 12r: age drops history only on a confirmed clock that
/// is not behind the newest commit, and a pass takes a share, oldest first.
#[test]
fn retention_needs_a_confirmed_clock_and_takes_a_share() {
    let mut fs = fresh(1024);
    // One commit every twenty minutes for ten hours: the default policy
    // keeps the last hour whole and one an hour before that.
    for n in 0..30u64 {
        fs.set_time(stamp(1 + n * 1200));
        file(&mut fs, "f", &pattern(n, 5000)).unwrap();
    }
    let newest = 1 + 29 * 1200;
    let before: Vec<u64> = fs.commits().unwrap().iter().map(|c| c.sequence).collect();

    // Nobody vouches for the time: nothing goes, however late it claims to be.
    let pass = fs.apply_retention(WallClock::Unconfirmed, 100).unwrap();
    assert!(pass.clock_refused && pass.dropped.is_empty());
    // A confirmed clock that is behind the newest commit is not believed.
    let pass = fs.apply_retention(WallClock::Confirmed(newest - 1), 100).unwrap();
    assert!(pass.clock_refused && pass.dropped.is_empty());
    assert_eq!(fs.commits().unwrap().len(), before.len());
    assert_eq!(fs.apply_retention(WallClock::Confirmed(newest), 0), Err(Error::InvalidArgument));
    assert_eq!(fs.apply_retention(WallClock::Confirmed(newest), 101), Err(Error::InvalidArgument));

    // A confirmed clock a thousand years on (confirmed, and wrong): one
    // pass takes a tenth of the history, the oldest commits, and no more.
    let wrong = newest + 1000 * 365 * 86400;
    let pass = fs.apply_retention(WallClock::Confirmed(wrong), 10).unwrap();
    let most = (before.len() - 1).div_ceil(10);
    assert_eq!(pass.dropped, before[..most]);
    assert_eq!(pass.left, before.len() - 1 - most);
    assert!(!pass.clock_refused);
    fs.checkpoint().unwrap();
    sound(&mut fs).unwrap();

    // The right time: passes go on, oldest first, until the policy is met,
    // and then drop nothing. The head is never among them.
    let mut all = Vec::new();
    loop {
        let pass = fs.apply_retention(WallClock::Confirmed(newest), 25).unwrap();
        let kept = fs.commits().unwrap().len() + pass.dropped.len();
        assert!(pass.dropped.len() <= (kept - 1).div_ceil(4));
        if pass.dropped.is_empty() {
            assert_eq!(pass.left, 0);
            break;
        }
        all.extend(pass.dropped);
    }
    assert!(all.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(!all.contains(&fs.head()));
    fs.checkpoint().unwrap();
    sound(&mut fs).unwrap();
    let mut fs = Fs::open(fs.into_device(), OpenOptions::default()).unwrap();
    sound(&mut fs).unwrap();
}

/// The owner's rule 12p.2: a file marked "no history" has its current
/// content and nothing else.
#[test]
fn a_file_without_history_keeps_only_what_it_holds_now() {
    let mut fs = fresh(1024);
    let root = fs.root();
    // The volume record, from the pool tree's root, which is a leaf while the
    // pool is this small.
    let flags = |fs: &Fs<MemDevice>| {
        let image = fs.device().image();
        let geo = Geometry::new(1024).unwrap();
        let root = (0..SLOTS)
            .filter_map(|slot| RootRecord::decode(&image[geo.slot(0, slot) as usize * BLOCK..][..BLOCK], true).ok().flatten())
            .max_by_key(|r| r.sequence)
            .unwrap();
        let node = NodeImage::decode(&image[geo.device_block(root.tree.address) as usize * BLOCK..][..format::NODE]).unwrap();
        let Items::Leaf(items) = node.items else { panic!("not a leaf") };
        let (_, record) = items.iter().find(|(key, _)| key[0] == format::table::VOLUME).unwrap();
        VolumeRecord::decode(record).unwrap().flags
    };
    assert_eq!(flags(&fs), 0);
    let (log, kept) = with(&mut fs, Durability::Durable, |fs, t| {
        let log = fs.create_file_flagged(t, &root, "log", 12, FileFlags::NO_HISTORY)?;
        let kept = fs.create_file_with(t, &root, "kept", 12)?;
        // Small enough to be inline in an ordinary file: here it is not, or
        // older commits' tree nodes would keep it.
        fs.write(t, &log, 0, b"first line")?;
        fs.write(t, &kept, 0, b"first line")?;
        Ok((log, kept))
    })
    .unwrap();
    let first = fs.head();
    // The pool says it has marked files from the checkpoint that holds one.
    assert_eq!(flags(&fs), format::VOLUME_MARKED);
    assert_eq!(fs.stat(None, &log).unwrap().flags, FileFlags::NO_HISTORY);
    assert_eq!(fs.stat(None, &kept).unwrap().flags, FileFlags::NONE);
    assert_eq!(fs.read(None, &log, 0, 100).unwrap(), b"first line");
    // The flags are fixed: an unknown one is refused.
    let mut t = fs.begin();
    assert_eq!(fs.create_file_flagged(&mut t, &root, "x", 12, FileFlags(4)).err(), Some(Error::InvalidArgument));
    fs.abort(t);

    // Rewriting the plain file holds nothing back; rewriting the other one
    // fills the dead list.
    let history = |fs: &mut Fs<MemDevice>| fs.usage().unwrap().history_blocks;
    let quiet = history(&mut fs);
    for n in 0..6u64 {
        with(&mut fs, Durability::Durable, |fs, t| fs.write(t, &log, 0, &pattern(n, 60_000))).unwrap();
        sound(&mut fs).unwrap();
    }
    let after_log = history(&mut fs);
    for n in 0..6u64 {
        with(&mut fs, Durability::Durable, |fs, t| fs.write(t, &kept, 0, &pattern(n, 60_000))).unwrap();
    }
    let after_kept = history(&mut fs);
    // Tree nodes are still history; sixty thousand bytes of content six
    // times over are not.
    assert!(after_log - quiet < 6 * 15, "{quiet} {after_log}");
    assert!(after_kept - after_log >= 5 * 15, "{after_log} {after_kept}");
    assert_eq!(fs.read(None, &log, 0, 60_000).unwrap(), pattern(5, 60_000));

    // The past: the folder still lists the file as it was, the record still
    // says how long it was, and its content is gone and says so. It is never
    // read as damage, though the blocks hold other data by now.
    let old = fs.open_at(&root, first).unwrap();
    let names: Vec<String> = fs.list(None, &old, None, 9).unwrap().into_iter().map(|e| e.name).collect();
    assert_eq!(names, ["kept", "log"]);
    let old_log = fs.lookup(None, &old, "log").unwrap();
    assert_eq!(fs.stat(None, &old_log).unwrap().size, 10);
    assert_eq!(fs.read(None, &old_log, 0, 10), Err(Error::NoHistory));
    assert_eq!(fs.open_at(&log, first).err(), Some(Error::NoHistory));
    assert_eq!(fs.versions(&old_log), Err(Error::NoHistory));
    let versions = fs.versions(&log).unwrap();
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].size, 60_000);
    let old_kept = fs.lookup(None, &old, "kept").unwrap();
    assert_eq!(fs.read(None, &old_kept, 0, 100).unwrap(), b"first line");
    assert!(fs.versions(&kept).unwrap().len() >= 7);
    assert!(fs.scrub().unwrap().errors.is_empty());

    // Removed: freed, not kept for the commits that had it.
    let before = history(&mut fs);
    with(&mut fs, Durability::Durable, |fs, t| fs.remove(t, &root, "log")).unwrap();
    assert!(history(&mut fs) - before < 15);
    assert_eq!(fs.read(None, &log, 0, 10), Err(Error::NotFound));
    sound(&mut fs).unwrap();
    assert!(fs.scrub().unwrap().errors.is_empty());
    // Dropping commits that named its old blocks frees nothing twice.
    for sequence in fs.commits().unwrap().iter().map(|c| c.sequence).collect::<Vec<_>>() {
        let _ = fs.drop_commit(sequence);
        fs.checkpoint().unwrap();
        sound(&mut fs).unwrap();
    }
    let mut fs = Fs::open(fs.into_device(), OpenOptions::default()).unwrap();
    sound(&mut fs).unwrap();
    assert!(fs.scrub().unwrap().errors.is_empty());
}

/// The owner's rules 12p.3 and 12q: versions go oldest first, never the
/// current one, never a pinned commit, never a version of a never-purge
/// file; and when nothing is left to drop the write fails.
#[test]
fn never_purge_versions_outlive_a_full_pool() {
    let mut fs = fresh(1200);
    let root = fs.root();
    let data = fs.info().data_blocks;
    let precious = with(&mut fs, Durability::Durable, |fs, t| {
        let f = fs.create_file_flagged(t, &root, "precious", 12, FileFlags::NEVER_PURGE)?;
        fs.write(t, &f, 0, &pattern(1, 9000))?;
        Ok(f)
    })
    .unwrap();
    let first = fs.head();
    with(&mut fs, Durability::Durable, |fs, t| fs.write(t, &precious, 0, &pattern(2, 9000))).unwrap();
    let second = fs.head();
    // A commit in which the file did not change holds no version of its own.
    file(&mut fs, "other", b"x").unwrap();
    let third = fs.head();
    file(&mut fs, "other", b"y").unwrap();
    assert_eq!(fs.drop_commit(first), Err(Error::NeverPurge));
    assert_eq!(fs.would_free(first), Err(Error::NeverPurge));
    // The second commit's version is the head's too.
    fs.drop_commit(second).unwrap();
    fs.drop_commit(third).unwrap();
    fs.checkpoint().unwrap();
    sound(&mut fs).unwrap();

    // Fill the pool with versions of an ordinary file: they go, oldest
    // first, and the commit that holds the first version of the marked file
    // stays, with a pinned one.
    let size = (data / 6) as usize * BLOCK;
    file(&mut fs, "f", &pattern(10, size)).unwrap();
    fs.pin("keep", fs.head()).unwrap();
    let pinned = fs.head();
    let mut seen: Vec<u64> = Vec::new();
    for n in 0..12u64 {
        let before: Vec<u64> = fs.commits().unwrap().iter().map(|c| c.sequence).collect();
        match file(&mut fs, "g", &pattern(20 + n, size)) {
            Ok(_) => {}
            Err(Error::NoSpace) => break,
            Err(error) => panic!("round {n}: {error:?}"),
        }
        let after: Vec<u64> = fs.commits().unwrap().iter().map(|c| c.sequence).collect();
        // What went was older than everything droppable that stayed.
        let gone: Vec<u64> = before.iter().copied().filter(|s| !after.contains(s)).collect();
        for &dropped in &gone {
            assert!(dropped != first && dropped != pinned, "commit {dropped} was dropped");
            assert!(after.iter().all(|&s| s > dropped || s == first || s == pinned), "{dropped} went before an older one: {after:?}");
        }
        seen.extend(gone);
        sound(&mut fs).unwrap();
    }
    assert!(!seen.is_empty());
    let kept: Vec<u64> = fs.commits().unwrap().iter().map(|c| c.sequence).collect();
    assert!(kept.contains(&first) && kept.contains(&pinned) && kept.contains(&fs.head()));
    let old = fs.open_at(&precious, first).unwrap();
    assert_eq!(fs.read(None, &old, 0, 9000).unwrap(), pattern(1, 9000));
    assert_eq!(fs.read(None, &precious, 0, 9000).unwrap(), pattern(2, 9000));

    // With every version held by a pin or the mark, a write that does not
    // fit fails, the pool does not, and nothing is lost.
    let mut refused = false;
    for n in 0..8u64 {
        match with(&mut fs, Durability::Durable, |fs, t| fs.write(t, &precious, 0, &pattern(50 + n, size))) {
            Ok(()) => {}
            Err(Error::NoSpace) => {
                refused = true;
                break;
            }
            Err(error) => panic!("{error:?}"),
        }
    }
    assert!(refused);
    assert!(!fs.info().failed);
    sound(&mut fs).unwrap();
    let old = fs.open_at(&precious, first).unwrap();
    assert_eq!(fs.read(None, &old, 0, 9000).unwrap(), pattern(1, 9000));

    // Retention skips it as well, whatever the clock says.
    fs.set_retention(Retention::NONE).unwrap();
    let pass = fs.apply_retention(WallClock::Unconfirmed, 100).unwrap();
    assert!(!pass.dropped.contains(&first) && pass.left >= 1);
    assert!(fs.commits().unwrap().iter().any(|c| c.sequence == first));

    // Setting the mark needs WRITE, and clearing it the history's right too;
    // either is a change to the file. Without the mark its versions may be
    // given up again.
    let mut t = fs.begin();
    let writer = precious.derive(Rights::READ.with(Rights::WRITE));
    assert_eq!(fs.set_never_purge(&mut t, &writer, false), Err(Error::Denied));
    assert_eq!(fs.set_never_purge(&mut t, &precious.derive(Rights::READ), true), Err(Error::Denied));
    fs.set_never_purge(&mut t, &writer, true).unwrap();
    assert!(t.is_empty());
    fs.set_never_purge(&mut t, &precious, false).unwrap();
    assert_eq!(t.size().0, 1);
    fs.commit(t, Durability::Durable).unwrap();
    assert_eq!(fs.stat(None, &precious).unwrap().flags, FileFlags::NONE);
    fs.drop_commit(first).unwrap();
    fs.checkpoint().unwrap();
    sound(&mut fs).unwrap();
    let mut fs = Fs::open(fs.into_device(), OpenOptions::default()).unwrap();
    sound(&mut fs).unwrap();
}

/// Review of F3, F-9: moving a name must not add rights.
#[test]
fn rename_adds_no_rights() {
    let mut fs = fresh(512);
    let root = fs.root();
    file(&mut fs, "placeholder", b"x").unwrap();
    with(&mut fs, Durability::Durable, |fs, t| {
        let a = fs.create_dir(t, &root, "a")?;
        fs.create_dir(t, &root, "b")?;
        let secret = fs.create_file(t, &a, "secret")?;
        fs.write(t, &secret, 0, b"private")
    })
    .unwrap();
    let a = fs.lookup(None, &root, "a").unwrap().derive(Rights::REMOVE);
    let b = fs.lookup(None, &root, "b").unwrap().derive(Rights::CREATE.with(Rights::LOOKUP).with(Rights::READ));
    let mut t = fs.begin();
    // The holder of `a` with REMOVE alone cannot read anything there, and
    // must not gain `b`'s rights over it by moving it.
    assert_eq!(fs.rename(&mut t, &a, "secret", &b, "mine"), Err(Error::Denied));
    // Within one directory nothing is added.
    let both = fs.lookup(None, &root, "a").unwrap().derive(Rights::REMOVE.with(Rights::CREATE));
    fs.rename(&mut t, &both, "secret", &both, "renamed").unwrap();
    // Across directories with the rights to match.
    let wide = fs.lookup(None, &root, "a").unwrap();
    fs.rename(&mut t, &wide, "renamed", &b, "moved").unwrap();
    fs.commit(t, Durability::Durable).unwrap();
    sound(&mut fs).unwrap();
}

#[test]
fn a_full_pool_gives_history_up_before_it_refuses() {
    let mut fs = fresh(700);
    let data = fs.info().data_blocks;
    // Rewrite a file of a quarter of the pool many times: history must go.
    let size = (data / 4) as usize * BLOCK;
    for n in 0..12u64 {
        file(&mut fs, "f", &pattern(n, size)).unwrap_or_else(|e| panic!("round {n}: {e:?}"));
        sound(&mut fs).unwrap();
    }
    assert!(fs.commits().unwrap().len() < 12);
    let root = fs.root();
    let f = fs.lookup(None, &root, "f").unwrap();
    assert_eq!(fs.read(None, &f, 0, size).unwrap(), pattern(11, size)[..READ_MAX.min(size)]);

    // Pins hold their commits: with every version pinned the write is
    // refused in the end, and nothing is lost.
    fs.pin("keep0", fs.head()).unwrap();
    let mut refused = false;
    let mut pins = 1;
    for n in 0..6u64 {
        match file(&mut fs, "g", &pattern(100 + n, size)) {
            Ok(_) => {
                fs.pin(&format!("keep{pins}"), fs.head()).unwrap();
                pins += 1;
            }
            Err(Error::NoSpace) => {
                refused = true;
                break;
            }
            Err(error) => panic!("{error:?}"),
        }
    }
    assert!(refused);
    assert!(!fs.info().failed);
    sound(&mut fs).unwrap();
    let kept = fs.pins().unwrap();
    assert_eq!(kept.len(), pins);
    for (_, sequence) in &kept {
        let old = fs.open_at(&root, *sequence).unwrap();
        let f = fs.lookup(None, &old, "f").unwrap();
        assert_eq!(fs.read(None, &f, 0, 64).unwrap(), pattern(11, 64));
    }
    // Deleting still works on a full pool, and after the pin goes the space
    // comes back.
    with(&mut fs, Durability::Durable, |fs, t| fs.remove(t, &root, "f")).unwrap();
    for n in 0..pins {
        fs.unpin(&format!("keep{n}")).unwrap();
    }
    file(&mut fs, "h", &pattern(7, size)).unwrap();
    sound(&mut fs).unwrap();
    let mut fs = Fs::open(fs.into_device(), OpenOptions::default()).unwrap();
    sound(&mut fs).unwrap();

    // A file larger than the pool.
    let mut t = fs.begin();
    let big = fs.create_file(&mut t, &root, "big").unwrap();
    let chunk = pattern(1, 1 << 20);
    let mut result = Ok(0);
    for n in 0..8u64 {
        if let Err(error) = fs.write(&mut t, &big, n << 20, &chunk) {
            result = Err(error);
            break;
        }
    }
    let result = result.and_then(|_| fs.commit(t, Durability::Durable));
    assert_eq!(result, Err(Error::NoSpace));
    assert!(!fs.info().failed);
    sound(&mut fs).unwrap();
}

#[test]
fn a_read_only_pool_writes_nothing() {
    let mut fs = fresh(512);
    file(&mut fs, "f", b"content").unwrap();
    let image = fs.into_device().into_image();
    for device in [MemDevice::from_image(image.clone()), MemDevice::from_image(image.clone()).read_only()] {
        let mut fs = Fs::open(device, OpenOptions { read_only: true, ..OpenOptions::default() }).unwrap();
        assert!(fs.info().read_only);
        let root = fs.root();
        let f = fs.lookup(None, &root, "f").unwrap();
        assert_eq!(fs.read(None, &f, 0, 100).unwrap(), b"content");
        let mut t = fs.begin();
        // Building a transaction touches nothing; committing is refused.
        let _ = fs.write(&mut t, &f, 0, b"x");
        assert_eq!(fs.commit(t, Durability::Durable), Err(Error::ReadOnly));
        assert_eq!(fs.checkpoint(), Err(Error::ReadOnly));
        assert_eq!(fs.pin("p", 1), Err(Error::ReadOnly));
        assert_eq!(fs.drop_commit(1), Err(Error::ReadOnly));
        assert_eq!(fs.set_retention(Retention::NONE), Err(Error::ReadOnly));
        sound(&mut fs).unwrap();
        fs.scrub().unwrap();
        let device = fs.into_device();
        assert_eq!(device.counts.writes, 0);
        assert_eq!(device.counts.flushes, 0);
        assert!(device.image() == &image[..]);
    }
    // A device that is read-only makes the pool read-only without being asked.
    let fs = Fs::open(MemDevice::from_image(image).read_only(), OpenOptions::default()).unwrap();
    assert!(fs.info().read_only);
    assert_eq!(Fs::format(MemDevice::new(512).read_only(), options()).err(), Some(Error::ReadOnly));
    assert_eq!(Fs::format(MemDevice::new(100), options()).err(), Some(Error::NoSpace));
}

/// The newest root record of an image, rewritten by `change` in both rings.
fn with_root(image: &[u8], change: impl Fn(&mut RootRecord)) -> Vec<u8> {
    let blocks = (image.len() / BLOCK) as u64;
    let geo = Geometry::new(blocks).unwrap();
    let mut newest: Option<RootRecord> = None;
    for slot in 0..SLOTS {
        let at = geo.slot(0, slot) as usize * BLOCK;
        if let Ok(Some(record)) = RootRecord::decode(&image[at..at + BLOCK], true) {
            if newest.is_none_or(|n| n.sequence < record.sequence) {
                newest = Some(record);
            }
        }
    }
    let mut record = newest.unwrap();
    change(&mut record);
    let mut out = image.to_vec();
    for ring in 0..2 {
        let at = geo.slot(ring, record.sequence % SLOTS) as usize * BLOCK;
        out[at..at + BLOCK].copy_from_slice(&record.encode());
    }
    out
}

#[test]
fn versions_and_pools_of_more_parts() {
    let mut fs = fresh(512);
    file(&mut fs, "f", b"one").unwrap();
    file(&mut fs, "f", b"two").unwrap();
    let image = fs.into_device().into_image();
    let open = |image: Vec<u8>, read_only: bool| Fs::open(MemDevice::from_image(image), OpenOptions { read_only, ..OpenOptions::default() });
    let geo = Geometry::new(512).unwrap();

    for read_only in [false, true] {
        // A root of another version: refused, read-only too, and the older
        // root is NOT used instead.
        for version in [1, 2, 4, 9] {
            assert_eq!(open(with_root(&image, |r| r.version = version), read_only).err(), Some(Error::Version(version)));
        }
        // A whole record that says what is not allowed now and may be one day,
        // such as a flag: refused like one of another version.
        assert!(matches!(open(with_root(&image, |r| r.flags |= 1 << 5), read_only).err(), Some(Error::Corrupt(_))));
        let holds_more = with_root(&image, |r| r.parts = PartTable::of(&[PartEntry { held: 1 << 40, ..r.parts[0] }]).unwrap());
        assert!(matches!(open(holds_more, read_only).err(), Some(Error::Corrupt(_))));
        // A second part, here or left out of the pool; and blocks that were
        // moved, which a pool has that gave up a part.
        let second = |state| PartEntry { id: [3; 16], first: 2 * format::UNIT, blocks: 1000, held: 0, state };
        for state in [format::PartState::InUse, format::PartState::Leaving, format::PartState::Out] {
            let joined = with_root(&image, |r| {
                r.parts = PartTable::of(&[r.parts[0], second(state)]).unwrap();
                r.next_first = 3 * format::UNIT;
            });
            let opened = open(joined, read_only).map(|fs| fs.info());
            match opened {
                // One that has left is not missed.
                Ok(info) if state == format::PartState::Out => assert_eq!((info.sequence, info.missing_part, info.read_only), (3, None, read_only)),
                // The newest root needs a part that is not here. The one before
                // it does not, and can be read.
                Err(Error::MissingPart(id)) if state != format::PartState::Out && !read_only => assert_eq!(id, [3; 16]),
                Ok(info) if state != format::PartState::Out && read_only => {
                    assert_eq!((info.sequence, info.missing_part, info.read_only), (2, Some([3; 16]), true));
                }
                other => panic!("{state:?}, read-only {read_only}: {other:?}"),
            }
        }
        // Sums of the moved table that cannot be: the root does not read.
        for (moved, moved_entries) in [(1, 0), (0, 1), (1, 2)] {
            let opened = open(with_root(&image, |r| (r.moved, r.moved_entries) = (moved, moved_entries)), read_only);
            match opened.map(|fs| fs.info().rolled_back_from) {
                Ok(from) if read_only => assert_eq!(from, Some(3)),
                Err(error) if !read_only => assert_eq!(error, Error::OlderRoot { newest: 3, readable: 2 }),
                other => panic!("{other:?}"),
            }
        }
    }

    // The rings do not say which root counts: two different records of one
    // number. It can be read, and not even a roll-back chooses.
    let mut two = image.clone();
    let other = with_root(&image, |r| r.epoch += 1);
    let at = geo.slot(0, 0) as usize * BLOCK..(geo.slot(0, 0) + SLOTS) as usize * BLOCK;
    two[at.clone()].copy_from_slice(&other[at]);
    let unsure = Error::Unsure(Why::TwoNewest);
    assert_eq!(open(two.clone(), false).err(), Some(unsure));
    let back = OpenOptions { allow_rollback: true, ..OpenOptions::default() };
    assert_eq!(Fs::open(MemDevice::from_image(two.clone()), back).err(), Some(unsure));
    let mut fs = open(two, true).unwrap();
    assert_eq!(fs.info().unsure, Some(Why::TwoNewest));
    let root = fs.root();
    let f = fs.lookup(None, &root, "f").unwrap();
    assert_eq!(fs.read(None, &f, 0, 9).unwrap(), b"two");
    assert_eq!(fs.checkpoint(), Err(Error::ReadOnly));

    // The label's version.
    let mut labelled = image.clone();
    let label = Label::decode(&image[..BLOCK]).unwrap();
    let newer = Label { version: 9, ..label }.encode();
    for block in geo.labels() {
        labelled[block as usize * BLOCK..][..BLOCK].copy_from_slice(&newer);
    }
    assert_eq!(open(labelled, true).err(), Some(Error::Version(9)));

    // A device that shrank.
    assert!(matches!(open(image[..400 * BLOCK].to_vec(), true), Err(Error::Corrupt(_) | Error::NotFormatted)));
    // Not a pool at all.
    assert_eq!(open(vec![0; 300 * BLOCK], true).err(), Some(Error::NotFormatted));
    assert_eq!(open(pattern(3, 300 * BLOCK), true).err(), Some(Error::NotFormatted));
}

#[test]
fn transactions_conflict_or_commute() {
    let mut fs = fresh(512);
    let root = fs.root();
    file(&mut fs, "a", b"aaaa").unwrap();
    file(&mut fs, "b", b"bbbb").unwrap();

    // Different names in one directory commute.
    let mut one = fs.begin();
    let mut two = fs.begin();
    fs.create_file(&mut one, &root, "x").unwrap();
    fs.create_file(&mut two, &root, "y").unwrap();
    fs.commit(one, Durability::Atomic).unwrap();
    fs.commit(two, Durability::Atomic).unwrap();

    // The same name does not.
    let mut one = fs.begin();
    let mut two = fs.begin();
    fs.create_file(&mut one, &root, "z").unwrap();
    fs.create_file(&mut two, &root, "z").unwrap();
    fs.commit(one, Durability::Atomic).unwrap();
    assert_eq!(fs.commit(two, Durability::Atomic), Err(Error::Conflict));

    // A read of what another changed.
    let a = fs.lookup(None, &root, "a").unwrap();
    let b = fs.lookup(None, &root, "b").unwrap();
    let mut one = fs.begin();
    let mut two = fs.begin();
    let seen = fs.read(Some(&mut two), &a, 0, 4).unwrap();
    fs.write(&mut two, &b, 0, &seen).unwrap();
    fs.write(&mut one, &a, 0, b"AAAA").unwrap();
    fs.commit(one, Durability::Atomic).unwrap();
    assert_eq!(fs.commit(two, Durability::Atomic), Err(Error::Conflict));
    assert_eq!(fs.read(None, &b, 0, 4).unwrap(), b"bbbb");

    // A listing and a new name in it.
    let mut one = fs.begin();
    let mut two = fs.begin();
    let count = fs.list(Some(&mut two), &root, None, 100).unwrap().len();
    fs.write(&mut two, &b, 0, &[count as u8]).unwrap();
    fs.create_file(&mut one, &root, "new").unwrap();
    fs.commit(one, Durability::Atomic).unwrap();
    assert_eq!(fs.commit(two, Durability::Atomic), Err(Error::Conflict));

    // A transaction sees its own changes and nobody else's; an abort leaves
    // nothing.
    let mut one = fs.begin();
    fs.write(&mut one, &a, 0, b"mine").unwrap();
    assert_eq!(fs.read(Some(&mut one), &a, 0, 4).unwrap(), b"mine");
    assert_eq!(fs.read(None, &a, 0, 4).unwrap(), b"AAAA");
    fs.abort(one);
    assert_eq!(fs.read(None, &a, 0, 4).unwrap(), b"AAAA");
    fs.checkpoint().unwrap();
    sound(&mut fs).unwrap();
}

#[test]
fn sparse_and_large_files() {
    let mut fs = fresh(2048);
    let root = fs.root();
    let mut t = fs.begin();
    let f = fs.create_file(&mut t, &root, "sparse").unwrap();
    // A byte far out: the file is a terabyte long and takes one chunk.
    fs.write(&mut t, &f, 1 << 40, b"end").unwrap();
    fs.write(&mut t, &f, 5, b"start").unwrap();
    fs.commit(t, Durability::Durable).unwrap();
    assert_eq!(fs.stat(None, &f).unwrap().size, (1 << 40) + 3);
    assert_eq!(fs.read(None, &f, 0, 12).unwrap(), b"\0\0\0\0\0start\0\0");
    assert_eq!(fs.read(None, &f, 1 << 39, 4096).unwrap(), vec![0; 4096]);
    assert_eq!(fs.read(None, &f, (1 << 40) - 2, 100).unwrap(), b"\0\0end");
    assert_eq!(fs.read(None, &f, 1 << 41, 100).unwrap(), b"");
    assert!(fs.usage().unwrap().head_blocks < 200);
    let mut t = fs.begin();
    assert_eq!(fs.write(&mut t, &f, u64::MAX - 2, b"over"), Err(Error::TooLarge));
    assert_eq!(fs.truncate(&mut t, &f, u64::MAX), Err(Error::TooLarge));
    fs.truncate(&mut t, &f, 7).unwrap();
    fs.commit(t, Durability::Durable).unwrap();
    assert_eq!(fs.read(None, &f, 0, 100).unwrap(), b"\0\0\0\0\0st");
    sound(&mut fs).unwrap();
}

/// A device that stops: the store fails closed, and what it left opens as
/// the last acknowledged state or the one in the making.
#[test]
fn a_device_that_stops() {
    let image = {
        let mut fs = fresh(700);
        file(&mut fs, "f", &pattern(0, 40_000)).unwrap();
        fs.into_device().into_image()
    };
    let rounds = |fs: &mut Fs<FaultDevice>, done: &mut u64| -> Result<(), Error> {
        for n in 1..=6u64 {
            file(fs, "f", &pattern(n, 40_000 + 5000 * n as usize))?;
            *done = n;
        }
        Ok(())
    };
    // How many requests of each kind a clean run makes.
    let mut clean = Fs::open(FaultDevice::from_image(image.clone()), OpenOptions::default()).unwrap();
    rounds(&mut clean, &mut 0).unwrap();
    let counts = clean.device().counts;
    let mut cases = 0;
    for kind in 0..3 {
        let total = [counts.writes, counts.flushes, counts.reads][kind];
        for budget in 0..total {
            let mut device = FaultDevice::from_image(image.clone());
            match kind {
                0 => device.fail_writes_after = Some(budget),
                1 => device.fail_flushes_after = Some(budget),
                _ => device.fail_reads_after = Some(budget),
            }
            let mut done = 0;
            let (failed, device) = match Fs::open(device, OpenOptions::default()) {
                Ok(mut fs) => {
                    let result = rounds(&mut fs, &mut done);
                    if kind < 2 {
                        assert!(matches!(result, Err(Error::Device(_))), "{result:?}");
                    }
                    if result.is_err() && fs.info().failed {
                        // Failed closed: nothing more is written.
                        let writes = fs.device().counts.writes;
                        assert_eq!(fs.checkpoint(), Err(Error::Failed));
                        assert_eq!(file(&mut fs, "g", b"x").err(), Some(Error::Failed));
                        assert_eq!(fs.device().counts.writes, writes);
                        // Reads still answer.
                        if kind < 2 {
                            let root = fs.root();
                            fs.lookup(None, &root, "f").unwrap();
                        }
                    }
                    (result.is_err(), fs.into_device())
                }
                Err(error) => {
                    assert!(kind == 2 && matches!(error, Error::Device(_)), "{error:?}");
                    (true, device_after_refusal(&image))
                }
            };
            // The device comes back: what is on it is the last acknowledged
            // state or the next.
            let mut fs = Fs::open(MemDevice::from_image(device.image().to_vec()), OpenOptions::default()).unwrap();
            sound(&mut fs).unwrap_or_else(|e| panic!("kind {kind} budget {budget}: {e}"));
            let root = fs.root();
            let f = fs.lookup(None, &root, "f").unwrap();
            let got = fs.read(None, &f, 0, 1 << 20).unwrap();
            let is = |n: u64| got == pattern(n, 40_000 + 5000 * n as usize) || (n == 0 && got == pattern(0, 40_000));
            assert!(is(done) || (failed && is(done + 1)), "kind {kind} budget {budget}: after {done} rounds");
            cases += 1;
        }
    }
    println!("{cases} points of failure: {counts:?}");
}

fn device_after_refusal(image: &[u8]) -> FaultDevice {
    FaultDevice::from_image(image.to_vec())
}

/// A new pool is the same bytes every time, and those bytes are these.
#[test]
fn golden_image() {
    let make = || {
        let mut fs = Fs::format(MemDevice::new(256), options()).unwrap();
        fs.set_time(stamp(2));
        fs.set_note("golden").unwrap();
        let root = fs.root();
        with(&mut fs, Durability::Durable, |fs, t| {
            let d = fs.create_dir(t, &root, "dir")?;
            let small = fs.create_file(t, &d, "inline")?;
            fs.write(t, &small, 0, b"kept in the tree")?;
            fs.set_attr(t, &small, "user.kind", Some(b"text"))?;
            let chunked = fs.create_file_with(t, &root, "chunked", 12)?;
            fs.write(t, &chunked, 0, &pattern(42, 6000))
        })
        .unwrap();
        fs.into_device().into_image()
    };
    let image = make();
    assert!(image == make(), "format and commit are not deterministic");
    let hash = nacre_fs::blake3::hash(&image);
    let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/golden-v3.txt");
    // The image as its blocks that are not zero, in hexadecimal.
    let mut text = format!("# nacre-fs format version 3: a 256-block pool; blocks not listed are zero.\n# BLAKE3 of the whole image: {hex}\n");
    for (number, block) in image.chunks(BLOCK).enumerate() {
        if block.iter().any(|&b| b != 0) {
            let used = block.len() - block.iter().rev().take_while(|&&b| b == 0).count();
            let body: String = block[..used].iter().map(|b| format!("{b:02x}")).collect();
            text.push_str(&format!("{number} {body}\n"));
        }
    }
    if std::env::var_os("NACRE_FS_BLESS").is_some() {
        std::fs::write(path, &text).unwrap();
        // For a machine that can only print.
        println!("{text}");
    }
    let golden = std::fs::read_to_string(path).expect("tests/data/golden-v3.txt (NACRE_FS_BLESS=1 writes it)");
    assert!(golden == text, "the bytes of a new pool changed: this is a format change (docs/filesystem-format.md)");

    // And the checked-in bytes, not the ones just made, open and read.
    let mut rebuilt = vec![0u8; 256 * BLOCK];
    for line in golden.lines().filter(|l| !l.starts_with('#')) {
        let (number, body) = line.split_once(' ').unwrap();
        let at = number.parse::<usize>().unwrap() * BLOCK;
        for (i, pair) in body.as_bytes().chunks(2).enumerate() {
            rebuilt[at + i] = u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap();
        }
    }
    let mut fs = Fs::open(MemDevice::from_image(rebuilt), OpenOptions { read_only: true, ..OpenOptions::default() }).unwrap();
    let root = fs.root();
    let small = fs.lookup(None, &root, "dir/inline").unwrap();
    assert_eq!(fs.read(None, &small, 0, 100).unwrap(), b"kept in the tree");
    assert_eq!(fs.get_attr(None, &small, "user.kind").unwrap().as_deref(), Some(&b"text"[..]));
    let chunked = fs.lookup(None, &root, "chunked").unwrap();
    assert_eq!(fs.read(None, &chunked, 0, 10_000).unwrap(), pattern(42, 6000));
    assert_eq!(fs.commit_info(fs.head()).unwrap().note, "golden");
    sound(&mut fs).unwrap();
}

/// Not a gate: `cargo test -p nacre-fs --release --test volume -- --ignored
/// --nocapture measure`.
#[test]
#[ignore = "a measurement"]
fn measure() {
    use std::time::Instant;
    let report = |what: &str, ops: u64, logical: u64, start: Instant, fs: &Fs<MemDevice>, before: Written| {
        let w = fs.written();
        let total = w.total() - before.total();
        let secs = start.elapsed().as_secs_f64();
        println!(
            "{what}: {ops} ops in {secs:.3} s = {:.0} ops/s; {:.1} MiB/s logical; wrote {total} bytes for {logical} logical = x{:.2} (data {}, volume nodes {}, pool nodes {}, roots {}); {} checkpoints, {} flushes",
            ops as f64 / secs,
            logical as f64 / secs / 1048576.0,
            total as f64 / logical.max(1) as f64,
            w.data_bytes - before.data_bytes,
            w.volume_node_bytes - before.volume_node_bytes,
            w.pool_node_bytes - before.pool_node_bytes,
            w.root_bytes - before.root_bytes,
            w.checkpoints - before.checkpoints,
            w.flushes - before.flushes,
        );
    };
    let mut fs = fresh(131_072); // 512 MiB
    fs.set_retention(Retention::NONE).unwrap();
    let root = fs.root();

    // Small files, one transaction each, a checkpoint every 1000.
    let (start, before) = (Instant::now(), fs.written());
    let body = pattern(1, 1000);
    for i in 0..20_000u64 {
        with(&mut fs, Durability::Atomic, |fs, t| {
            let f = fs.create_file(t, &root, &format!("small-{i}"))?;
            fs.write(t, &f, 0, &body)
        })
        .unwrap();
        if i % 1000 == 999 {
            fs.checkpoint().unwrap();
        }
    }
    report("create 20000 files of 1000 bytes, checkpoint per 1000", 20_000, 20_000 * 1000, start, &fs, before);

    // The same, each one durable.
    let (start, before) = (Instant::now(), fs.written());
    for i in 0..2000u64 {
        with(&mut fs, Durability::Durable, |fs, t| {
            let f = fs.create_file(t, &root, &format!("durable-{i}"))?;
            fs.write(t, &f, 0, &body)
        })
        .unwrap();
    }
    report("create 2000 files of 1000 bytes, each durable", 2000, 2000 * 1000, start, &fs, before);

    // A large file written in order, 1 MiB at a time.
    let (start, before) = (Instant::now(), fs.written());
    let mega = pattern(2, 1 << 20);
    let big = with(&mut fs, Durability::Atomic, |fs, t| fs.create_file(t, &root, "big")).unwrap();
    for i in 0..128u64 {
        with(&mut fs, Durability::Atomic, |fs, t| fs.write(t, &big, i << 20, &mega)).unwrap();
    }
    fs.checkpoint().unwrap();
    report("write 128 MiB in order (128 KiB chunks)", 128, 128 << 20, start, &fs, before);

    // Random 4 KiB overwrites of it, a durable commit every 64.
    let (start, before) = (Instant::now(), fs.written());
    let page = pattern(3, 4096);
    let mut state = 1u64;
    for i in 0..4096u64 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let at = (state >> 33) % (128 << 8) * 4096;
        let durability = if i % 64 == 63 { Durability::Durable } else { Durability::Atomic };
        with(&mut fs, durability, |fs, t| fs.write(t, &big, at, &page)).unwrap();
    }
    report("4096 random 4 KiB overwrites, durable per 64", 4096, 4096 * 4096, start, &fs, before);

    // Reads.
    let start = Instant::now();
    let mut read = 0u64;
    for i in 0..128u64 {
        read += fs.read(None, &big, i << 20, 1 << 20).unwrap().len() as u64;
    }
    let secs = start.elapsed().as_secs_f64();
    println!("read {read} bytes in order, verified: {:.0} MiB/s", read as f64 / secs / 1048576.0);
    let start = Instant::now();
    for i in 0..20_000u64 {
        let f = fs.lookup(None, &root, &format!("small-{}", (i * 7919) % 20_000)).unwrap();
        fs.read(None, &f, 0, 1000).unwrap();
    }
    println!("20000 lookups and reads of small files: {:.0} ops/s", 20_000.0 / start.elapsed().as_secs_f64());
    let start = Instant::now();
    let check = fs.check().unwrap();
    println!("check: {:?}, {} nodes, {} chunks, ok {}", start.elapsed(), check.nodes, check.chunks, check.ok());
    let start = Instant::now();
    let scrub = fs.scrub().unwrap();
    println!("scrub: {:?}, {} bytes, {} errors", start.elapsed(), scrub.bytes, scrub.errors.len());
    println!("{:?}", fs.info());
}

/// A full answer is told apart from the whole one, also where the limit is
/// the number of names that differ.
#[test]
fn a_full_list_of_changed_names_says_that_there_are_more() {
    let mut fs = fresh(512);
    let root = fs.root();
    file(&mut fs, "kept", b"x").unwrap();
    let old = fs.head();
    for name in ["a", "b", "c"] {
        file(&mut fs, name, b"y").unwrap();
    }
    let new = fs.head();
    let names = |fs: &mut Fs<_>, limit| {
        let (names, listed) = fs.names_changed(old, new, root.id(), "", limit, u64::MAX).unwrap();
        (names.into_iter().map(|(name, _)| name).collect::<Vec<_>>(), listed)
    };
    assert_eq!(names(&mut fs, 2), (vec!["a".into(), "b".into()], Listed::Full));
    assert_eq!(names(&mut fs, 3), (vec!["a".into(), "b".into(), "c".into()], Listed::All));
    assert_eq!(names(&mut fs, 4), (vec!["a".into(), "b".into(), "c".into()], Listed::All));
}

/// What the open transaction of a copy that did not finish leaves (`Incoming` aborts it, and then removes the temporary, whose earlier
/// pieces it committed every 512 KiB: that part is the boot's, where the pieces are real): the file that was there is whole, nothing of the
/// new one is, and the free blocks are what they were.
#[test]
fn an_aborted_copy_leaves_the_older_file_whole_and_the_free_blocks_as_they_were() {
    let mut fs = fresh(2048);
    let root = fs.root();
    let old = pattern(7, 300_000);
    with(&mut fs, Durability::Durable, |fs, t| {
        let file = fs.create_file_with(t, &root, "big", 12)?;
        fs.write(t, &file, 0, &old)
    })
    .unwrap();
    let before = fs.info().free_blocks;
    // Half of a larger file is written under a temporary name, then the transaction is given up.
    let mut t = fs.begin();
    let temporary = fs.create_file_with(&mut t, &root, ".incoming-big", 12).unwrap();
    fs.write(&mut t, &temporary, 0, &pattern(9, 800_000)).unwrap();
    fs.abort(t);
    sound(&mut fs).unwrap();
    assert_eq!(fs.info().free_blocks, before, "the aborted copy kept blocks");
    assert!(fs.lookup(None, &root, ".incoming-big").is_err(), "a part of it stays");
    let file = fs.lookup(None, &root, "big").unwrap();
    assert_eq!(fs.read(None, &file, 0, old.len()).unwrap(), old);
}

/// A copy that the stick's pulling cuts off after several committed pieces (`Incoming` commits every 512 KiB): `abandon` aborts the open
/// transaction and then removes the temporary. What the free blocks do afterwards: the removal frees nothing at once, because the
/// commits that made the pieces still hold their blocks (history keeps every older version of the tree and of the file, for as long as
/// the commits are kept), and what a dropped commit frees waits for reuse until later checkpoints. So the blocks come back when those
/// commits are dropped and a few more checkpoints have passed, and the test counts free plus waiting, as `info` does for the pool (a dropped commit's blocks are in waiting at once; the reuse delay, 3 checkpoints, is what later moves them to free).
#[test]
fn a_copy_cut_off_after_committed_pieces_gives_its_blocks_back_when_history_lets_go() {
    const PIECE: usize = 512 * 1024;
    let mut fs = fresh(4096);
    let root = fs.root();
    let old = pattern(7, 300_000);
    with(&mut fs, Durability::Durable, |fs, t| {
        let file = fs.create_file_with(t, &root, "big", 12)?;
        fs.write(t, &file, 0, &old)
    })
    .unwrap();
    let account = |fs: &Fs<MemDevice>| fs.info().free_blocks + fs.info().waiting_blocks;
    let before = account(&fs);
    let temporary = with(&mut fs, Durability::Durable, |fs, t| fs.create_file_with(t, &root, ".incoming-big", 12)).unwrap();
    for n in 0..4 {
        // Each piece its own commit, as `Incoming` makes them.
        with(&mut fs, Durability::Durable, |fs, t| fs.write(t, &temporary, (n * PIECE) as u64, &pattern(9 + n as u64, PIECE))).unwrap();
    }
    let held = account(&fs);
    assert!(held + 512 <= before, "four pieces of 512 KiB took {} blocks", before - held);
    // The open transaction at the cut, given up; then the temporary removed.
    let mut t = fs.begin();
    fs.write(&mut t, &temporary, (4 * PIECE) as u64, &pattern(20, 100_000)).unwrap();
    fs.abort(t);
    with(&mut fs, Durability::Durable, |fs, t| fs.remove(t, &root, ".incoming-big")).unwrap();
    // The removal alone frees nothing: the older commits hold the pieces. History is what keeps them.
    let history = fs.usage().unwrap().history_blocks;
    assert!(history >= 512, "history holds {history} blocks");
    assert!(fs.lookup(None, &root, ".incoming-big").is_err(), "a part of it stays");
    // Let the older commits go, and make a few checkpoints.
    for commit in fs.commits().unwrap() {
        if commit.sequence != fs.head() {
            let _ = fs.drop_commit(commit.sequence);
        }
    }
    for n in 0..6 {
        with(&mut fs, Durability::Durable, |fs, t| fs.create_file(t, &root, &format!("t{n}")).map(drop)).unwrap();
    }
    sound(&mut fs).unwrap();
    // What is left short is the few files made to pass the time and the tree nodes and roots the checkpoints wrote.
    let after = account(&fs);
    assert!(after + 64 >= before, "{} blocks of the cut copy did not come back (before {before}, after {after})", before - after);
    let file = fs.lookup(None, &root, "big").unwrap();
    assert_eq!(fs.read(None, &file, 0, old.len()).unwrap(), old);
}
