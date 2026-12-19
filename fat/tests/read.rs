//! A small FAT32 volume in the boot stick's shape.

use nacre_fat::{install, read, Error};

#[test]
fn a_boot_file_is_read_and_the_other_copy_does_not_change_it() {
    let mut volume = image(b"one");
    assert_eq!(read(&volume, &["EFI", "BOOT", "BOOTX64.EFI"]).unwrap(), b"one");
    let before = volume.clone();
    install(&mut volume, &["EFI", "BOOT", "BOOTB.EFI"], b"two").unwrap();
    assert_eq!(read(&volume, &["EFI", "BOOT", "BOOTX64.EFI"]).unwrap(), b"one");
    assert_eq!(read(&volume, &["EFI", "BOOT", "BOOTB.EFI"]).unwrap(), b"two");
    assert_eq!(&volume[cluster(5)], &before[cluster(5)]);
    install(&mut volume, &["EFI", "BOOT", "BOOTB.EFI"], b"three").unwrap();
    assert_eq!(read(&volume, &["EFI", "BOOT", "BOOTX64.EFI"]).unwrap(), b"one");
    assert_eq!(read(&volume, &["EFI", "BOOT", "BOOTB.EFI"]).unwrap(), b"three");
    assert_eq!(&volume[cluster(5)], &before[cluster(5)]);
}

#[test]
fn a_missing_file_and_a_bad_signature_are_refused() {
    let volume = image(b"one");
    assert_eq!(read(&volume, &["EFI", "BOOT", "NOPE.EFI"]), Err(Error::NotFound));
    let mut bad = volume.clone();
    bad[82] = b'X';
    assert_eq!(read(&bad, &["EFI"]), Err(Error::Volume));
}

fn cluster(id: usize) -> core::ops::Range<usize> {
    let data = (32 + 2) * 512;
    let at = data + (id - 2) * 512;
    at..at + 512
}

fn image(kernel: &[u8]) -> Vec<u8> {
    let sectors = 128usize;
    let bps = 512usize;
    let mut volume = vec![0u8; sectors * bps];
    volume[0..3].copy_from_slice(&[0xeb, 0x58, 0x90]);
    volume[3..11].copy_from_slice(b"NACRE   ");
    volume[11..13].copy_from_slice(&512u16.to_le_bytes());
    volume[13] = 1;
    volume[14..16].copy_from_slice(&32u16.to_le_bytes());
    volume[16] = 2;
    volume[21] = 0xF8;
    volume[32..36].copy_from_slice(&(sectors as u32).to_le_bytes());
    volume[36..40].copy_from_slice(&1u32.to_le_bytes());
    volume[44..48].copy_from_slice(&2u32.to_le_bytes());
    volume[82..90].copy_from_slice(b"FAT32   ");
    volume[510] = 0x55;
    volume[511] = 0xaa;
    let mut fat = vec![0u32; bps / 4];
    fat[0] = 0x0FFF_FFF8;
    fat[1] = 0x0FFF_FFFF;
    fat[2] = 0x0FFF_FFFF;
    fat[3] = 0x0FFF_FFFF;
    fat[4] = 0x0FFF_FFFF;
    fat[5] = 0x0FFF_FFFF;
    for copy in 0..2 {
        let at = (32 + copy) * bps;
        for (i, value) in fat.iter().enumerate() {
            volume[at + i * 4..at + i * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
    }
    let data = (32 + 2) * bps;
    let put = |volume: &mut [u8], cluster: usize, bytes: &[u8]| {
        let at = data + (cluster - 2) * bps;
        volume[at..at + bytes.len()].copy_from_slice(bytes);
    };
    put(&mut volume, 2, &dir(&[(b"EFI        ", 0x10, 3, 0)]));
    put(
        &mut volume,
        3,
        &dir(&[
            (b".          ", 0x10, 3, 0),
            (b"..         ", 0x10, 0, 0),
            (b"BOOT       ", 0x10, 4, 0),
        ]),
    );
    put(
        &mut volume,
        4,
        &dir(&[
            (b".          ", 0x10, 4, 0),
            (b"..         ", 0x10, 3, 0),
            (b"BOOTX64 EFI", 0x20, 5, kernel.len() as u32),
        ]),
    );
    put(&mut volume, 5, kernel);
    volume
}

fn dir(entries: &[(&[u8; 11], u8, u32, u32)]) -> Vec<u8> {
    let mut out = vec![0u8; 512];
    for (i, (name, attr, cluster, size)) in entries.iter().enumerate() {
        let at = i * 32;
        out[at..at + 11].copy_from_slice(*name);
        out[at + 11] = *attr;
        out[at + 20..at + 22].copy_from_slice(&((*cluster >> 16) as u16).to_le_bytes());
        out[at + 26..at + 28].copy_from_slice(&((*cluster & 0xFFFF) as u16).to_le_bytes());
        out[at + 28..at + 32].copy_from_slice(&size.to_le_bytes());
    }
    out
}
