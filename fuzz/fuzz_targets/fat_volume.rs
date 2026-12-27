//! A FAT volume from anywhere (`fat/`, `docs/fat.md`): patches to a small
//! volume, on the whole disk or in an MBR partition, then reads and writes
//! over the block interface. Nothing may panic, run long or write outside
//! the partition, and what a write said it wrote is there. Every folder's
//! listing ends, and a file read at offsets is the file read whole. A refusal
//! writes nothing; and a change of a sound volume leaves every byte that belongs to
//! something else as it was.
#![no_main]

// The volume builder and the device of the crate's own tests.
#[path = "../../fat/tests/common/mod.rs"]
mod common;

use common::{check, strict, Build, Mem, Shape, SMALL};
use libfuzzer_sys::fuzz_target;
use nacre_fat::{find, Error, Volume, MAX_FILE, MAX_LONG, MAX_TRANSFER};

const PATHS: [&[&str]; 8] = [
    &["A.BIN"],
    &["DIR", "B.BIN"],
    &["DIR", "NEW.BIN"],
    &["DIR", "SUB", "C.BIN"],
    &["NEW.BIN"],
    &["DIR"],
    &["DIR", "SUB", "D.BIN"],
    &["NACRE.RPT"],
];
/// Blocks before the partition, and after it.
const BEFORE: usize = 8;
const AFTER: usize = 8;

fn base(shape: Shape) -> Vec<u8> {
    let mut b = Build::new(shape);
    let dir = b.dir(2, b"DIR        ");
    b.set_fat(40, 0x0FFF_FFF7);
    b.long_name(2);
    b.long_name(dir);
    let sub = b.dir(dir, b"SUB        ");
    b.named(dir, "a long name of three whole entries.bin", b"ALONGN~1BIN");
    b.file(dir, b"ALONGN~1BIN", &[4; 700]);
    b.named(2, "caf\u{e9} \u{1f600}", b"CAF_~1     ");
    b.dir(2, b"CAF_~1     ");
    b.file(2, b"A       BIN", &[1; 1500]);
    b.file(dir, b"B       BIN", &[2; 3000]);
    b.file(sub, b"C       BIN", &[3; 10]);
    // A file whose clusters do not lie in order.
    let split: Vec<u8> = (0..shape.cluster_bytes() * 3 + 5).map(|i| (i / 500) as u8).collect();
    let first = b.file(2, b"G       BIN", &split);
    for (from, to) in [(first, first + 2), (first + 2, first + 1), (first + 1, first + 3)] {
        b.set_fat(from, to);
    }
    b.file(2, b"NACRE   RPT", b"");
    b.fill(sub, shape.cluster_bytes() / 32);
    b.finish()
}

/// As a program that reads a stick does: lists folders a piece at a time, and
/// reads the files listed at offsets.
fn read_all(volume: &mut Volume<&mut Mem>, most: usize, step: u8) {
    let most = most % 7;
    // A folder may hold one above it: the number looked at is what ends this.
    let mut folders: Vec<Vec<String>> = vec![Vec::new()];
    let mut at = 0;
    while at < folders.len().min(8) {
        let folder = folders[at].clone();
        at += 1;
        let path: Vec<&str> = folder.iter().map(String::as_str).collect();
        let (mut from, mut files) = (0, 0);
        // The names met so far: of two equal ones the first is opened.
        let mut met: Vec<Vec<u8>> = Vec::new();
        // Bounded as the folder is: a piece reads at least one entry.
        loop {
            let Ok(piece) = volume.list(&path, from, most) else { break };
            assert!(piece.entries.len() <= most.max(1));
            for entry in &piece.entries {
                if let Some(long) = entry.long_name() {
                    // What reaches another program is a name, whatever the
                    // volume holds.
                    assert!(!long.is_empty() && long.len() <= MAX_LONG && long.encode_utf16().count() <= 255);
                    assert!(!long.chars().any(|c| c.is_control() || c == '/'), "{long:?}");
                    let mut full = path.clone();
                    full.push(long);
                    if let Err(error) = volume.open_file(&full) {
                        // It may be a folder's, or another's short name.
                        assert!(!matches!(error, Error::Name), "a long name: {error:?}");
                    }
                }
                let Ok(name) = core::str::from_utf8(entry.name()) else { continue };
                let mut full = path.clone();
                full.push(name);
                let first = !met.iter().any(|name| name == entry.name());
                if first {
                    met.push(entry.name().to_vec());
                }
                if entry.findable && first && !entry.folder {
                    match volume.open_file(&full) {
                        Ok(file) => assert_eq!(file.size(), entry.size),
                        Err(error) => assert!(!matches!(error, Error::NotFound | Error::Name), "a findable file: {error:?}"),
                    }
                }
                if entry.folder {
                    folders.push(full.iter().map(|&s| s.into()).collect());
                } else if files < 8 {
                    files += 1;
                    read_one(volume, &full, usize::from(step));
                }
            }
            let Some(next) = piece.next else { break };
            assert!(next > from, "a listing that does not go on");
            from = next;
            if from > 2000 {
                break;
            }
        }
    }
}

fn read_one(volume: &mut Volume<&mut Mem>, path: &[&str], step: usize) {
    let whole = volume.read(path, MAX_FILE);
    let file = match volume.open_file(path) {
        Ok(file) => file,
        Err(error) => return assert_eq!(whole, Err(error)),
    };
    let whole = whole.expect("a file that opens and does not read whole");
    assert_eq!(whole.len(), file.size() as usize);
    let mut buffer = vec![0; [1 + step * 3, 512, 4096, MAX_TRANSFER][step % 4]];
    let mut at = (step * 131 % (whole.len() + 2)) as u32;
    // Bounded: a byte at a time through a large file says nothing more.
    for _ in 0..64 {
        let n = volume.read_at(&file, at, &mut buffer).expect("a checked file that does not read");
        assert_eq!(n == 0, at as usize >= whole.len());
        if n == 0 {
            break;
        }
        assert!(buffer[..n] == whole[at as usize..at as usize + n]);
        at += n as u32;
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&mode, mut rest)) = data.split_first() else {
        return;
    };
    let shape = match mode & 3 {
        0 => SMALL,
        1 => Shape { per_cluster: 4, ..SMALL },
        2 => Shape { fats: 1, info: false, ..SMALL },
        _ => Shape { sector: 4096, clusters: 60, ..SMALL },
    };
    let volume = base(shape);
    let volume_boot = volume[..512].to_vec();
    let length = volume.len();
    let block = if mode & 4 != 0 && shape.sector == 4096 { 4096 } else { 512 };
    let (start, mut disk) = if mode & 8 == 0 {
        (0, volume)
    } else {
        let start = BEFORE * block;
        let mut disk = vec![0u8; start + length + AFTER * block];
        disk[510..512].copy_from_slice(&[0x55, 0xAA]);
        disk[446 + 4] = 0x0C;
        disk[446 + 8..446 + 12].copy_from_slice(&(BEFORE as u32).to_le_bytes());
        disk[446 + 12..446 + 16].copy_from_slice(&((length / block) as u32).to_le_bytes());
        disk[start..start + length].copy_from_slice(&volume);
        (start, disk)
    };
    // Patches: a kind of place, an offset there, and up to eight bytes.
    let patches = usize::from(mode >> 4);
    for _ in 0..patches {
        let [place, low, high, count, tail @ ..] = rest else { break };
        let count = usize::from(*count % 8 + 1).min(tail.len());
        let (bytes, tail) = tail.split_at(count);
        rest = tail;
        let offset = usize::from(*low) | usize::from(*high) << 8;
        let (from, span) = match place % 6 {
            // The disk's first sector, the boot sector, FSInfo.
            0 => (0, 512),
            1 => (start, 512),
            2 => (start + shape.sector, 512),
            // The FATs, and the directories.
            3 => (start + shape.entry_at(0, 0), 64),
            4 => (start + shape.cluster_at(2), 8 * shape.cluster_bytes()),
            _ => (0, disk.len()),
        };
        let at = from + offset % span;
        let n = bytes.len().min(disk.len() - at);
        disk[at..at + n].copy_from_slice(&bytes[..n]);
    }
    let mut device = Mem::new(disk, block);
    let Ok(places) = find(&mut device) else {
        assert!(device.log.is_empty());
        return;
    };
    let place = places[0];
    device.window = place.start..place.start + place.blocks;
    let Ok(mut volume) = Volume::open_at(&mut device, place) else {
        return;
    };
    let _ = volume.dirty();
    read_all(&mut volume, usize::from(mode), rest.first().copied().unwrap_or(0));
    let (from, to) = (place.start as usize * block, (place.start + place.blocks) as usize * block);
    for op in rest.chunks_exact(3).take(8) {
        let path = PATHS[usize::from(op[0] % 8)];
        let size = usize::from(op[1]) * if op[0] & 8 == 0 { 37 } else { 1 };
        let content: Vec<u8> = (0..size).map(|i| i as u8 ^ op[2]).collect();
        if op[0] & 16 != 0 {
            let _ = volume.size(path);
            let _ = volume.read(path, 1 << 20);
            continue;
        }
        drop(volume);
        let before = device.bytes.clone();
        device.log.clear();
        let Ok(mut opened) = Volume::open_at(&mut device, place) else {
            return;
        };
        let result = match op[0] >> 5 & 3 {
            0 => opened.create(path, &content),
            1 => opened.install_on_dirty(path, &content),
            _ => opened.install(path, &content),
        };
        if result.is_ok() {
            assert_eq!(opened.read(path, content.len()).as_deref(), Ok(content.as_slice()));
        }
        drop(opened);
        if let Err(error) = result {
            assert!(error == Error::Device || device.log.is_empty(), "{error:?} after writing");
        } else {
            // The checker reads the boot sector as the builder wrote it.
            let was = &before[from..to];
            if was[..512] == volume_boot && check(was).is_ok() {
                strict(was, &device.bytes[from..to], path, "fuzz");
            }
        }
        let Ok(again) = Volume::open_at(&mut device, place) else {
            return;
        };
        volume = again;
    }
});
