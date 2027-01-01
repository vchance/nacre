//! What a commit's note says of the clock its time was read from (format note, 5.3).

mod common;

use common::{fresh, sound, stamp};
use nacre_fs::format::TimeKind;
use nacre_fs::{Durability, Fs, MemDevice, Stamp};

fn save(fs: &mut Fs<MemDevice>, name: &str) {
    let root = fs.root();
    common::with(fs, Durability::Durable, |fs, txn| fs.create(txn, &root, name, nacre_fs::Kind::File)).unwrap();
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
