//! A power cut at every write of a change, with any of the writes not yet
//! flushed lost or out of order (`docs/fat.md`). Whatever is left must show
//! the old file or the new one and every other file as it was; the only
//! damage allowed is clusters that nothing holds, on a volume marked dirty.

mod common;

use common::*;
use nacre_fat::{Error, Volume};

/// Up to this many writes between two flushes, every subset is tried.
const EVERY: usize = 14;
/// Above it, this many random ones, besides each prefix, each write alone
/// lost, and each write alone kept.
const SAMPLES: usize = 1500;

fn subsets(n: usize, random: &mut Random) -> Vec<Vec<bool>> {
    if n <= EVERY {
        return (0..1u64 << n).map(|bits| (0..n).map(|i| bits >> i & 1 == 1).collect()).collect();
    }
    let mut out = Vec::new();
    for k in 0..=n {
        out.push((0..n).map(|i| i < k).collect());
        out.push((0..n).map(|i| i != k).collect());
        out.push((0..n).map(|i| i == k).collect());
    }
    for _ in 0..SAMPLES {
        let density = 1 + random.below(7) as u64;
        out.push((0..n).map(|_| random.next() % 8 < density).collect());
    }
    out
}

/// What may be on the medium after the change in `log`, given to `look` with
/// whether every write up to the last flush, the whole change, is there.
fn cuts(base: &[u8], block: usize, log: &[Op], mut look: impl FnMut(&[u8])) {
    let mut durable = base.to_vec();
    let mut random = Random(0x9E37_79B9);
    let apply = |image: &mut [u8], (at, bytes): &(u64, &Vec<u8>)| {
        let at = *at as usize * block;
        image[at..at + bytes.len()].copy_from_slice(bytes);
    };
    let mut window: Vec<(u64, &Vec<u8>)> = Vec::new();
    for op in log.iter().map(Some).chain([None]) {
        match op {
            Some(Op::Write(at, bytes)) => {
                // Else subsets would not stand for every order.
                assert!(window.iter().all(|w| w.0 != *at), "block {at} written twice between flushes");
                window.push((*at, bytes));
            }
            _ => {
                for keep in subsets(window.len(), &mut random) {
                    let mut image = durable.clone();
                    for (write, keep) in window.iter().zip(&keep) {
                        if *keep {
                            apply(&mut image, write);
                        }
                    }
                    look(&image);
                }
                for write in window.drain(..) {
                    apply(&mut durable, &write);
                }
            }
        }
    }
}

/// Installs `data` at `path` of `base`, and cuts the power everywhere.
fn survives(name: &str, base: Vec<u8>, path: &[&str], data: &[u8]) {
    survives_on(name, base, 512, path, data)
}

fn survives_on(name: &str, base: Vec<u8>, block: usize, path: &[&str], data: &[u8]) {
    let before = check(&base).unwrap();
    let mut device = Mem::new(base.clone(), block);
    let mut volume = Volume::open(&mut device).unwrap();
    let dirty = !before.clean;
    let result = if dirty { volume.install_on_dirty(path, data) } else { volume.install(path, data) };
    result.unwrap_or_else(|e| panic!("{name}: {e}"));
    let after = check(&device.bytes).unwrap();
    assert!(after.files != before.files || path.is_empty(), "{name}: nothing changed");
    assert_eq!(after.clean, before.clean, "{name}: the dirty mark");
    if before.clean {
        sound(&device.bytes);
    }
    // Once the call has returned, the change is on the medium whatever else is.
    let flushed = device.log.iter().rposition(|op| matches!(op, Op::Flush)).unwrap();
    assert_eq!(flushed, device.log.len() - 1, "{name}: writes after the last flush");

    // Where the FAT copies are, to see that none runs ahead of the one before.
    let word = |v: &[u8], at: usize| u32::from_le_bytes(v[at..at + 4].try_into().unwrap());
    let bytes = usize::from(u16::from_le_bytes([base[11], base[12]]));
    let length = word(&base, 36) as usize * bytes;
    let start = usize::from(u16::from_le_bytes([base[14], base[15]])) * bytes;
    let fats = if base[40] & 0x80 != 0 { 1 } else { usize::from(base[16]) };

    let mut states = 0;
    cuts(&base, block, &device.log, |image| {
        states += 1;
        strict(&base, image, path, name);
        for copy in 1..fats {
            for c in 2..length / 4 {
                let at = start + copy * length + c * 4;
                if word(image, at) != word(&base, at) {
                    assert_eq!(word(image, at - length), word(image, at), "{name}: copy {copy} is ahead at entry {c}");
                }
            }
        }
        let report = check(image).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(
            report.files == before.files || report.files == after.files,
            "{name}: neither the old files nor the new: {:?}",
            report.files.keys().collect::<Vec<_>>()
        );
        if let Some(free) = report.info_free {
            assert!(free == u32::MAX || free == report.free, "{name}: FSInfo says {free}, {} are free", report.free);
        }
        if report.clean && before.clean {
            if let Some(free) = report.info_free {
                assert_eq!(free, report.free, "{name}: no free count on a volume that says it is clean");
            }
            assert_eq!(report.lost, 0, "{name}: lost clusters on a volume that says it is clean");
            assert!(!report.copies_differ, "{name}: the copies differ on a volume that says it is clean");
        }
    });
    assert!(states > 8, "{name}: {states} states");
}

/// `EFI/BOOT` with a boot file and a `BOOTB` of `old` bytes, and a bystander.
fn tree(shape: Shape, old: usize) -> (Build, u32) {
    let mut b = Build::new(shape);
    let efi = b.dir(2, b"EFI        ");
    let boot = b.dir(efi, b"BOOT       ");
    b.set_fat(120, 0x0FFF_FFF7);
    b.long_name(boot);
    b.file(boot, b"BOOTX64 EFI", &pattern(1, 700));
    b.long_name(boot);
    b.file(boot, b"BOOTB   EFI", &pattern(2, old));
    b.file(2, b"OTHER   TXT", &pattern(3, 1300));
    (b, boot)
}

const OTHER: &[&str] = &["EFI", "BOOT", "BOOTB.EFI"];
const NEW: &[&str] = &["EFI", "BOOT", "NEW.TXT"];

#[test]
fn replacing_a_file() {
    for (old, new) in [(100, 100), (100, 2000), (2000, 100), (0, 900), (900, 0), (1536, 1536)] {
        let (b, _) = tree(SMALL, old);
        survives(&format!("{old} by {new}"), b.finish(), OTHER, &pattern(9, new));
    }
}

#[test]
fn a_new_file() {
    let (b, _) = tree(SMALL, 10);
    survives("at the end", b.finish(), NEW, &pattern(9, 1200));
    let (mut b, boot) = tree(SMALL, 10);
    b.delete(boot, 3);
    let v = b.finish();
    sound(&v);
    survives("in a deleted entry's place", v, NEW, &pattern(9, 1200));
}

#[test]
fn create() {
    let (b, _) = tree(SMALL, 10);
    let base = b.finish();
    let mut device = Mem::new(base.clone(), 512);
    Volume::open(&mut device).unwrap().create(NEW, &pattern(9, 1200)).unwrap();
    sound(&device.bytes);
    let before = check(&base).unwrap().files;
    let after = check(&device.bytes).unwrap().files;
    cuts(&base, 512, &device.log, |image| {
        strict(&base, image, NEW, "create");
        let files = check(image).unwrap().files;
        assert!(files == before || files == after);
    });
}

/// The end mark is the last entry of a sector: what follows it in the next
/// one, or the next cluster, is stale and must never show.
#[test]
fn a_new_file_where_stale_entries_follow() {
    for (shape, end) in [
        (SMALL, 15),
        (SMALL, 7),
        (Shape { per_cluster: 2, ..SMALL }, 15),
        (Shape { per_cluster: 2, ..SMALL }, 31),
        (Shape { sector: 4096, clusters: 100, ..SMALL }, 15),
    ] {
        let (mut b, boot) = tree(shape, 10);
        b.fill(boot, end);
        // Stale entries naming clusters that are free, after the end.
        let slot = b.slot(boot, end + 1);
        b.slot(boot, end);
        b.v[slot..slot + 11].copy_from_slice(b"STALE   BIN");
        b.v[slot + 11] = 0x20;
        b.v[slot + 26] = 90;
        b.v[slot + 29] = 1;
        let v = b.finish();
        sound(&v);
        survives(&format!("end at {end}"), v.clone(), NEW, &pattern(9, 900));
        survives(&format!("empty, end at {end}"), v.clone(), NEW, b"");
        if shape.sector == 4096 {
            // One sector is eight blocks of the device.
            survives_on(&format!("small blocks, end at {end}"), v, 512, NEW, &pattern(9, 900));
        }
    }
}

#[test]
fn a_full_directory_grows() {
    for shape in [SMALL, Shape { per_cluster: 4, ..SMALL }, Shape { fats: 1, ..SMALL }] {
        // A subdirectory, then the root.
        let (mut b, boot) = tree(shape, 10);
        let full = shape.cluster_bytes() / 32;
        b.fill(boot, full);
        let v = b.finish();
        survives("a subdirectory grows", v.clone(), NEW, &pattern(9, 700));
        survives("it grows for an empty file", v, NEW, b"");
        let (mut b, _) = tree(shape, 10);
        b.fill(2, full);
        survives("the root grows", b.finish(), &["NEW.TXT"], &pattern(9, 700));
    }
}

/// A file long enough that its chain is in several FAT sectors, and in pieces.
#[test]
fn a_long_and_scattered_chain() {
    let shape = Shape { clusters: 400, ..SMALL };
    let mut b = Build::new(shape);
    for c in (3..300).step_by(7) {
        b.set_fat(c, 0x0FFF_FFF7);
    }
    b.file(2, b"BIG     BIN", &pattern(4, 150 * 512));
    let v = b.finish();
    sound(&v);
    survives("scattered", v, &["BIG.BIN"], &pattern(5, 140 * 512));
}

#[test]
fn other_shapes() {
    for (name, shape) in [
        ("no FSInfo", Shape { info: false, ..SMALL }),
        ("one FAT", Shape { fats: 1, ..SMALL }),
        ("eight sectors a cluster", Shape { per_cluster: 8, ..SMALL }),
        ("only the second copy", Shape { only: Some(1), ..SMALL }),
    ] {
        let (b, _) = tree(shape, 1000);
        survives(name, b.finish(), OTHER, &pattern(9, 1500));
    }
    let big = Shape { sector: 4096, clusters: 100, ..SMALL };
    let (b, _) = tree(big, 5000);
    survives_on("4096-byte blocks", b.finish(), 4096, OTHER, &pattern(9, 9000));
}

/// A volume that was dirty before keeps its mark.
#[test]
fn a_dirty_volume_stays_dirty() {
    let (mut b, _) = tree(SMALL, 1000);
    b.set_fat(1, 0x07FF_FFFF);
    survives("dirty", b.finish(), OTHER, &pattern(9, 1500));
}

/// A second change on a volume a cut left behind, at each of its states. A
/// dirty one is refused; the system's own partition is still written unless
/// the FAT copies differ there.
#[test]
fn a_cut_volume_can_be_changed_again_or_is_refused() {
    let (b, _) = tree(SMALL, 1000);
    let base = b.finish();
    let mut device = Mem::new(base.clone(), 512);
    Volume::open(&mut device).unwrap().install(OTHER, &pattern(9, 1500)).unwrap();
    let (mut clean, mut dirty, mut differ) = (0, 0, 0);
    cuts(&base, 512, &device.log, |image| {
        let mut device = Mem::new(image.to_vec(), 512);
        let mut volume = Volume::open(&mut device).unwrap();
        if volume.dirty().unwrap() {
            dirty += 1;
            assert_eq!(volume.install(OTHER, b"again"), Err(Error::Dirty));
            assert_eq!(volume.create(NEW, b"again"), Err(Error::Dirty));
            match volume.install_on_dirty(OTHER, b"again") {
                Ok(()) => {}
                Err(Error::FatsDiffer) => {
                    differ += 1;
                    assert!(device.log.is_empty());
                    return;
                }
                other => panic!("{other:?}"),
            }
        } else {
            clean += 1;
            volume.install(OTHER, b"again").unwrap();
        }
        let report = check(&device.bytes).unwrap();
        assert_eq!(report.files["/EFI        /BOOT       /BOOTB   EFI"], b"again");
    });
    assert!(clean > 0 && dirty > 0 && differ > 0, "{clean} {dirty} {differ}");
}

/// The device fails part way: the error is reported and nothing more is
/// written.
#[test]
fn a_device_that_fails_ends_the_change() {
    let (b, _) = tree(SMALL, 1000);
    let base = b.finish();
    for after in 0.. {
        let mut device = Mem::new(base.clone(), 512);
        device.fail_after = Some(after);
        let mut volume = Volume::open(&mut device).unwrap();
        match volume.install(OTHER, &pattern(9, 1500)) {
            Ok(()) => break,
            Err(error) => {
                assert_eq!(error, nacre_fat::Error::Device);
                assert_eq!(volume.install(OTHER, b"no"), Err(Error::ReadOnly));
                check(&device.bytes).unwrap();
            }
        }
        assert!(after < 100);
    }
}
