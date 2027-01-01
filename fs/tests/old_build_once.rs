//! Run once by hand on a throwaway branch (PR #263): the tool of 359bf643, which the owner's laptop runs, on a pool this build wrote,
//! and this build on what that tool then added. Not for master.

use std::path::Path;
use std::process::Command;

use nacre_fs::device::FileDevice;
use nacre_fs::format::TimeKind;
use nacre_fs::{Durability, FormatOptions, Fs, OpenOptions, Retention, Stamp};

const OLD: &str = "359bf6433c093e4d45550924662b79af2449a747";

fn run(at: &Path, program: &str, arguments: &[&str]) -> Vec<u8> {
    let out = Command::new(program).args(arguments).current_dir(at).env_remove("CARGO_TARGET_DIR").output().unwrap();
    println!("$ {program} {}\n{}{}", arguments.join(" "), String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{program} {arguments:?}: {}", out.status);
    out.stdout
}

fn stamp(n: i64) -> Stamp {
    Stamp { boot: [n as u8; 16], monotonic: n as u64, wall: Some(1_800_000_000 + n * 60) }
}

#[test]
fn the_old_build_and_this_one_share_a_pool() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let work = std::env::temp_dir().join("old-build-once");
    std::fs::create_dir_all(&work).unwrap();
    let old = work.join("old");
    run(root, "git", &["fetch", "--depth", "1", "origin", OLD]);
    run(root, "git", &["worktree", "add", "--detach", old.to_str().unwrap(), OLD]);
    run(&old, "cargo", &["build", "--release", "-p", "nacre-fs", "--bin", "nacre-fs"]);
    let tool = old.join("target/release/nacre-fs");
    let tool = tool.to_str().unwrap();
    assert_eq!(String::from_utf8(run(&old, "git", &["rev-parse", "HEAD"])).unwrap().trim(), OLD);

    let image = work.join("pool.img");
    let path = image.to_str().unwrap();
    let options = FormatOptions { pool: *b"old build, once!", name: "once".into(), retention: Retention::DEFAULT, stamp: stamp(0), version: 1 };
    let mut fs = Fs::format(FileDevice::create(&image, 4096).unwrap(), options).unwrap();
    let top = fs.root();
    let mut txn = fs.begin();
    let file = fs.create_file(&mut txn, &top, "hello.txt").unwrap();
    fs.commit(txn, Durability::Durable).unwrap();
    let kinds = [TimeKind::Hardware, TimeKind::HardwareZone, TimeKind::Hand, TimeKind::Unproven, TimeKind::Network, TimeKind::Unknown];
    let mut versions = Vec::new();
    for (n, kind) in kinds.into_iter().enumerate() {
        fs.set_time(stamp(n as i64 + 1));
        fs.set_time_kind(kind);
        if kind == TimeKind::Unknown {
            fs.set_note("a person's own note").unwrap();
        }
        let text = format!("version {n}\n");
        let mut txn = fs.begin();
        fs.write(&mut txn, &file, 0, text.as_bytes()).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        versions.push((fs.head(), text));
    }
    let written = fs.commits().unwrap();
    drop(fs);

    // The old code: every invariant, the listing, the file now and at every kept commit, then a commit of its own.
    run(&work, tool, &["check", path]);
    run(&work, tool, &["info", path]);
    run(&work, tool, &["ls", path]);
    for (commit, text) in &versions {
        run(&work, tool, &["ls", path, "/", &format!("@{commit}")]);
        assert_eq!(run(&work, tool, &["cat", path, "hello.txt", &format!("@{commit}")]), text.as_bytes());
    }
    std::fs::write(work.join("from-old"), b"put by the old build\n").unwrap();
    run(&work, tool, &["put", path, "from-old.txt", work.join("from-old").to_str().unwrap()]);
    run(&work, tool, &["check", path]);
    run(&work, tool, &["info", path]);

    // This build again.
    let mut fs = Fs::open(FileDevice::open(&image, false).unwrap(), OpenOptions::default()).unwrap();
    let report = fs.check().unwrap();
    assert!(report.ok(), "{:#?}", report.errors);
    let now = fs.commits().unwrap();
    assert!(now.len() > written.len());
    assert_eq!(&now[..written.len()], &written[..], "a commit written before the old build came is not as it was");
    for (n, commit) in now.iter().enumerate() {
        println!("commit {} wall {:?} note {:?} kind {:?} new to us: {}", commit.sequence, commit.stamp.wall, commit.note, TimeKind::of_note(&commit.note), n >= written.len());
    }
    assert!(now[written.len()..].iter().all(|c| TimeKind::of_note(&c.note) == TimeKind::Unknown));
    let top = fs.root();
    let added = fs.lookup(None, &top, "from-old.txt").unwrap();
    let mut got = [0; 64];
    let read = fs.read(None, &added, 0, &mut got).unwrap();
    assert_eq!(&got[..read], b"put by the old build\n");
    // And goes on writing.
    fs.set_time(stamp(99));
    fs.set_time_kind(TimeKind::Hand);
    let mut txn = fs.begin();
    fs.write(&mut txn, &added, 0, b"changed").unwrap();
    fs.commit(txn, Durability::Durable).unwrap();
    assert_eq!(fs.commit_info(fs.head()).unwrap().note, "time=hand");
    let report = fs.check().unwrap();
    assert!(report.ok(), "{:#?}", report.errors);
    println!("OLD BUILD AND THIS ONE: done");
}
