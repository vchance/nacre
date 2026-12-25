//! A second opinion: macOS's `fsck_msdos -n` on image files, both of volumes
//! `newfs_msdos` made and changed here, and of what a power cut leaves.
//! Nothing is attached or mounted. Run by hand:
//! `cargo test -p nacre-fat --test fsck -- --ignored --nocapture`.

mod common;

use std::path::Path;
use std::process::Command;

use common::*;
use nacre_fat::{Volume, MAX_FILE};

/// Runs the checker and gives its status and what it said.
fn fsck(path: &Path, image: &[u8]) -> (i32, String) {
    std::fs::write(path, image).unwrap();
    let out = Command::new("/sbin/fsck_msdos").arg("-n").arg(path).output().unwrap();
    let said = [out.stdout, out.stderr].concat();
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&said).into_owned())
}

fn clean(path: &Path, image: &[u8], what: &str) {
    let (status, said) = fsck(path, image);
    let extra: Vec<&str> =
        said.lines().filter(|l| !l.starts_with("** ") && !(l.starts_with("Warning: ") && l.contains(" files, "))).collect();
    let extra: Vec<&&str> = extra.iter().filter(|l| !l.contains(" files, ")).collect();
    assert!(status == 0 && extra.is_empty(), "{what}: status {status}\n{said}");
}

#[test]
#[ignore = "needs macOS's newfs_msdos and fsck_msdos"]
fn images_pass_fsck() {
    let dir = std::env::temp_dir().join(format!("nacre-fat-fsck-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("volume.img");
    let mut random = Random(0x1234_5678_9ABC);
    let mut changes = 0;
    let mut cut_states = 0;
    let mut complaints = std::collections::BTreeSet::new();
    for (bytes, per_cluster, sector, megabytes) in
        [(512, 1, 512, 40), (512, 2, 512, 80), (512, 8, 512, 270), (4096, 1, 4096, 270)]
    {
        std::fs::File::create(&path).unwrap().set_len(megabytes << 20).unwrap();
        let sectors = (megabytes << 20) / sector;
        let made = Command::new("/sbin/newfs_msdos")
            .args(["-F", "32", "-S", &sector.to_string(), "-c", &per_cluster.to_string(), "-s", &sectors.to_string()])
            .args(["-h", "64", "-u", "32", "-m", "0xf8", "-o", "0"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
        let mut image = std::fs::read(&path).unwrap();
        clean(&path, &image, "as made");
        let mut files = std::collections::BTreeMap::new();
        let rounds = if megabytes < 100 { 48 } else { 8 };
        for round in 0..rounds {
            // Enough names that the root grows past a cluster.
            let name = format!("F{}.BIN", random.below(40));
            let length = match random.below(4) {
                0 => 0,
                1 => random.below(600),
                2 => random.below(20_000),
                _ => random.below(200_000),
            };
            let data = pattern(round as u8, length);
            let mut device = Mem::new(image.clone(), bytes);
            let mut volume = Volume::open(&mut device).unwrap();
            volume.install(&[&name], &data).unwrap();
            files.insert(name.clone(), data);
            for (name, data) in &files {
                assert_eq!(&volume.read(&[name], MAX_FILE).unwrap(), data);
            }
            clean(&path, &device.bytes, &format!("round {round} of {bytes}/{per_cluster}"));
            changes += 1;
            // Some states a cut in this change could leave: at each flush and
            // part way to the next, with every other write lost.
            if round % 8 == 3 {
                let mut durable = image.clone();
                for window in device.log.split(|op| matches!(op, Op::Flush)) {
                    for keep in 0..3 {
                        let mut state = durable.clone();
                        for (n, op) in window.iter().enumerate() {
                            let Op::Write(at, part) = op else { unreachable!() };
                            if keep != 0 && n % 2 == keep - 1 {
                                state[*at as usize * bytes..][..bytes].copy_from_slice(part);
                            }
                        }
                        let (_, said) = fsck(&path, &state);
                        cut_states += 1;
                        for line in said.lines().filter(|l| !l.starts_with("** ") && !l.contains(" files, ")) {
                            complaints.insert(line.chars().filter(|c| !c.is_ascii_digit()).collect::<String>());
                        }
                    }
                    for op in window {
                        let Op::Write(at, part) = op else { unreachable!() };
                        durable[*at as usize * bytes..][..bytes].copy_from_slice(part);
                    }
                }
            }
            image = device.bytes;
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
    // What a cut may leave: the dirty mark, clusters nothing holds, and no free
    // count. Anything else it says is a fault.
    let allowed = [
        "***** FILE SYSTEM IS LEFT MARKED AS DIRTY *****",
        ": no",
        "Fix?",
        "MARK FILE SYSTEM CLEAN?",
        "Warning: ",
        "Warning: Found  orphaned clusters",
        "Warning: Found orphan cluster(s)",
        "Warning: Free space in FSInfo block is unset (should be )",
    ];
    for line in &complaints {
        assert!(allowed.contains(&line.as_str()), "{line}");
    }
    println!("{changes} changes checked clean; {cut_states} cut states, in which it said:");
    for line in &complaints {
        println!("  {line}");
    }
}
