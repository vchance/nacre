//! The host tool, run as a program on a pool in a file.

mod common;

use std::path::Path;
use std::process::Command;

use common::{pattern, with};
use nacre_fs::device::FileDevice;
use nacre_fs::*;

fn tool(arguments: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_nacre-fs")).args(arguments).output().unwrap();
    (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
}

#[test]
fn make_fill_check_and_export() {
    let dir = std::env::temp_dir().join(format!("nacre-fs-tool-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let image = dir.join("pool.img");
    let image = image.to_str().unwrap();

    let (ok, out) = tool(&["mkfs", image, "8", "tool"]);
    assert!(ok && out.contains("EXPERIMENTAL"), "{out}");
    assert!(!tool(&["mkfs", image, "8"]).0, "mkfs wrote over a file");

    let long = format!("{}/{}", "d".repeat(90), "n".repeat(95));
    {
        let mut fs = Fs::open(FileDevice::open(Path::new(image), false).unwrap(), OpenOptions::default()).unwrap();
        let root = fs.root();
        with(&mut fs, Durability::Durable, |fs, t| {
            let d = fs.create_dir(t, &root, "docs")?;
            let a = fs.create_file(t, &d, "a.txt")?;
            fs.write(t, &a, 0, b"first version\n")?;
            let deep = fs.create_dir(t, &root, &"d".repeat(90))?;
            let far = fs.create_file(t, &deep, &"n".repeat(95))?;
            fs.write(t, &far, 0, b"far")?;
            let big = fs.create_file(t, &root, "big.bin")?;
            fs.write(t, &big, 0, &pattern(5, 700_001))?;
            fs.create_file(t, &root, "empty").map(|_| ())
        })
        .unwrap();
        with(&mut fs, Durability::Durable, |fs, t| {
            let a = fs.lookup(Some(t), &root, "docs/a.txt")?;
            fs.write(t, &a, 0, b"other")
        })
        .unwrap();
    }

    let (ok, out) = tool(&["info", image]);
    assert!(ok && out.contains("commit      3"), "{out}");
    let (ok, out) = tool(&["check", image]);
    assert!(ok && out.contains("sound"), "{out}");
    let (ok, out) = tool(&["scrub", image]);
    assert!(ok && out.contains(": 0 errors"), "{out}");
    let (ok, out) = tool(&["ls", image]);
    assert!(ok && out.contains("big.bin") && out.contains("700001") && out.contains("d ") && out.contains("docs"), "{out}");
    assert_eq!(tool(&["cat", image, "docs/a.txt"]), (true, "other version\n".into()));
    assert_eq!(tool(&["cat", image, "docs/a.txt", "@2"]), (true, "first version\n".into()));
    assert!(!tool(&["cat", image, "docs/missing"]).0);
    assert!(!tool(&["ls", image, "@77"]).0);

    let out_dir = dir.join("out");
    let (ok, out) = tool(&["export", image, out_dir.to_str().unwrap()]);
    assert!(ok, "{out}");
    assert_eq!(std::fs::read(out_dir.join("big.bin")).unwrap(), pattern(5, 700_001));
    assert_eq!(std::fs::read(out_dir.join("docs/a.txt")).unwrap(), b"other version\n");
    assert_eq!(std::fs::read(out_dir.join(&long)).unwrap(), b"far");
    assert_eq!(std::fs::read(out_dir.join("empty")).unwrap(), b"");

    // The archive, read back by the system's tar where there is one.
    let archive = dir.join("out.tar");
    let (ok, out) = tool(&["tar", image, archive.to_str().unwrap(), "@2"]);
    assert!(ok, "{out}");
    let bytes = std::fs::read(&archive).unwrap();
    assert_eq!(bytes.len() % 512, 0);
    assert_eq!(&bytes[257..262], b"ustar");
    let untarred = dir.join("untarred");
    std::fs::create_dir_all(&untarred).unwrap();
    if let Ok(status) = Command::new("tar").arg("-xf").arg(&archive).arg("-C").arg(&untarred).status() {
        assert!(status.success());
        assert_eq!(std::fs::read(untarred.join("big.bin")).unwrap(), pattern(5, 700_001));
        assert_eq!(std::fs::read(untarred.join("docs/a.txt")).unwrap(), b"first version\n");
        assert_eq!(std::fs::read(untarred.join(&long)).unwrap(), b"far");
    }

    // Damage: the tools say so and say where, and the export goes on.
    {
        let mut fs = Fs::open(FileDevice::open(Path::new(image), true).unwrap(), OpenOptions { read_only: true, ..OpenOptions::default() }).unwrap();
        let run = fs.live_runs().unwrap().into_iter().rfind(|r| r.what == "chunk" && r.commit == 2 && r.blocks > 1).unwrap();
        drop(fs);
        let mut bytes = std::fs::read(image).unwrap();
        bytes[(nacre_fs::format::DATA_FIRST + run.address - nacre_fs::format::UNIT) as usize * 4096 + 9] ^= 1;
        std::fs::write(image, bytes).unwrap();
    }
    let (ok, out) = tool(&["scrub", image]);
    assert!(!ok && out.contains("ERROR: chunk") && out.contains(": 1 errors"), "{out}");
    let again = dir.join("again");
    let (ok, out) = tool(&["export", image, again.to_str().unwrap()]);
    assert!(!ok && out.contains("ERROR: big.bin"), "{out}");
    assert_eq!(std::fs::read(again.join("docs/a.txt")).unwrap(), b"other version\n");

    // The newest root's pool tree damaged: the tools read the root before
    // it and say so, an open for writing refuses, and `rollback` goes on
    // only when told to.
    let (root, tree) = {
        let fs = Fs::open(FileDevice::open(Path::new(image), true).unwrap(), OpenOptions { read_only: true, ..OpenOptions::default() }).unwrap();
        let info = fs.info();
        let bytes = std::fs::read(image).unwrap();
        let at = (1 + info.sequence % nacre_fs::format::SLOTS) as usize * 4096;
        let record = nacre_fs::format::RootRecord::decode(&bytes[at..at + 4096], true).unwrap().unwrap();
        assert_eq!(record.sequence, info.sequence);
        (info.sequence, record.tree.address)
    };
    let (ok, out) = tool(&["rollback", image]);
    assert!(ok && out.contains("nothing to do"), "{out}");
    let mut bytes = std::fs::read(image).unwrap();
    bytes[(nacre_fs::format::DATA_FIRST + tree - nacre_fs::format::UNIT) as usize * 4096 + 50] ^= 1;
    std::fs::write(image, &bytes).unwrap();
    let writable = || Fs::open(FileDevice::open(Path::new(image), false).unwrap(), OpenOptions::default()).map(|fs| fs.info().sequence);
    assert_eq!(writable(), Err(Error::OlderRoot { newest: root, readable: root - 1 }));
    let (ok, out) = tool(&["info", image]);
    assert!(ok && out.contains("WARNING") && out.contains(&format!("root {} of", root - 1)), "{out}");
    let (ok, out) = tool(&["check", image]);
    assert!(!ok && out.contains("WARNING") && out.contains("is newer than the root in use"), "{out}");
    assert_eq!(tool(&["cat", image, "docs/a.txt"]), (true, "first version\n".into()));
    let (ok, out) = tool(&["rollback", image]);
    assert!(!ok && out.contains("Nothing was changed"), "{out}");
    assert!(std::fs::read(image).unwrap() == bytes, "a rollback that was not allowed wrote");
    assert!(!tool(&["info", image, "--allow-rollback"]).0);
    let (ok, out) = tool(&["rollback", image, "--allow-rollback"]);
    assert!(ok && out.contains("given up"), "{out}");
    assert_eq!(writable(), Ok(root - 1));
    let (ok, out) = tool(&["check", image]);
    assert!(ok && !out.contains("WARNING"), "{out}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A pool over two files, by the tool alone.
#[test]
fn a_file_joins_a_pool() {
    let dir = std::env::temp_dir().join(format!("nacre-fs-join-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = |name: &str| dir.join(name).to_str().unwrap().to_string();
    let (one, two, small, source) = (path("one.img"), path("two.img"), path("small.img"), path("source"));
    std::fs::write(&source, pattern(7, 9 << 20)).unwrap();
    let image = |name: &str, mib: u64| std::fs::File::create(name).unwrap().set_len(mib << 20).unwrap();
    image(&two, 64);
    image(&small, 63);

    assert!(tool(&["mkfs", &one, "8", "strand"]).0);
    assert!(!tool(&["put", &one, "large", &source]).0, "9 MiB in 8");
    let before = std::fs::read(&one).unwrap();
    // Nothing without the word for it, and nothing that is refused.
    for wrong in [&["join", &one, &two][..], &["join", &one, &small, "--erase"], &["join", &one, &one, "--erase"], &["join", &one, "--erase"]] {
        assert!(!tool(wrong).0, "{wrong:?}");
    }
    assert!(std::fs::read(&one).unwrap() == before);
    let (ok, out) = tool(&["join", &one, &two, "--erase"]);
    assert!(ok && out.matches("InUse").count() == 2, "{out}");
    assert!(!tool(&["join", &one, &two, "--with", &two, "--erase"]).0);

    // Right after it the first part shows what was there before.
    let (ok, out) = tool(&["check", &one]);
    assert!(!ok && out.contains("WARNING") && out.contains("before that part joined"), "{out}");
    let (ok, out) = tool(&["put", &two, "large", &source, "--with", &one]);
    assert!(ok, "{out}");
    let (ok, out) = tool(&["info", &one]);
    assert!(!ok && out.contains("has a part that is not here"), "{out}");
    for order in [[&one, &two], [&two, &one]] {
        let (ok, out) = tool(&["check", order[0], "--with", order[1]]);
        assert!(ok && out.contains("sound"), "{out}");
        let (ok, out) = tool(&["info", "--with", order[1], order[0]]);
        assert!(!ok, "an option before the image: {out}");
        let (ok, out) = tool(&["parts", order[0], "--with", order[1]]);
        assert!(ok && out.matches("InUse").count() == 2, "{out}");
        let to = path("out");
        assert!(tool(&["export", order[0], &to, "--with", order[1]]).0);
        assert!(std::fs::read(Path::new(&to).join("large")).unwrap() == pattern(7, 9 << 20));
        std::fs::remove_dir_all(&to).unwrap();
    }
    // The first leaves again; the second would not fit into it.
    let (ok, out) = tool(&["separate", &one, &two, "--with", &two]);
    assert!(!ok && out.contains("too few"), "{out}");
    assert!(!tool(&["stay", &one, "--with", &two]).0 && !tool(&["separate", &one, &small, "--with", &two]).0);
    let (ok, out) = tool(&["separate", &two, &one, "--with", &one]);
    assert!(ok && out.matches("InUse").count() == 1, "{out}");
    assert!(!tool(&["info", &one]).0);
    let (ok, out) = tool(&["check", &two]);
    assert!(ok && out.contains("sound"), "{out}");
    let to = path("out");
    assert!(tool(&["export", &two, &to]).0);
    assert!(std::fs::read(Path::new(&to).join("large")).unwrap() == pattern(7, 9 << 20));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn put_makes_a_file_and_its_folders() {
    let dir = std::env::temp_dir().join(format!("nacre-fs-put-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let image = dir.join("pool.img");
    let image = image.to_str().unwrap();
    let source = dir.join("source");
    std::fs::write(&source, pattern(7, 300_001)).unwrap();
    let source = source.to_str().unwrap();

    assert!(tool(&["mkfs", image, "8"]).0);
    let (ok, out) = tool(&["put", image, "bin/deep/x", source]);
    assert!(ok, "{out}");
    assert!(tool(&["put", image, "/bin/y", source]).0);
    // Nothing is written over, and a file is not a folder.
    assert!(!tool(&["put", image, "bin/deep/x", source]).0);
    assert!(!tool(&["put", image, "bin/y/z", source]).0);
    let (ok, out) = tool(&["check", image]);
    assert!(ok && out.contains("sound"), "{out}");

    let mut fs = Fs::open(FileDevice::open(Path::new(image), true).unwrap(), OpenOptions { read_only: true, ..OpenOptions::default() }).unwrap();
    let root = fs.root();
    let file = fs.lookup(None, &root, "bin/deep/x").unwrap();
    assert_eq!(fs.read(None, &file, 0, 400_000).unwrap(), pattern(7, 300_001));
    let _ = std::fs::remove_dir_all(&dir);
}
