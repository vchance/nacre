//! What `eject` does when the disk is not what was confirmed, and when the program that ejects fails or is not there. The real eject
//! is tried on macOS by the daily job (`stick_device.rs`); here the look at the disk and the program are put in.
#![cfg(all(feature = "stick", unix))]

use std::path::Path;

use nacre_fs::stick::{eject_by, Probe};

fn confirmed() -> Probe {
    Probe { removable: Some(true), usb: Some(true), mounted: Some(false), block: Some(512), bytes: Some(32 << 30) }
}

fn as_confirmed(_: &Path) -> Probe {
    confirmed()
}

/// The disk is looked at again, and what it holds and whether it is mounted may have changed by then.
fn mounted_now(_: &Path) -> Probe {
    Probe { mounted: Some(true), ..confirmed() }
}

fn smaller(_: &Path) -> Probe {
    Probe { bytes: Some(16 << 30), ..confirmed() }
}

fn another_block(_: &Path) -> Probe {
    Probe { block: Some(4096), ..confirmed() }
}

fn not_removable(_: &Path) -> Probe {
    Probe { removable: Some(false), ..confirmed() }
}

fn not_usb(_: &Path) -> Probe {
    Probe { usb: Some(false), ..confirmed() }
}

fn not_there(_: &Path) -> Probe {
    Probe::default()
}

#[test]
fn the_disk_that_was_confirmed_is_ejected() {
    assert_eq!(eject_by(Path::new("/dev/disk9"), confirmed(), as_confirmed, "true"), Ok(()));
    // Mounted since: what it holds has changed, not what it is. The eject is what empties the cache.
    assert_eq!(eject_by(Path::new("/dev/disk9"), confirmed(), mounted_now, "true"), Ok(()));
}

#[test]
fn a_disk_that_is_not_what_was_shown_is_not_ejected() {
    // The program would succeed: that nothing is ejected is the look at the disk, not the program's.
    for look in [smaller, another_block, not_removable, not_usb, not_there] {
        let said = eject_by(Path::new("/dev/disk9"), confirmed(), look, "true");
        assert_eq!(said, Err("the disk is not what was confirmed any more, so nothing is ejected".to_string()));
    }
    // A disk whose size was never known is never ejected, even if it is the same.
    let unknown = Probe { bytes: None, ..confirmed() };
    assert!(eject_by(Path::new("/dev/disk9"), unknown, |_| Probe { bytes: None, ..confirmed() }, "true").is_err());
}

#[test]
fn an_eject_that_fails_says_so_and_one_that_cannot_run_says_that() {
    let failed = eject_by(Path::new("/dev/disk9"), confirmed(), as_confirmed, "false").unwrap_err();
    assert!(failed.contains("`false` failed"), "{failed}");
    let missing = eject_by(Path::new("/dev/disk9"), confirmed(), as_confirmed, "no-such-program-for-eject").unwrap_err();
    assert!(missing.contains("`no-such-program-for-eject` did not run"), "{missing}");
}
