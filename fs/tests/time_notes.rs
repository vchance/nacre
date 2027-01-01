//! What a commit's note says of the clock its time was read from (format note, 5.3).

mod common;

use common::{fresh, sound, stamp};
use nacre_fs::format::TimeKind;
use nacre_fs::{Durability, Fs, MemDevice, Stamp};

fn save(fs: &mut Fs<MemDevice>, name: &str) {
    let root = fs.root();
    common::with(fs, Durability::Durable, |fs, txn| fs.create_file(txn, &root, name)).unwrap();
}

/// (note, kind) of the head commit.
fn head(fs: &mut Fs<MemDevice>) -> (String, TimeKind) {
    let note = fs.commit_info(fs.head()).unwrap().note;
    let kind = fs.commits_before(0, 1).unwrap()[0].2;
    (note, kind)
}

#[test]
fn a_commit_says_what_its_clock_was() {
    let mut fs = fresh(512);
    let kinds = [TimeKind::Hardware, TimeKind::HardwareZone, TimeKind::Hand, TimeKind::Unproven, TimeKind::Network];
    for (n, kind) in kinds.into_iter().enumerate() {
        fs.set_time(stamp(10 + n as u64));
        fs.set_time_kind(kind);
        save(&mut fs, &format!("f{n}"));
        assert_eq!(head(&mut fs), (kind.note().into(), kind));
        assert_eq!(TimeKind::of_number(kind as u8), kind);
    }
    // With no time nothing is said of it.
    fs.set_time(Stamp { wall: None, ..stamp(20) });
    save(&mut fs, "no-clock");
    assert_eq!(head(&mut fs), (String::new(), TimeKind::Unknown));
    // A note that somebody set is not written over, and says nothing of the time.
    fs.set_time(stamp(21));
    fs.set_note("before the move").unwrap();
    save(&mut fs, "noted");
    assert_eq!(head(&mut fs), ("before the move".into(), TimeKind::Unknown));
    sound(&mut fs).unwrap();
}

#[test]
fn a_note_of_another_form_says_nothing() {
    for (note, kind) in [("time=net,±1s", TimeKind::Network), ("time=hw,±3600s", TimeKind::Hardware)] {
        assert_eq!(TimeKind::of_note(note), kind);
    }
    let long = format!("time=net,±{}s", "9".repeat(11));
    for note in [
        "", "time", "time=", "time=NET", " time=net", "time=net ", "time=network", "time=net,", "time=net,±", "time=net,±s", "time=net,+1s",
        "time=net,±1", "time=net,±-1s", "time=net,±1s,±1s", "time=net,±1ss", "time=net\0", ",±1s", "time=,±1s", long.as_str(),
    ] {
        assert_eq!(TimeKind::of_note(note), TimeKind::Unknown, "{note:?}");
    }
    assert_eq!(TimeKind::of_number(200), TimeKind::Unknown);
    assert!(TimeKind::Unknown.doubtful() && TimeKind::Hand.doubtful() && !TimeKind::Network.doubtful());
}

/// A pool as the builds before this one left it: no time at all (the disk's service), times with no note (the service of a pool in
/// memory), and a note somebody set. All are read, none changes, and the commits made now carry their note beside them.
#[test]
fn a_pool_of_an_older_build_keeps_what_it_has() {
    let mut fs = fresh(512);
    fs.set_time(Stamp { wall: None, ..stamp(2) });
    save(&mut fs, "no-time");
    fs.set_time(stamp(3));
    save(&mut fs, "bare-time");
    fs.set_note("kept").unwrap();
    save(&mut fs, "own-note");
    let old = fs.commits().unwrap();
    let mut fs = Fs::open(fs.into_device(), Default::default()).unwrap();
    fs.set_time(stamp(4));
    fs.set_time_kind(TimeKind::Hardware);
    save(&mut fs, "new");
    let now = fs.commits().unwrap();
    assert_eq!(&now[..old.len()], &old[..]);
    assert_eq!(now.last().unwrap().note, "time=hw");
    let kinds: Vec<TimeKind> = fs.commits_before(0, 8).unwrap().iter().map(|one| one.2).collect();
    assert_eq!(kinds[0], TimeKind::Hardware);
    assert!(kinds[1..].iter().all(|&kind| kind == TimeKind::Unknown));
    sound(&mut fs).unwrap();
}

/// The other way round: what an older build reads of a pool made now. The note is the only difference in the record, whose layout such a
/// build knows, and no feature flag of the label asks anything of it.
#[test]
fn a_note_changes_nothing_but_the_note_of_a_record() {
    let made = |kind: TimeKind| {
        let mut fs = fresh(512);
        fs.set_time(stamp(5));
        fs.set_time_kind(kind);
        save(&mut fs, "f");
        let head = fs.commit_info(fs.head()).unwrap();
        let label = fs.into_device().image()[..4096].to_vec();
        (head, label)
    };
    let (noted, noted_label) = made(TimeKind::Hardware);
    let (bare, bare_label) = made(TimeKind::Unknown);
    assert_eq!(noted_label, bare_label);
    assert_eq!((noted.sequence, noted.stamp, noted.note.as_str(), bare.note.as_str()), (bare.sequence, bare.stamp, "time=hw", ""));
    // The decoder of a record as every build has had it: the note's length at 240 and its bytes after.
    let record = nacre_fs::format::CommitRecord {
        tree: nacre_fs::format::Pointer { address: 7, length: 4096, hash: [2; 32], birth: 1, kind: 1, level: 0 },
        sequence: 2,
        parent: 1,
        parent_id: [1; 32],
        stamp: stamp(5),
        next_object: 3,
        note: "time=hw".into(),
    };
    let with = record.encode();
    let without = nacre_fs::format::CommitRecord { note: String::new(), ..record }.encode();
    assert_eq!((with.len(), without.len()), (249, 242));
    assert_eq!(with[..240], without[..240]);
    assert_eq!(&with[240..], b"\x07\0time=hw");
}
