//! The program on a virtual disk of the host, which is what a hosted runner has
//! of a device: a loop device on Linux, an attached disk image on macOS. The
//! daily job names it in `NACRE_TEST_DEVICE` and runs this as root.
//!
//! A virtual disk is not attached by USB, so the released program refuses it,
//! and that is the first thing checked. The rest is the same program with the
//! system's answer about USB and removability put in by the test (`Options::probe`),
//! which is the decision the program takes separately (`refuse`): there is no option
//! of the program that does it.
#![cfg(feature = "stick")]

use std::fs::File;

use nacre_fs::device::{BLOCK, FileDevice};
use nacre_fs::stick::*;
use nacre_fs::{Fs, OpenOptions};

#[test]
#[ignore = "needs a virtual disk: NACRE_TEST_DEVICE, as root"]
fn a_virtual_disk_is_refused_as_it_is_and_made_when_the_system_is_told_it_is_a_stick() {
    let named = std::env::var("NACRE_TEST_DEVICE").expect("NACRE_TEST_DEVICE names the virtual disk");
    let canonical = std::fs::canonicalize(named).unwrap();
    let target = raw_path(canonical.clone());
    let real = probe_device(&canonical);
    assert!(real.block.is_some(), "the system says its block size: {real:?}");
    assert_eq!(real.mounted, Some(false), "nothing of it is mounted: {real:?}");
    let boot: Vec<u8> = (0..5000u32).map(|i| (i * 13 + 5) as u8).collect();
    let mut o = Options::new(target.clone(), boot.clone());
    o.device = true;
    o.esp_mib = Some(36);
    o.probe = real;
    o.terminal = true;
    if cfg!(target_os = "macos") {
        // Which error a flush of the raw disk gives, said once in the log.
        let raw = std::fs::OpenOptions::new().read(true).write(true).open(&target).unwrap();
        eprintln!("flush of the raw disk: {:?}", raw.sync_all().map_err(|e| e.raw_os_error()));
    }
    // As the system reports it, this is no USB stick.
    let refused = make(&o, &mut |_| panic!("no question is asked of a disk that is refused"));
    assert_eq!(refused, Err(MakeError::Refused(Refusal::NotRemovable)), "{real:?}");
    // Told that it is one, the same call makes it, on a line typed as the program asks.
    o.probe = Probe { removable: Some(true), usb: Some(true), ..real };
    let mut shown = String::new();
    let done = make(&o, &mut |question| {
        shown = question.to_string();
        let line = question.split("type exactly:  ").nth(1).unwrap().lines().next().unwrap().to_string();
        format!("{line}\n")
    })
    .unwrap();
    assert!(shown.contains("It holds:") && shown.contains("erased"), "{shown}");
    // Read as any other program reads it.
    let block = real.block.unwrap();
    let mut disk = Disk::new(File::open(&target).unwrap(), block, real.bytes).unwrap();
    let seen = inspect(&mut disk);
    assert!(seen.efi && seen.unreadable.is_none(), "{seen:?}");
    let device = FileDevice::window(File::open(&target).unwrap(), done.plan.pearl.0 * block as u64, done.plan.pearl.1 * block as u64 / BLOCK as u64, true);
    let mut fs = Fs::open(device, OpenOptions { read_only: true, ..OpenOptions::default() }).unwrap();
    assert!(fs.check().unwrap().errors.is_empty());
    assert_eq!(fs.info().pool, done.pool);
    // Open handles of this test would make the exclusive open of the next call busy (macOS).
    drop(fs);
    drop(disk);
    // And it is not made again.
    let again = make(&o, &mut |_| panic!("no question: there is something it boots from"));
    // On macOS the system may have mounted the new boot volume by now: the disk is then busy, which is a
    // refusal of its own. On Linux nothing mounts the disk, so only the refusal for what it holds can come.
    let busy = cfg!(target_os = "macos") && matches!(&again, Err(MakeError::Refused(Refusal::Busy)));
    assert!(busy || matches!(again, Err(MakeError::Refused(Refusal::HasEfi(_)))), "{again:?}");
    if cfg!(target_os = "macos") {
        // What the program does by itself at the end of a made stick: the system ejects exactly this disk, which the second look at it
        // agrees is what was confirmed (`real` is what the system said of it when the test began).
        eject(&canonical, real).unwrap_or_else(|why| panic!("the disk was not ejected: {why}"));
        // It is gone: nothing answers for it, and a second eject finds nothing of what was confirmed.
        assert_eq!(probe_device(&canonical).bytes, None, "the disk is still there");
        let again = eject(&canonical, real);
        assert!(again.is_err(), "a disk that is gone was ejected: {again:?}");
    }
    if cfg!(target_os = "linux") {
        mounted_partition_is_refused(&canonical, &mut o);
    }
}

/// A partition of the disk that is mounted makes the whole disk refused, as the system says it (the loop device was made with
/// `--partscan`, so it has its partitions).
fn mounted_partition_is_refused(disk: &std::path::Path, o: &mut Options) {
    use std::process::Command;
    let run = |program: &str, args: &[&str]| {
        let done = Command::new(program).args(args).output().unwrap_or_else(|e| panic!("{program}: {e}"));
        assert!(done.status.success(), "{program} {args:?}: {}", String::from_utf8_lossy(&done.stderr));
    };
    let name = disk.file_name().unwrap().to_string_lossy().to_string();
    // The kernel may have read the table on its own already (then this is busy): the partition is waited for either way.
    let _ = Command::new("blockdev").args(["--rereadpt", disk.to_str().unwrap()]).output();
    let partition = format!("/dev/{name}p1");
    for _ in 0..100 {
        if std::path::Path::new(&partition).exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    run("udevadm", &["settle"]);
    assert!(std::path::Path::new(&partition).exists(), "the loop device has no partition {partition}: was it made with --partscan?");
    let at = std::env::temp_dir().join("nacre-stick-device-mounted");
    std::fs::create_dir_all(&at).unwrap();
    // Read only, and the disk is hashed before and after: the refused make, and the mount, write nothing.
    let hash = |disk: &std::path::Path| {
        use std::io::Read;
        let mut bytes = Vec::new();
        File::open(disk).unwrap().read_to_end(&mut bytes).unwrap();
        bytes.iter().fold(0xcbf29ce484222325u64, |h, b| (h ^ *b as u64).wrapping_mul(0x100000001b3))
    };
    let before = hash(disk);
    run("mount", &["-t", "vfat", "-o", "ro", &partition, at.to_str().unwrap()]);
    let mounted = probe_device(disk);
    let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        assert_eq!(mounted.mounted, Some(true), "the system does not say that a partition is mounted: {mounted:?}");
        o.probe = Probe { removable: Some(true), usb: Some(true), ..mounted };
        make(o, &mut |_| panic!("no question is asked of a disk with a mounted partition"))
    }));
    // Unmounted whatever happened, so that the disk can be detached.
    run("umount", &[at.to_str().unwrap()]);
    let _ = std::fs::remove_dir(&at);
    assert_eq!(hash(disk), before, "the disk was written");
    // The kernel refuses the exclusive open of a disk with a mounted partition (Busy) before the program's own rule (Mounted) is asked:
    // either is a refusal (the program's own rule is tried by the host test of `refuse`, with a probe that says it is mounted).
    let refused = refused.unwrap();
    assert!(matches!(refused, Err(MakeError::Refused(Refusal::Mounted | Refusal::Busy))), "{refused:?}");
}

