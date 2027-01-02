//! A part leaves a pool (`docs/filesystem-format.md` 5.4 and 14.2): what it held
//! moves, every file and version stays, and the partition ends free. Power cuts
//! are in `promises.rs`, random changes beside a move in `model.rs`.

mod common;

use common::{fresh, pattern, sound, with};
use nacre_fs::format::{Label, PartState, UNIT};
use nacre_fs::*;

const BLOCK: usize = 4096;

fn put<D: BlockDevice>(fs: &mut Fs<D>, name: &str, data: &[u8]) -> Result<(), Error> {
    let root = fs.root();
    with(fs, Durability::Durable, |fs, t| {
        let file = match fs.lookup(Some(t), &root, name) {
            Err(Error::NotFound) => fs.create_file(t, &root, name)?,
            found => found?,
        };
        fs.write(t, &file, 0, data)
    })
}

fn get<D: BlockDevice>(fs: &mut Fs<D>, name: &str) -> Result<Vec<u8>, Error> {
    let root = fs.root();
    let file = fs.lookup(None, &root, name)?;
    fs.read(None, &file, 0, 1 << 20)
}

fn join<D: BlockDevice>(fs: &mut Fs<D>, dev: D, id: u8) {
    fs.set_smallest_part(256);
    fs.join(dev, [id; 16]).unwrap();
}

/// Steps until nothing more can be done: what the last one said, and how many.
/// The checker passes after each that left nothing unwritten.
fn run<D: BlockDevice>(fs: &mut Fs<D>, slice: Slice) -> (Moving, u32) {
    for n in 1.. {
        let moving = fs.move_some(slice).unwrap();
        if !fs.unsaved() {
            sound(fs).unwrap_or_else(|e| panic!("step {n}, {:?}: {e}", fs.separation()));
        }
        if moving != Moving::More {
            return (moving, n);
        }
        assert!(n < 100_000, "it does not end: {:?}", fs.separation());
    }
    unreachable!()
}

/// Every file, now and at each kept commit.
type All = Vec<(u64, Vec<(String, Vec<u8>)>)>;

fn all<D: BlockDevice>(fs: &mut Fs<D>) -> All {
    let root = fs.root();
    let commits: Vec<u64> = fs.commits().unwrap().iter().map(|commit| commit.sequence).collect();
    commits
        .into_iter()
        .map(|commit| {
            let then = fs.open_at(&root, commit).unwrap();
            let names = fs.list(None, &then, None, 1000).unwrap();
            let read = |fs: &mut Fs<D>, name: &str| {
                let file = fs.lookup(None, &then, name).unwrap();
                fs.read(None, &file, 0, 1 << 20).unwrap()
            };
            (commit, names.into_iter().map(|entry| (entry.name.clone(), read(fs, &entry.name))).collect())
        })
        .collect()
}

/// Two parts with files, old versions and a few chunks on both.
fn two() -> Fs<MemDevice> {
    let mut fs = fresh(700);
    for n in 0..6 {
        put(&mut fs, &format!("f{n}"), &pattern(n, 9000 * (n as usize + 1))).unwrap();
    }
    // The free space is used in turn: after this the rest goes on both parts.
    let root = fs.root();
    for _ in 0..9 {
        put(&mut fs, "large", &pattern(99, 200_000)).unwrap();
        let large = fs.head();
        with(&mut fs, Durability::Durable, |fs, t| fs.remove(t, &root, "large")).unwrap();
        fs.drop_commit(large).unwrap();
        fs.checkpoint().unwrap();
    }
    join(&mut fs, MemDevice::new(900), 2);
    for round in 0..4 {
        for n in 0..6 {
            put(&mut fs, &format!("f{n}"), &pattern(round * 10 + n, 7000 * (n as usize + 1))).unwrap();
        }
    }
    let second = fs.parts()[1].first;
    let (there, here): (Vec<_>, Vec<_>) = fs.live_runs().unwrap().into_iter().partition(|run| run.address >= second);
    assert!(there.len() > 5 && here.len() > 5, "{} and {}", here.len(), there.len());
    fs
}

/// Either part leaves, the one the volume began on too, in slices of several
/// sizes. Every file and version is there, the volume opens without the
/// partition, and that can join again.
#[test]
fn either_part_leaves_and_everything_stays() {
    for which in [0, 1] {
        for slice in [Slice::default(), Slice { blocks: 1, pieces: 1 }, Slice { blocks: 5, pieces: 3 }] {
            let mut fs = two();
            let before = all(&mut fs);
            let id = fs.parts()[which].id;
            fs.separate(&id).unwrap();
            let separation = fs.separation().unwrap();
            assert!(separation.state == PartState::Leaving && separation.left > 20, "{separation:?}");
            assert_eq!(run(&mut fs, slice).0, Moving::Done);
            assert_eq!((fs.parts().len(), fs.separation()), (1, None));
            assert!(all(&mut fs) == before);
            let gone = fs.take_separated().unwrap();
            for block in (0..65).chain(gone.info().blocks - 65..gone.info().blocks) {
                assert!(gone.image()[block as usize * BLOCK..][..BLOCK].iter().all(|&byte| byte == 0), "{block}");
            }
            assert!(fs.check().unwrap().moved_blocks > 20);
            assert!(fs.scrub().unwrap().errors.is_empty());

            let mut devices = fs.into_devices();
            assert_eq!(devices.len(), 1);
            let mut fs = Fs::open(devices.remove(0), OpenOptions::default()).unwrap();
            assert!(all(&mut fs) == before);
            put(&mut fs, "f1", b"after").unwrap();
            sound(&mut fs).unwrap();
            // It comes again under another identifier and other addresses, and
            // the other part leaves: what was moved once is moved once more.
            let firsts: Vec<u64> = fs.parts().iter().map(|part| part.first).collect();
            join(&mut fs, gone, 9);
            assert!(fs.parts()[1].first > firsts[0].max(2 * UNIT));
            let (before, old) = (all(&mut fs), fs.parts()[0].id);
            fs.separate(&old).unwrap();
            assert_eq!(run(&mut fs, slice).0, Moving::Done);
            assert!(all(&mut fs) == before && fs.scrub().unwrap().errors.is_empty());
        }
    }
}

/// When the versions that use a moved block go, its item goes, and in the end
/// the table is empty.
#[test]
fn the_moved_table_goes_with_what_it_is_for() {
    let mut fs = two();
    let id = fs.parts()[0].id;
    fs.separate(&id).unwrap();
    assert_eq!(run(&mut fs, Slice::default()).0, Moving::Done);
    let (moved, mut last) = (fs.check().unwrap().moved_blocks, u64::MAX);
    let root = fs.root();
    with(&mut fs, Durability::Durable, |fs, t| (0..6).try_for_each(|n| fs.remove(t, &root, &format!("f{n}")))).unwrap();
    for commit in fs.commits().unwrap().iter().map(|commit| commit.sequence).collect::<Vec<_>>() {
        if commit != fs.head() {
            fs.drop_commit(commit).unwrap();
            fs.checkpoint().unwrap();
            sound(&mut fs).unwrap();
            let now = fs.check().unwrap().moved_blocks;
            assert!(now <= last);
            last = now;
        }
    }
    // The tree the removal left may hold a node that was moved, and no more.
    assert!(moved > 20 && last <= 8, "{moved} and then {last}");
}

/// Stopped on the way, the part is in use again, and can leave later.
#[test]
fn a_separation_can_be_stopped() {
    let mut fs = two();
    let before = all(&mut fs);
    let id = fs.parts()[0].id;
    for steps in [0, 1, 3, 8, 20, 60] {
        fs.separate(&id).unwrap();
        for _ in 0..steps {
            fs.move_some(Slice { blocks: 3, pieces: 2 }).unwrap();
        }
        fs.stop_separating().unwrap();
        assert_eq!((fs.separation(), fs.parts().len()), (None, 2));
        sound(&mut fs).unwrap();
        assert!(all(&mut fs) == before);
        let devices = fs.into_devices();
        fs = Fs::open_parts(devices, OpenOptions::default()).unwrap();
        sound(&mut fs).unwrap();
    }
    put(&mut fs, "new", &pattern(5, 200_000)).unwrap();
    assert_eq!(fs.move_some(Slice::default()), Ok(Moving::Done));
    fs.separate(&id).unwrap();
    assert_eq!(run(&mut fs, Slice::default()).0, Moving::Done);
    assert_eq!(get(&mut fs, "new").unwrap(), pattern(5, 200_000));
    sound(&mut fs).unwrap();
}

/// Who may not leave, and when nobody can.
#[test]
fn what_is_refused() {
    let mut only = fresh(400);
    let id = only.parts()[0].id;
    assert!(matches!(only.separate(&id), Err(Error::NotSeparated(_))));
    assert_eq!(only.separate(&[9; 16]), Err(Error::NotFound));
    assert_eq!(only.stop_separating(), Err(Error::NotFound));

    let mut fs = two();
    join(&mut fs, MemDevice::new(700), 3);
    let (one, two) = (fs.parts()[0].id, fs.parts()[1].id);
    fs.separate(&one).unwrap();
    assert!(matches!(fs.separate(&two), Err(Error::NotSeparated(_))));
    // One may join meanwhile, and the fifth may not, the leaving one counted.
    join(&mut fs, MemDevice::new(300), 4);
    assert!(matches!(fs.join(MemDevice::new(300), [5; 16]), Err(Error::NotJoined(_))));
    while fs.separation().is_some_and(|separation| separation.state == PartState::Leaving) {
        fs.move_some(Slice::default()).unwrap();
    }
    assert!(matches!(fs.stop_separating(), Err(Error::NotSeparated(_))));
    assert_eq!(run(&mut fs, Slice::default()).0, Moving::Done);
    assert_eq!(fs.parts().len(), 3);
    fs.separate(&two).unwrap();
    assert_eq!(run(&mut fs, Slice::default()).0, Moving::Done);
    sound(&mut fs).unwrap();
}

/// With too little room it does not begin, says how much is missing, and gives
/// up nothing; with that much more it does, also where the free blocks lie apart.
#[test]
fn it_needs_room_and_says_how_much() {
    let mut fs = fresh(1200);
    for n in 0..60 {
        put(&mut fs, &format!("s{n}"), &pattern(n, 4096 + 200)).unwrap();
    }
    join(&mut fs, MemDevice::new(600), 2);
    // Full of what stays, in pieces.
    let mut n = 0;
    while fs.info().free_blocks > 300 {
        put(&mut fs, &format!("t{n}"), &pattern(n, 8192 + 100)).unwrap();
        n += 1;
    }
    let id = fs.parts()[0].id;
    let (commits, room) = (fs.commits().unwrap().len(), fs.room_to_separate(&id).unwrap());
    assert!(room.missing > 0 && room.holds > room.free, "{room:?}");
    let Err(Error::RoomMissing(missing)) = fs.separate(&id) else { panic!("it began") };
    assert_eq!((fs.commits().unwrap().len(), fs.separation()), (commits, None));
    sound(&mut fs).unwrap();
    // One partition more, one block too small for it and then large enough.
    // What the joining itself writes comes on top.
    let before = all(&mut fs);
    let mut devices = fs.into_devices();
    let images: Vec<_> = devices.drain(..).map(MemDevice::into_image).collect();
    let open = || Fs::open_parts(images.iter().cloned().map(MemDevice::from_image).collect(), OpenOptions::default()).unwrap();
    for (more, begins) in [(missing.saturating_sub(40), false), (missing + 40, true)] {
        let mut fs = open();
        join(&mut fs, MemDevice::new(more + 130), 3);
        let began = fs.separate(&id);
        assert_eq!(began.is_ok(), begins, "{missing} missing, {more} more: {began:?}");
        if begins {
            assert_eq!(run(&mut fs, Slice::default()).0, Moving::Done);
        }
        assert!(all(&mut fs) == before);
        sound(&mut fs).unwrap();
    }
}

/// Programs write, remove and read while a part leaves, and fill the volume:
/// they are refused before the move runs out of room.
#[test]
fn programs_go_on_and_cannot_take_the_room() {
    let mut fs = two();
    join(&mut fs, MemDevice::new(700), 3);
    let id = fs.parts()[1].id;
    fs.separate(&id).unwrap();
    let (mut refused, mut expected) = (0, std::collections::BTreeMap::new());
    for n in 0..40_000u64 {
        if n % 2 == 0 {
            let (name, data) = (format!("p{}", n % 46), pattern(n, 60_000));
            fs.pin(&format!("pin{n}"), fs.head()).unwrap();
            match put(&mut fs, &name, &data) {
                Ok(()) => drop(expected.insert(name, data)),
                Err(Error::NoSpace) => refused += 1,
                Err(e) => panic!("{n}: {e:?}"),
            }
        }
        match fs.move_some(Slice { blocks: 1, pieces: 1 }).unwrap() {
            Moving::More => {}
            Moving::Done => break,
            other => panic!("{n}: {other:?}, {:?}", fs.separation()),
        }
        assert!(n < 39_000, "it does not end: {:?}", fs.separation());
    }
    assert!(refused > 5, "{refused}");
    for (name, data) in &expected {
        assert!(get(&mut fs, name).unwrap() == *data, "{name}");
    }
    sound(&mut fs).unwrap();
}

/// The other part has its free space in single blocks: what moves is cut into as
/// many pieces. Then the volume is filled, and every file can still be removed,
/// each freeing blocks with an item each, without the volume failing (format
/// note, 8.1).
#[test]
fn into_single_blocks_and_out_of_a_full_volume() {
    let mut fs = fresh(520);
    let root = fs.root();
    fs.set_retention(Retention::NONE).unwrap();
    let forget = |fs: &mut Fs<MemDevice>| {
        // What was the head until now goes too.
        fs.checkpoint().unwrap();
        fs.apply_retention(WallClock::Unconfirmed, 100).unwrap();
        for _ in 0..5 {
            fs.set_retention(Retention::NONE).unwrap();
            fs.checkpoint().unwrap();
        }
    };
    let small = |fs: &mut Fs<MemDevice>, name: &str, seed: u64| {
        with(fs, Durability::Durable, |fs, t| {
            let file = fs.create_file_with(t, &root, name, 12)?;
            fs.write(t, &file, 0, &pattern(seed, BLOCK))
        })
    };
    for n in 0..5 {
        put(&mut fs, &format!("large{n}"), &pattern(n, 130_000)).unwrap();
    }
    forget(&mut fs);
    join(&mut fs, MemDevice::new(2200), 2);
    let mut made = 0;
    while fs.info().free_blocks > 500 {
        with(&mut fs, Durability::Durable, |fs, t| {
            (0..40).try_for_each(|n| {
                let file = fs.create_file_with(t, &root, &format!("s{}", made + n), 12)?;
                fs.write(t, &file, 0, &pattern(made + n, BLOCK))
            })
        })
        .unwrap();
        made += 40;
        forget(&mut fs);
    }
    for n in (0..made).step_by(2) {
        with(&mut fs, Durability::Atomic, |fs, t| fs.remove(t, &root, &format!("s{n}"))).unwrap();
    }
    forget(&mut fs);
    let id = fs.parts()[0].id;
    let holds = fs.room_to_separate(&id).unwrap();
    assert_eq!(holds.missing, 0, "{holds:?}");
    fs.separate(&id).unwrap();
    assert_eq!(run(&mut fs, Slice::default()).0, Moving::Done);
    assert!(fs.scrub().unwrap().errors.is_empty());
    let report = fs.check().unwrap();
    println!("{} blocks moved of {}, {made} small files", report.moved_blocks, holds.holds);
    assert!(report.moved_blocks > 200, "{report:?}");
    for n in 0..5 {
        assert!(get(&mut fs, &format!("large{n}")).unwrap() == pattern(n, 130_000));
    }

    let mut more = 0;
    while small(&mut fs, &format!("m{more}"), more).is_ok() {
        more += 1;
    }
    assert!(more > 10 && !fs.info().failed, "{more}");
    let names: Vec<String> = fs.list(None, &root, None, 10_000).unwrap().into_iter().map(|entry| entry.name).collect();
    for name in &names {
        with(&mut fs, Durability::Durable, |fs, t| fs.remove(t, &root, name)).unwrap_or_else(|e| panic!("{name}: {e:?}"));
    }
    sound(&mut fs).unwrap();
    forget(&mut fs);
    assert!(fs.check().unwrap().moved_blocks <= 8);
    sound(&mut fs).unwrap();
}

/// A program changes the volume and does not wait for it, or drops a version,
/// before every step of a move, in a volume whose own records fill several
/// leaves. After each step every block is one thing. Stopped after any number of
/// steps, the volume is filled and everything reads as it was written.
#[test]
fn changes_that_nobody_waits_for_between_any_two_steps() {
    const FILES: u64 = 6;
    const PIECES: u64 = 40;
    for (rounds, leaves) in [(2, 1), (5, 1), (8, 2), (12, 3), (25, 4)] {
        changes_between_steps(rounds, leaves, FILES, PIECES);
    }
}

/// So many old versions that the pool's tree has `leaves` nodes at least.
fn changes_between_steps(rounds: u64, leaves: u64, files: u64, pieces: u64) {
    #![allow(non_snake_case)]
    let (FILES, PIECES) = (files, pieces);
    let mut fs = fresh(5000);
    let root = fs.root();
    let piece = |seed: u64| pattern(seed, BLOCK);
    let mut now: Vec<Vec<u64>> = (0..FILES).map(|file| (0..PIECES).map(|n| file * 1000 + n).collect()).collect();
    for file in 0..FILES {
        with(&mut fs, Durability::Durable, |fs, t| {
            let made = fs.create_file_with(t, &root, &format!("f{file}"), 12)?;
            (0..PIECES).try_for_each(|n| fs.write(t, &made, n * BLOCK as u64, &piece(now[file as usize][n as usize])))
        })
        .unwrap();
    }
    let write = |fs: &mut Fs<MemDevice>, now: &mut Vec<Vec<u64>>, file: u64, n: u64, seed: u64, durability| {
        now[file as usize][n as usize] = seed;
        with(fs, durability, |fs, t| {
            let file = fs.lookup(Some(t), &root, &format!("f{file}"))?;
            fs.write(t, &file, n * BLOCK as u64, &piece(seed))
        })
    };
    // Old versions of pieces that lie apart: the dead list is long.
    for round in 0..rounds {
        for file in 0..FILES {
            for n in (round % 5..PIECES).step_by(5) {
                write(&mut fs, &mut now, file, n, 100_000 + round * 1000 + file * 100 + n, Durability::Atomic).unwrap();
            }
        }
        fs.checkpoint().unwrap();
    }
    assert!(fs.check().unwrap().pool_blocks >= leaves * 4, "{rounds} rounds: {:?}", fs.check().unwrap());
    join(&mut fs, MemDevice::new(7000), 2);
    let id = fs.parts()[0].id;
    let images: Vec<Vec<u8>> = fs.devices().map(|device| device.image().to_vec()).collect();
    for (case, steps) in [0, 1, 2, 3, 4, 5, 7, 9, 13, 30, 90, 5000].into_iter().flat_map(|steps| [(0, steps), (1, steps), (2, steps)]) {
        let mut fs = Fs::open_parts(images.iter().cloned().map(MemDevice::from_image).collect(), OpenOptions::default()).unwrap();
        let mut now = now.clone();
        let context = |at: u64| format!("{rounds} rounds, case {case}, {steps} steps, at {at}");
        fs.separate(&id).unwrap();
        let mut done = false;
        for at in 0..steps {
            // In the second case nothing but versions go at first.
            if at < 150 && (case == 0 || case == 2 && at % 3 == 0 || case == 1 && at > 5) {
                let (file, n) = (at % FILES, at * 7 % PIECES);
                write(&mut fs, &mut now, file, n, 900_000 + at, Durability::Atomic).unwrap();
            }
            if case == 1 && at < 30 {
                let commits = fs.commits().unwrap();
                match fs.drop_commit(commits[commits.len() / 2].sequence) {
                    Ok(_) | Err(Error::Pinned) => {}
                    Err(e) => panic!("{}: {e:?}", context(at)),
                }
            }
            common::adds_up(&mut fs).unwrap_or_else(|e| panic!("{} before the step: {e}", context(at)));
            done = fs.move_some(Slice { blocks: 32, pieces: 8 }).unwrap() == Moving::Done;
            common::adds_up(&mut fs).unwrap_or_else(|e| panic!("{} after the step: {e}", context(at)));
            if done {
                break;
            }
        }
        assert!(done || steps != 5000, "{}", context(steps));
        if !done {
            match fs.stop_separating() {
                Ok(()) | Err(Error::NotSeparated(_)) => {}
                Err(e) => panic!("{}: {e:?}", context(steps)),
            }
        }
        let mut more = 0;
        while more < 40 && put(&mut fs, &format!("more{more}"), &pattern(more, 200_000)).is_ok() {
            more += 1;
        }
        common::adds_up(&mut fs).unwrap();
        sound(&mut fs).unwrap();
        for n in 0..more {
            assert!(get(&mut fs, &format!("more{n}")).unwrap() == pattern(n, 200_000), "{}", context(steps));
        }
        for (file, pieces) in now.iter().enumerate() {
            let want: Vec<u8> = pieces.iter().flat_map(|&seed| piece(seed)).collect();
            assert!(get(&mut fs, &format!("f{file}")).unwrap() == want, "{}", context(steps));
        }
        assert!(fs.scrub().unwrap().errors.is_empty(), "{}", context(steps));
    }
}

/// A program that writes between any two steps does not hold a move up: with a
/// change unwritten before every step, it ends.
#[test]
fn a_write_before_every_step_does_not_keep_a_move_from_its_end() {
    for slice in [Slice::default(), Slice { blocks: 8, pieces: 2 }] {
        let mut fs = two();
        let (root, id) = (fs.root(), fs.parts()[0].id);
        with(&mut fs, Durability::Durable, |fs, t| fs.create_file_flagged(t, &root, "now", 12, FileFlags::NO_HISTORY)).unwrap();
        fs.separate(&id).unwrap();
        let mut steps = 0u32;
        loop {
            with(&mut fs, Durability::Atomic, |fs, t| {
                let file = fs.lookup(Some(t), &root, "now")?;
                fs.write(t, &file, 0, &steps.to_le_bytes())
            })
            .unwrap();
            assert!(fs.unsaved());
            match fs.move_some(slice).unwrap() {
                Moving::More => {}
                Moving::Done => break,
                other => panic!("step {steps}: {other:?}, {:?}", fs.separation()),
            }
            common::adds_up(&mut fs).unwrap_or_else(|e| panic!("step {steps}: {e}"));
            steps += 1;
            assert!(steps < 3000, "it does not end: {:?}", fs.separation());
        }
        assert!(get(&mut fs, "now").unwrap() == steps.to_le_bytes());
        fs.checkpoint().unwrap();
        sound(&mut fs).unwrap();
        assert!(fs.scrub().unwrap().errors.is_empty());
    }
}

/// A device on which some blocks do not read.
struct Bad {
    inner: MemDevice,
    bad: std::collections::BTreeSet<u64>,
}

impl BlockDevice for Bad {
    fn info(&self) -> DeviceInfo {
        self.inner.info()
    }
    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        let end = block + (buffer.len() / BLOCK) as u64;
        match self.bad.range(block..end).next() {
            Some(&bad) => Err(DeviceError::Medium(bad)),
            None => self.inner.read(block, buffer),
        }
    }
    fn write(&mut self, block: u64, data: &[u8], fua: bool) -> Result<(), DeviceError> {
        self.inner.write(block, data, fua)
    }
    fn flush(&mut self) -> Result<(), DeviceError> {
        self.inner.flush()
    }
}

/// What is named in steps and in pages is what the walk over everything found,
/// whatever the steps read: each file and version of it is in the list of one
/// that is no newer, and what is there today is said to be. The name of a file is
/// its own here, in whatever folder it was.
fn in_pages<D: BlockDevice>(fs: &mut Fs<D>, all: &[Unread]) -> usize {
    use nacre_fs::unread::{Lost, Naming, PAGE};
    let head = fs.head();
    let file = |path: &Option<String>| path.as_ref().map(|path| path.rsplit('/').next().unwrap().to_string());
    let mut first: Option<std::collections::BTreeMap<(u64, Option<String>), bool>> = None;
    for nodes in [1, 2, 7, 100_000] {
        let (mut naming, mut found, mut steps) = (Naming::default(), Vec::new(), 0);
        loop {
            while !fs.name_unread(&mut naming, nodes).unwrap() {
                steps += 1;
                assert!(naming.page().count() == 0 && steps < 1_000_000);
            }
            let page: Vec<Lost> = naming.page().cloned().collect();
            assert!(page.len() <= PAGE + 1 && (page.len() >= PAGE || naming.is_last()), "{}", page.len());
            found.extend(page);
            if naming.is_last() {
                break;
            }
            naming.next_page();
        }
        for lost in &found {
            let seen = Unread { commit: if lost.now { head } else { lost.commit }, path: lost.path.clone() };
            assert!(all.contains(&seen) && lost.path.as_ref().is_none_or(|path| !path.contains("...")), "{nodes}: {lost:?} is not lost");
            assert!(all.iter().any(|unread| unread.commit == lost.commit && file(&unread.path) == file(&lost.path)), "{nodes}: {lost:?}");
        }
        for unread in all {
            let is = |lost: &&Lost| lost.commit <= unread.commit && file(&lost.path) == file(&unread.path) && (lost.now || unread.commit != head);
            assert!(found.iter().any(|lost| is(&lost)), "{nodes}: {unread:?} is not named");
        }
        // Two blocks of one file may be on two pages, and then it is named twice.
        let mut once = std::collections::BTreeMap::new();
        for lost in found {
            *once.entry((lost.commit, file(&lost.path))).or_insert(false) |= lost.now;
        }
        println!("{} lost, {nodes} nodes in a step: {steps} steps for the last page", once.len());
        assert!(first.get_or_insert_with(|| once.clone()) == &once, "{nodes}: {first:?}, and now {once:?}");
    }
    first.unwrap().len()
}

/// Many files in folders, with old versions, some moved since, and one that
/// keeps no history. A quarter of what one part has does not read. While the names
/// are asked for, a version goes: the search goes on.
#[test]
fn what_is_lost_is_named_in_pages() {
    const FILES: u64 = 240;
    let mut fs = fresh(3000);
    let root = fs.root();
    let path = |n: u64| format!("d{}/e/x{n}", n / 40);
    with(&mut fs, Durability::Durable, |fs, t| {
        fs.create_dir(t, &root, "moved")?;
        for n in 0..FILES.div_ceil(40) {
            let dir = fs.create_dir(t, &root, &format!("d{n}"))?;
            fs.create_dir(t, &dir, "e")?;
        }
        Ok(())
    })
    .unwrap();
    for some in 0..FILES / 40 {
        with(&mut fs, Durability::Durable, |fs, t| {
            let dir = fs.lookup(Some(t), &root, &format!("d{some}/e"))?;
            (some * 40..(some + 1) * 40).try_for_each(|n| {
                let file = fs.create_file(t, &dir, &format!("x{n}"))?;
                fs.write(t, &file, 0, &pattern(n, 9000))
            })
        })
        .unwrap();
    }
    let kept = with(&mut fs, Durability::Durable, |fs, t| fs.create_file_flagged(t, &root, "now", 12, FileFlags::NO_HISTORY)).unwrap();
    for round in 0..4 {
        with(&mut fs, Durability::Durable, |fs, t| fs.write(t, &kept, 0, &pattern(round, 20_000))).unwrap();
        with(&mut fs, Durability::Durable, |fs, t| {
            (round..FILES).step_by(9).try_for_each(|n| {
                let file = fs.lookup(Some(t), &root, &path(n))?;
                fs.write(t, &file, 0, &pattern(n + round, 9000))
            })
        })
        .unwrap();
    }
    with(&mut fs, Durability::Durable, |fs, t| {
        let to = fs.lookup(Some(t), &root, "moved")?;
        (0..FILES).step_by(5).try_for_each(|n| {
            let from = fs.lookup(Some(t), &root, &format!("d{}/e", n / 40))?;
            fs.rename(t, &from, &format!("x{n}"), &to, &format!("x{n}"))
        })
    })
    .unwrap();
    join(&mut fs, MemDevice::new(4000), 2);
    let runs = fs.live_runs().unwrap();
    let chunks: Vec<_> = runs.iter().filter(|run| run.what == "chunk").collect();
    let places: Vec<u64> = chunks.iter().step_by(4).map(|run| fs.places(run.address, run.blocks).unwrap()[0]).filter(|at| at.0 == 0).map(|at| at.1).collect();
    assert!(places.len() > 60, "{}", places.len());
    let id = fs.parts()[0].id;
    fs.separate(&id).unwrap();
    let mut devices: Vec<Bad> = fs.into_devices().into_iter().map(|inner| Bad { inner, bad: Default::default() }).collect();
    devices[0].bad.extend(&places);
    let mut fs = Fs::open_parts(devices, OpenOptions::default()).unwrap();
    while fs.move_some(Slice::default()).unwrap() == Moving::More {}
    assert_eq!(fs.separation().unwrap().unread, places.len() as u64);
    let named = fs.unread_files().unwrap();
    let count = in_pages(&mut fs, &named);
    assert!(count > 3 * nacre_fs::unread::PAGE, "{count}");

    // A version goes in the middle, and the newest is another one. The service
    // asks for 16 nodes a step; here a step has a quarter of that, and the version
    // that goes is the one that is being read, again and again.
    let mut naming = nacre_fs::unread::Naming::default();
    let (mut steps, mut found) = (0, Vec::new());
    loop {
        if fs.name_unread(&mut naming, 4).unwrap() {
            found.extend(naming.page().cloned());
            if naming.is_last() {
                break;
            }
            naming.next_page();
        }
        steps += 1;
        assert!(steps < 100_000, "it does not end: {} found, {} commits", found.len(), fs.commits().unwrap().len());
        if steps % 40 == 0 && fs.commits().unwrap().len() > 3 {
            let old = fs.commits().unwrap()[1].sequence;
            fs.drop_commit(old).unwrap();
            put(&mut fs, "other", &pattern(steps, 100)).unwrap();
            fs.checkpoint().unwrap();
        }
    }
    println!("with versions going: {} named, {steps} steps", found.len());
    // What is there today is named all the same.
    let head = fs.head();
    for unread in fs.unread_files().unwrap().iter().filter(|unread| unread.commit == head) {
        assert!(found.iter().any(|lost| lost.now && lost.path == unread.path), "{unread:?}");
    }
}

/// Blocks that do not read are passed by, and named by the files that have them.
/// The part leaves once those are removed, or given up, and then they read as
/// an error and never as anything else.
#[test]
fn blocks_that_do_not_read() {
    for give_up in [false, true] {
        for twice in [false, true] {
            let devices = two().into_devices();
            let bad = |inner| Bad { inner, bad: Default::default() };
            let mut fs = Fs::open_parts(devices.into_iter().map(bad).collect(), OpenOptions::default()).unwrap();
            if twice {
                // What lies on the second part was moved there from the first.
                let first = fs.parts()[0].id;
                fs.separate(&first).unwrap();
                assert_eq!(run(&mut fs, Slice::default()).0, Moving::Done);
                join(&mut fs, bad(MemDevice::new(900)), 7);
            }
            let id = [2; 16];
            let part = fs.parts().iter().position(|part| part.id == id).unwrap();
            // Two blocks of a chunk of an old version, and one of the newest.
            let root = fs.root();
            let (head, runs) = (fs.head(), fs.live_runs().unwrap());
            let mut places = Vec::new();
            for run in runs.iter().filter(|run| run.what == "chunk" && run.blocks > 2) {
                let at = fs.places(run.address, run.blocks).unwrap();
                if at[0].0 == part && places.len() < 3 {
                    places.push((at[0].1, run.commit));
                }
            }
            assert_eq!(places.len(), 3);
            let before = all(&mut fs);
            fs.separate(&id).unwrap();
            let mut devices = fs.into_devices();
            devices[part].bad.extend(places.iter().map(|place| place.0));
            let mut fs = Fs::open_parts(devices, OpenOptions::default()).unwrap();
            let (moving, _) = run(&mut fs, Slice::default());
            let separation = fs.separation().unwrap();
            assert_eq!((moving, separation.left, separation.unread), (Moving::Unread, 3, 3));
            let named = fs.unread_files().unwrap();
            assert!(!named.is_empty() && named.iter().all(|unread| unread.path.as_ref().is_some_and(|path| path.starts_with('f'))), "{named:?}");
            assert!(places.iter().all(|place| named.iter().any(|unread| unread.commit == place.1)), "{places:?}, {named:?}");
            in_pages(&mut fs, &named);
            if give_up {
                fs.give_up_unread().unwrap();
            } else {
                with(&mut fs, Durability::Durable, |fs, t| (0..6).try_for_each(|n| fs.remove(t, &root, &format!("f{n}")))).unwrap();
                for commit in named.iter().map(|unread| unread.commit).collect::<std::collections::BTreeSet<_>>() {
                    if commit != fs.head() {
                        fs.drop_commit(commit).unwrap();
                    }
                }
            }
            assert_eq!(run(&mut fs, Slice::default()).0, Moving::Done, "{:?}", fs.separation());
            sound(&mut fs).unwrap();
            if give_up {
                // Exactly the files that were named read as errors.
                for (commit, files) in &before {
                    let then = fs.open_at(&root, *commit).unwrap();
                    for (name, data) in files {
                        let file = fs.lookup(None, &then, name).unwrap();
                        let lost = named.contains(&Unread { commit: *commit, path: Some(name.clone()) });
                        match fs.read(None, &file, 0, 1 << 20) {
                            Ok(read) => assert!(!lost && read == *data, "{name} at {commit}"),
                            Err(Error::Mismatch(_)) => assert!(lost, "{name} at {commit}"),
                            Err(e) => panic!("{e:?}"),
                        }
                    }
                }
            } else {
                assert!(fs.scrub().unwrap().errors.is_empty() && fs.head() > head);
            }
        }
    }
}

/// Moved, then stopped, and much later the part leaves after all. What lay at the
/// old places has decayed meanwhile: it does not take the place of good copies.
#[test]
fn an_original_that_decayed_does_not_replace_its_copy() {
    let mut fs = two();
    let before = all(&mut fs);
    let id = fs.parts()[0].id;
    let old: Vec<(u64, u64)> = {
        let runs = fs.live_runs().unwrap();
        runs.iter().filter(|run| run.what != "pool node" && run.address < 2 * UNIT).map(|run| (run.address, run.blocks)).collect()
    };
    let here: Vec<u64> = old.iter().map(|&(address, blocks)| fs.places(address, blocks).unwrap()[0].1).collect();
    fs.separate(&id).unwrap();
    while fs.separation().unwrap().left > 0 || fs.unsaved() {
        fs.move_some(Slice::default()).unwrap();
    }
    fs.stop_separating().unwrap();
    for place in here.iter().step_by(2) {
        fs.device_mut().image_mut()[*place as usize * BLOCK + 33] ^= 1;
    }
    assert!(here.len() > 5 && fs.scrub().unwrap().errors.is_empty(), "{}", here.len());
    fs.separate(&id).unwrap();
    assert_eq!(run(&mut fs, Slice::default()).0, Moving::Done);
    assert!(all(&mut fs) == before && fs.scrub().unwrap().errors.is_empty());
}

/// Free space in single blocks and next to none to spare, a move that has taken
/// many of them since the last checkpoint, and removals between its steps: they
/// are done or refused, and the volume never fails.
#[test]
fn removals_from_a_full_volume_during_a_move_never_fail_it() {
    let small = |fs: &mut Fs<MemDevice>, name: &str, seed: u64, durability| {
        let root = fs.root();
        with(fs, durability, |fs, t| {
            let file = fs.create_file_with(t, &root, name, 12)?;
            fs.write(t, &file, 0, &pattern(seed, BLOCK))
        })
    };
    let mut fs = fresh(520);
    fs.set_retention(Retention::NONE).unwrap();
    let root = fs.root();
    let forget = |fs: &mut Fs<MemDevice>| {
        fs.checkpoint().unwrap();
        fs.apply_retention(WallClock::Unconfirmed, 100).unwrap();
        for _ in 0..5 {
            fs.set_retention(Retention::NONE).unwrap();
            fs.checkpoint().unwrap();
        }
    };
    for n in 0..5 {
        put(&mut fs, &format!("large{n}"), &pattern(n, 130_000)).unwrap();
    }
    forget(&mut fs);
    join(&mut fs, MemDevice::new(2200), 2);
    let mut made = 0;
    while fs.info().free_blocks > 200 {
        small(&mut fs, &format!("s{made}"), made, Durability::Atomic).unwrap();
        made += 1;
        if made % 40 == 0 {
            forget(&mut fs);
        }
    }
    // Every third, so that what is free lies in single blocks all over.
    let id = fs.parts()[0].id;
    for n in (0..made).step_by(3) {
        with(&mut fs, Durability::Atomic, |fs, t| fs.remove(t, &root, &format!("s{n}"))).unwrap();
    }
    forget(&mut fs);
    let images: Vec<Vec<u8>> = fs.devices().map(|device| device.image().to_vec()).collect();
    let (mut began, mut refused, mut removed) = (0, 0, 0);
    for spare in [0, 8, 20, 40, 80, 120] {
        for durable in [false, true] {
            let mut fs = Fs::open_parts(images.iter().cloned().map(MemDevice::from_image).collect(), OpenOptions::default()).unwrap();
            let mut more = 0;
            while fs.room_to_separate(&id).unwrap().for_programs > spare {
                // Full, by the rule for one that adds, before that.
                if small(&mut fs, &format!("m{more}"), more, Durability::Durable).is_err() {
                    break;
                }
                more += 1;
            }
            assert!(!fs.info().failed);
            if fs.separate(&id).is_err() {
                continue;
            }
            began += 1;
            let durability = if durable { Durability::Durable } else { Durability::Atomic };
            for n in 0..400u64 {
                let name = format!("s{}", (n * 37 % (made / 3)) * 3 + 1);
                match with(&mut fs, durability, |fs, t| fs.remove(t, &root, &name)) {
                    Ok(()) => removed += 1,
                    Err(Error::NoSpace) => refused += 1,
                    Err(Error::NotFound) => {}
                    Err(e) => panic!("{spare} to spare, {n}: {e:?}, {:?}", fs.separation()),
                }
                assert!(!fs.info().failed);
                common::adds_up(&mut fs).unwrap();
                match fs.move_some(Slice { blocks: 64, pieces: 64 }) {
                    Ok(Moving::Done) => break,
                    Ok(_) => {}
                    Err(e) => panic!("{spare} to spare, step {n}: {e:?}"),
                }
                common::adds_up(&mut fs).unwrap();
            }
            fs.checkpoint().unwrap();
            sound(&mut fs).unwrap();
            assert!(fs.scrub().unwrap().errors.is_empty());
        }
    }
    println!("{began} moves, {removed} removals done and {refused} refused");
    assert!(began > 4 && removed > 200, "{began} moves, {removed} removals");
}

/// Removals may use what is kept back for the move, where what was there is
/// pinned: then there is nowhere to move to. It says so, loses nothing, and goes
/// on when a partition has joined.
#[test]
fn a_move_without_room_waits_for_it() {
    const FILES: u64 = 700;
    let mut fs = fresh(1400);
    let root = fs.root();
    for some in 0..FILES / 50 {
        with(&mut fs, Durability::Durable, |fs, t| {
            (some * 50..(some + 1) * 50).try_for_each(|n| {
                let file = fs.create_file(t, &root, &format!("i{n}"))?;
                fs.write(t, &file, 0, &pattern(n, 900))
            })
        })
        .unwrap();
    }
    put(&mut fs, "large", &pattern(1, 100_000)).unwrap();
    // Every leaf that a removal changes is then written anew and not freed.
    fs.pin("all", fs.head()).unwrap();
    fs.checkpoint().unwrap();
    let id = fs.parts()[0].id;
    let missing = fs.room_to_separate(&id).unwrap().missing;
    join(&mut fs, MemDevice::new(missing + 180), 2);
    fs.separate(&id).unwrap();
    // The leaves are on the other partition by then, and little is kept back.
    while fs.separation().unwrap().left > 20 {
        assert_eq!(fs.move_some(Slice { blocks: 4, pieces: 4 }).unwrap(), Moving::More);
    }
    let mut waits = 0;
    for n in 0..FILES {
        match fs.pin(&format!("p{n}"), fs.head()) {
            // A pin adds, so it may not use what is kept back.
            Ok(()) | Err(Error::NoSpace) => {}
            Err(e) => panic!("{n}: {e:?}"),
        }
        match with(&mut fs, Durability::Durable, |fs, t| fs.remove(t, &root, &format!("i{}", n * 37 % FILES))) {
            Ok(()) | Err(Error::NoSpace) => {}
            Err(e) => panic!("{n}: {e:?}"),
        }
        common::adds_up(&mut fs).unwrap();
        if n % 8 == 0 && fs.move_some(Slice { blocks: 1, pieces: 1 }).unwrap() == Moving::NoRoom {
            assert!(!fs.unsaved());
            waits += 1;
        }
        if waits == 3 {
            break;
        }
    }
    assert!(waits == 3, "it never ran out: {:?}, {:?}", fs.separation(), fs.info());
    let before = all(&mut fs);
    sound(&mut fs).unwrap();
    join(&mut fs, MemDevice::new(1500), 3);
    assert_eq!(run(&mut fs, Slice::default()).0, Moving::Done);
    assert!(all(&mut fs) == before && fs.scrub().unwrap().errors.is_empty());
}

/// Programs write over single chunks of a large file, each in another leaf of
/// the tree, and take files away, which may use the room that the move of a part
/// waits for. Nobody waits for durability. The volume is full but for a little
/// more each time, and the move is near its end: before that, what is kept back
/// for it is more than these leaves take. No step and no checkpoint runs out.
#[test]
fn chunks_in_many_leaves_and_removals_near_the_end_of_a_move() {
    // More leaves than the reserve has room for.
    const LEAVES: u64 = 60;
    let mut fs = fresh(8192);
    let root = fs.root();
    let file = with(&mut fs, Durability::Durable, |fs, t| fs.create_file_with(t, &root, "long", 12)).unwrap();
    for at in (0..LEAVES * 100).step_by(50) {
        with(&mut fs, Durability::Durable, |fs, t| fs.write(t, &file, at * BLOCK as u64, &pattern(at, 50 * BLOCK))).unwrap();
    }
    for n in 0..30 {
        put(&mut fs, &format!("s{n}"), &pattern(n, BLOCK)).unwrap();
    }
    let id = fs.parts()[0].id;
    join(&mut fs, MemDevice::new(9000), 2);
    fs.separate(&id).unwrap();
    for left in if common::short() { vec![40] } else { vec![300, 120, 40, 10] } {
        while fs.separation().is_some_and(|s| s.state == PartState::Leaving && s.left > left) {
            assert_eq!(fs.move_some(Slice { blocks: 8, pieces: 4 }).unwrap(), Moving::More);
        }
        fs.checkpoint().unwrap();
        // Nothing old is left that could be given up, and the rest is filled.
        let images = |fs: &Fs<MemDevice>| fs.devices().map(|dev| dev.image().to_vec()).collect::<Vec<_>>();
        let open = |images: &[Vec<u8>]| {
            let devices = images.iter().map(|image| MemDevice::from_image(image.clone())).collect();
            Fs::open_parts(devices, OpenOptions::default()).unwrap()
        };
        let mut full = open(&images(&fs));
        for commit in full.commits().unwrap().iter().map(|commit| commit.sequence).collect::<Vec<_>>() {
            if commit != full.head() {
                full.drop_commit(commit).unwrap();
            }
        }
        let (mut fill, mut size) = (0, 64 * BLOCK);
        while size >= BLOCK {
            match put(&mut full, &format!("fill{fill}"), &pattern(fill, size)) {
                Ok(()) => fill += 1,
                Err(Error::NoSpace) => size /= 2,
                Err(error) => panic!("{error:?}"),
            }
        }
        let full = images(&full);
        assert!(fill > 30, "{fill}");
        let (mut let_in, mut refused, mut moved) = (0, 0, 0);
        // The smallest go first: they are single blocks, where no node fits. With
        // all of them gone there is room for every change.
        for gone in (0..30).chain([fill]) {
            let mut fs = open(&full);
            for n in 0..gone {
                with(&mut fs, Durability::Durable, |fs, t| fs.remove(t, &root, &format!("fill{}", fill - 1 - n))).unwrap();
            }
            let context = format!("{left} left, {gone} of {fill} gone, {:?}, {} free", fs.separation(), fs.info().free_blocks);
            // Near the end, and not over it.
            let near = fs.separation().is_some_and(|s| s.state == PartState::Leaving && s.left <= left && s.left > 0);
            assert!(near, "{context}");
            let mut done = 0;
            for leaf in 0..LEAVES {
                match with(&mut fs, Durability::Atomic, |fs, t| fs.write(t, &file, leaf * 100 * BLOCK as u64, &pattern(leaf + 7, BLOCK))) {
                    Ok(()) => done += 1,
                    Err(Error::NoSpace) => break,
                    Err(error) => panic!("{context}: write {done}: {error:?}"),
                }
            }
            for n in 0..gone % 4 {
                match with(&mut fs, Durability::Atomic, |fs, t| fs.remove(t, &root, &format!("s{n}"))) {
                    Ok(()) | Err(Error::NoSpace) => {}
                    Err(error) => panic!("{context}: removal {n} after {done}: {error:?}"),
                }
            }
            for step in 0.. {
                let moving = fs.move_some(Slice::default()).unwrap_or_else(|e| panic!("{context}: step {step} after {done}: {e:?}"));
                assert!(moving != Moving::NoRoom || !fs.unsaved(), "{context}");
                moved += u64::from(moving == Moving::Done);
                if moving != Moving::More {
                    break;
                }
                assert!(step < 10_000, "{context}: it does not end");
            }
            fs.checkpoint().unwrap_or_else(|e| panic!("{context}: the checkpoint after {done}: {e:?}"));
            for leaf in 0..done {
                let found = fs.read(None, &file, leaf * 100 * BLOCK as u64, BLOCK).unwrap();
                assert!(found == pattern(leaf + 7, BLOCK), "{context}: leaf {leaf} of {done}");
            }
            sound(&mut fs).unwrap_or_else(|e| panic!("{context}: {e}"));
            refused += u64::from(done < LEAVES);
            if gone == fill {
                let_in = done;
            }
        }
        println!("{left} left: {fill} files fill it; {refused} of 31 refused a change, {let_in} let in with all of them gone, {moved} moves done");
        // The moves come to their end, and with 40 left, the level every form of
        // this test has, there are cases on both sides of the edge. Further from
        // the end that is not asked: with 300 left none was refused.
        assert!(let_in == LEAVES && moved == 31 && (left != 40 || refused > 0), "{left} left: {let_in} let in, {refused} refused, {moved} done");
    }
}

/// Of one chunk a block has decayed in the original and another in the copy. The
/// good one of each is kept.
#[test]
fn a_chunk_that_lost_a_block_in_each_copy_is_whole_again() {
    let mut fs = two();
    let id = fs.parts()[0].id;
    let before = all(&mut fs);
    let runs = fs.live_runs().unwrap();
    let chosen: Vec<LiveRun> = runs.into_iter().filter(|run| run.what == "chunk" && run.blocks > 3 && run.address < 2 * UNIT).collect();
    let originals: Vec<u64> = chosen.iter().map(|run| fs.places(run.address, run.blocks).unwrap()[0].1).collect();
    assert!(chosen.len() > 3, "{}", chosen.len());
    fs.separate(&id).unwrap();
    while fs.separation().unwrap().left > 0 || fs.unsaved() {
        fs.move_some(Slice::default()).unwrap();
    }
    fs.stop_separating().unwrap();
    let copies: Vec<(usize, u64)> = chosen
        .iter()
        .map(|run| {
            // Of the second block.
            let places = fs.places(run.address + 1, 1).unwrap();
            (places[0].0, places[0].1)
        })
        .collect();
    let mut images: Vec<Vec<u8>> = fs.into_devices().into_iter().map(MemDevice::into_image).collect();
    for (original, (part, copy)) in originals.iter().zip(&copies) {
        assert_eq!(*part, 1);
        images[0][(*original + 2) as usize * BLOCK + 5] ^= 1;
        images[1][*copy as usize * BLOCK + 5] ^= 1;
    }
    let mut fs = Fs::open_parts(images.into_iter().map(MemDevice::from_image).collect(), OpenOptions::default()).unwrap();
    assert_eq!(fs.scrub().unwrap().errors.len(), chosen.len());
    fs.separate(&id).unwrap();
    assert_eq!(run(&mut fs, Slice::default()).0, Moving::Done);
    assert!(fs.scrub().unwrap().errors.is_empty(), "{:?}", fs.scrub().unwrap().errors);
    assert!(all(&mut fs) == before);
}

/// The leaving part stops reading anywhere in a move, and later reads again.
/// Until then no step fails for it, and no block is taken for moved.
#[test]
fn a_part_that_stops_reading_for_a_while() {
    let bad = |inner| Bad { inner, bad: Default::default() };
    let mut fs = two();
    // What the first part then holds was moved there before.
    let id = fs.parts()[0].id;
    fs.separate(&id).unwrap();
    assert_eq!(run(&mut fs, Slice::default()).0, Moving::Done);
    join(&mut fs, MemDevice::new(1500), 7);
    let before = all(&mut fs);
    let (id, blocks) = (fs.parts()[0].id, fs.device().info().blocks);
    let images: Vec<Vec<u8>> = fs.devices().map(|device| device.image().to_vec()).collect();
    let mut stopped = 0;
    for after in 0..60 {
        let devices = images.iter().cloned().map(MemDevice::from_image).map(bad).collect();
        let mut fs = Fs::open_parts(devices, OpenOptions::default()).unwrap();
        fs.separate(&id).unwrap();
        for _ in 0..after {
            fs.move_some(Slice::default()).unwrap();
        }
        if fs.separation().is_none_or(|separation| separation.state != PartState::Leaving) {
            break;
        }
        fs.device_mut().bad.extend(65..blocks - 65);
        let mut last = Moving::More;
        for _ in 0..2000 {
            last = match fs.move_some(Slice::default()) {
                Ok(moving) => moving,
                // Its own records, which the next step asks for again.
                Err(Error::Device(DeviceError::Medium(_))) => Moving::More,
                Err(e) => panic!("after {after}: {e:?}"),
            };
            if last != Moving::More {
                break;
            }
        }
        assert!(!fs.info().failed, "after {after}");
        stopped += u32::from(last == Moving::Unread);
        fs.device_mut().bad.clear();
        let devices = fs.into_devices();
        let mut fs = Fs::open_parts(devices, OpenOptions::default()).unwrap();
        if fs.separation().is_some() {
            assert_eq!(run(&mut fs, Slice::default()).0, Moving::Done, "after {after}");
        }
        assert!(all(&mut fs) == before && fs.scrub().unwrap().errors.is_empty(), "after {after}");
    }
    assert!(stopped > 2, "{stopped}");
}

/// A node of an older version's records that does not read: the version is named
/// as a whole. Dropped, the move ends and all is sound; given up, that version
/// reads as an error and every other one as it was.
#[test]
fn records_that_do_not_read() {
    for give_up in [false, true] {
        let mut fs = two();
        let (root, head, before, id) = (fs.root(), fs.head(), all(&mut fs), fs.parts()[1].id);
        let runs = fs.live_runs().unwrap();
        // Of a version that is not the newest, and of no newer one.
        let node = runs
            .iter()
            .filter(|run| run.what == "volume node" && run.commit != head)
            .find(|run| fs.places(run.address, run.blocks).unwrap()[0].0 == 1 && !runs.iter().any(|other| other.commit == run.commit && other.what == "volume node" && other.address != run.address))
            .unwrap();
        // Its first block: the last ones may be empty, and zeros in their place
        // are then what they held.
        let place = fs.places(node.address, node.blocks).unwrap()[0].1;
        let bad = |inner| Bad { inner, bad: Default::default() };
        let mut devices: Vec<Bad> = fs.into_devices().into_iter().map(bad).collect();
        devices[1].bad.insert(place);
        let mut fs = Fs::open_parts(devices, OpenOptions::default()).unwrap();
        fs.separate(&id).unwrap();
        let end = |fs: &mut Fs<Bad>| loop {
            match fs.move_some(Slice::default()).unwrap() {
                Moving::More => {}
                other => break other,
            }
        };
        assert_eq!(end(&mut fs), Moving::Unread);
        let named = fs.unread_files().unwrap();
        assert!(named.contains(&Unread { commit: node.commit, path: None }) && !named.iter().any(|unread| unread.commit == head), "{named:?}");
        in_pages(&mut fs, &named);
        if give_up {
            fs.give_up_unread().unwrap();
        } else {
            for unread in &named {
                fs.drop_commit(unread.commit).unwrap();
            }
        }
        assert_eq!(end(&mut fs), Moving::Done);
        let mut lost = 0;
        for (commit, files) in &before {
            let named = named.iter().any(|unread| unread.commit == *commit);
            if named && !give_up {
                assert_eq!(fs.open_at(&root, *commit).err(), Some(Error::NotFound));
                continue;
            }
            for (name, data) in files {
                let read = fs.open_at(&root, *commit).and_then(|then| fs.lookup(None, &then, name)).and_then(|file| fs.read(None, &file, 0, 1 << 20));
                match read {
                    Ok(read) => assert!(read == *data, "{name} at {commit}"),
                    Err(Error::Mismatch(_)) if named => lost += 1,
                    Err(e) => panic!("{name} at {commit}: {e:?}"),
                }
            }
        }
        assert_eq!(lost > 0, give_up);
        if !give_up {
            sound(&mut fs).unwrap();
            assert!(fs.scrub().unwrap().errors.is_empty());
        }
    }
}

/// A part taken away at every step of a separation: the one that leaves is needed
/// until it is out and not after that, and any other always. Never is anything
/// opened for writing that lacks something.
#[test]
fn a_part_that_is_missing_while_one_leaves() {
    let mut fs = two();
    let before = all(&mut fs);
    let (leaves, stays) = (fs.parts()[0].id, fs.parts()[1].id);
    fs.separate(&leaves).unwrap();
    let (mut needed, mut free) = (0, 0);
    loop {
        let state = fs.separation().unwrap().state;
        let images: Vec<(Vec<u8>, [u8; 16])> =
            fs.devices().map(|device| (device.image().to_vec(), Label::decode(device.image()).unwrap().part)).collect();
        for (_, here) in images.iter().enumerate() {
            let alone = |read_only| Fs::open(MemDevice::from_image(here.0.clone()), OpenOptions { read_only, ..OpenOptions::default() });
            if here.1 == stays && state == PartState::Out {
                let mut fs = alone(false).unwrap();
                assert!(all(&mut fs) == before);
                sound(&mut fs).unwrap();
                free += 1;
            } else {
                let other = if here.1 == stays { leaves } else { stays };
                for read_only in [false, true] {
                    assert_eq!(alone(read_only).err(), Some(Error::MissingPart(other)), "{state:?}");
                }
                needed += 1;
            }
        }
        if fs.move_some(Slice::default()).unwrap() == Moving::Done {
            break;
        }
    }
    assert!(needed > 20 && free > 2, "{needed} and {free}");
}

/// A copy that the drive did not keep as it was written is found before the
/// original is given up.
#[test]
fn a_copy_that_differs_is_made_again() {
    let mut fs = two();
    let before = all(&mut fs);
    let id = fs.parts()[1].id;
    fs.separate(&id).unwrap();
    // The blocks that the copies go to, from a run of the same.
    let image: Vec<Vec<u8>> = fs.devices().map(|device| device.image().to_vec()).collect();
    let mut spoiled = 0;
    while fs.move_some(Slice::default()).unwrap() == Moving::More {
        let moved = fs.live_runs().map(|runs| runs.into_iter().filter(|run| run.address >= 2 * UNIT).collect::<Vec<_>>());
        if spoiled == 0 && fs.separation().unwrap().left == 0 && !fs.unsaved() {
            for run in moved.unwrap().iter().filter(|run| run.what != "pool node").step_by(3) {
                let at = fs.places(run.address, run.blocks).unwrap();
                if at[0].0 == 0 {
                    let byte = at[0].1 as usize * BLOCK + 77;
                    fs.device_mut().image_mut()[byte] ^= 1;
                    spoiled += 1;
                }
            }
        }
    }
    assert!(spoiled > 3 && image.len() == 2, "{spoiled}");
    assert!(all(&mut fs) == before && fs.scrub().unwrap().errors.is_empty());
    sound(&mut fs).unwrap();
}

/// After every step of a separation the partitions open as they are, and it goes
/// on, or is stopped; and once the part is out they open without it.
#[test]
fn it_goes_on_after_an_opening_at_every_step() {
    let mut fs = two();
    let before = all(&mut fs);
    let id = fs.parts()[0].id;
    fs.separate(&id).unwrap();
    let slice = Slice { blocks: 32, pieces: 8 };
    let (mut steps, mut without) = (0, 0);
    loop {
        let images: Vec<Vec<u8>> = fs.devices().map(|device| device.image().to_vec()).collect();
        let there: Vec<[u8; 16]> = images.iter().map(|image| Label::decode(image).unwrap().part).collect();
        let open = || Fs::open_parts(images.iter().cloned().map(MemDevice::from_image).collect(), OpenOptions::default()).unwrap();
        let mut other = open();
        assert!(all(&mut other) == before);
        sound(&mut other).unwrap();
        if steps % 4 == 0 {
            assert_eq!(run(&mut other, slice).0, Moving::Done, "from step {steps}");
            assert!(all(&mut other) == before && other.parts().len() == 1);
            let mut stopped = open();
            if stopped.separation().is_some_and(|separation| separation.state == PartState::Leaving) {
                stopped.stop_separating().unwrap();
                sound(&mut stopped).unwrap();
                assert!(all(&mut stopped) == before);
            }
        }
        without += u32::from(!there.contains(&id));
        steps += 1;
        if fs.move_some(slice).unwrap() == Moving::Done {
            break;
        }
    }
    assert!(steps > 20 && without > 1, "{steps} steps, {without} without the part");
}
