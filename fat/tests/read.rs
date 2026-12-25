//! A small FAT32 volume in the boot stick's shape.

mod common;

use common::Mem;
use nacre_fat::{Error, Volume, MAX_FILE};

fn read(volume: &[u8], path: &[&str]) -> Result<Vec<u8>, Error> {
    Volume::open(Mem::new(volume.to_vec(), 512))?.read(path, MAX_FILE)
}

fn install(volume: &mut Vec<u8>, path: &[&str], data: &[u8]) -> Result<(), Error> {
    let mut device = Mem::new(core::mem::take(volume), 512);
    let result = Volume::open(&mut device).and_then(|mut open| open.install(path, data));
    *volume = device.bytes;
    result
}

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

const BOOT: &[&str] = &["EFI", "BOOT", "BOOTX64.EFI"];
const OTHER: &[&str] = &["EFI", "BOOT", "BOOTB.EFI"];
const DELETED: &[u8; 11] = b"\xE5LD     BIN";

/// Puts an entry in slot `index` of the directory cluster `id`.
fn set(volume: &mut [u8], id: usize, index: usize, name: &[u8; 11], attr: u8, start: u32, size: u32) {
    let at = cluster(id).start + index * 32;
    volume[at..at + 32].copy_from_slice(&dir(&[(name, attr, start, size)])[..32]);
}

fn set_fat(volume: &mut [u8], id: usize, value: u32) {
    for copy in 0..2 {
        let at = (32 + copy) * 512 + id * 4;
        volume[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
}

fn free_clusters(volume: &[u8]) -> usize {
    (2..96).filter(|id| volume[32 * 512 + id * 4..][..4] == [0; 4]).count()
}

/// How many live entries of `name` the directory clusters hold before the end.
fn entries(volume: &[u8], directory: &[usize], name: &[u8; 11]) -> usize {
    directory
        .iter()
        .flat_map(|&id| volume[cluster(id)].chunks_exact(32))
        .take_while(|entry| entry[0] != 0)
        .filter(|entry| &entry[..11] == name)
        .count()
}

/// Gives the file at slot `index` of cluster `id` two clusters, 7 and 8.
fn put_other(volume: &mut [u8], id: usize, index: usize) {
    set_fat(volume, 7, 8);
    set_fat(volume, 8, 0x0FFF_FFFF);
    volume[cluster(7)].fill(b'x');
    set(volume, id, index, b"BOOTB   EFI", 0x20, 7, 600);
}

/// Replaces BOOTB.EFI, which `directory` holds once, with one cluster, twice.
fn replaces(volume: &mut Vec<u8>, directory: &[usize]) {
    let free = free_clusters(volume);
    let kept = volume[cluster(5)].to_vec();
    for data in [b"new".as_slice(), b"newer"] {
        install(volume, OTHER, data).unwrap();
        assert_eq!(entries(volume, directory, b"BOOTB   EFI"), 1);
        assert_eq!(read(volume, OTHER).unwrap(), data);
        // Two clusters were freed and one taken.
        assert_eq!(free_clusters(volume), free + 1);
        assert_eq!(read(volume, BOOT).unwrap(), b"one");
        assert_eq!(&volume[cluster(5)], &kept[..]);
    }
}

#[test]
fn a_deleted_entry_before_the_file_does_not_take_its_place() {
    let mut volume = image(b"one");
    set(&mut volume, 4, 3, DELETED, 0x20, 0, 0);
    put_other(&mut volume, 4, 4);
    replaces(&mut volume, &[4]);
}

#[test]
fn several_deleted_entries_do_not_take_the_files_place() {
    let mut volume = image(b"one");
    for index in 3..7 {
        set(&mut volume, 4, index, DELETED, 0x20, 0, 0);
    }
    put_other(&mut volume, 4, 7);
    replaces(&mut volume, &[4]);
}

/// BOOT in clusters 4 and 6, with no end marker in 4.
fn long_directory() -> Vec<u8> {
    let mut volume = image(b"one");
    set_fat(&mut volume, 4, 6);
    set_fat(&mut volume, 6, 0x0FFF_FFFF);
    for index in 3..16 {
        set(&mut volume, 4, index, b"FILL    BIN", 0x20, 0, 0);
    }
    volume
}

#[test]
fn a_deleted_entry_in_an_earlier_cluster_does_not_take_the_files_place() {
    let mut volume = long_directory();
    set(&mut volume, 4, 3, DELETED, 0x20, 0, 0);
    put_other(&mut volume, 6, 1);
    set(&mut volume, 6, 0, b"FILL    BIN", 0x20, 0, 0);
    replaces(&mut volume, &[4, 6]);
}

#[test]
fn a_full_directory_replaces_its_file_and_grows_for_another() {
    let mut volume = long_directory();
    for index in 0..16 {
        set(&mut volume, 6, index, b"FILL    BIN", 0x20, 0, 0);
    }
    put_other(&mut volume, 6, 15);
    replaces(&mut volume, &[4, 6]);
    install(&mut volume, &["EFI", "BOOT", "NEW.EFI"], b"new").unwrap();
    assert_eq!(read(&volume, &["EFI", "BOOT", "NEW.EFI"]).unwrap(), b"new");
    assert_eq!(read(&volume, OTHER).unwrap(), b"newer");
}

#[test]
fn a_new_file_in_the_end_slot_leaves_an_end_after_it() {
    // The end marker is inside a cluster, then in the last slot of one.
    for (end_cluster, end, next_cluster, next) in [(4, 3, 4, 4), (4, 15, 6, 0)] {
        let mut volume = long_directory();
        volume[cluster(end_cluster)][end * 32..].fill(0);
        set(&mut volume, next_cluster, next, b"STALE   BIN", 0x20, 9, 1);
        install(&mut volume, OTHER, b"two").unwrap();
        assert_eq!(&volume[cluster(end_cluster)][end * 32..][..11], b"BOOTB   EFI");
        assert_eq!(read(&volume, OTHER).unwrap(), b"two");
        assert_eq!(read(&volume, &["EFI", "BOOT", "STALE.BIN"]), Err(Error::NotFound));
    }
}

#[test]
fn an_entry_after_the_end_is_not_the_file() {
    let mut volume = image(b"one");
    set(&mut volume, 4, 5, b"BOOTB   EFI", 0x20, 5, 3);
    install(&mut volume, OTHER, b"two").unwrap();
    assert_eq!(read(&volume, OTHER).unwrap(), b"two");
    assert_eq!(read(&volume, BOOT).unwrap(), b"one");
}

#[test]
fn a_directory_of_the_same_name_is_not_replaced() {
    let mut volume = image(b"one");
    set(&mut volume, 3, 3, DELETED, 0x20, 0, 0);
    let before = volume.clone();
    assert_eq!(install(&mut volume, &["EFI", "BOOT"], b"two"), Err(Error::NotFound));
    assert!(volume == before);
}

#[test]
fn a_volume_label_of_the_same_name_is_not_a_file() {
    let mut volume = image(b"one");
    set(&mut volume, 2, 1, b"NACRE      ", 0x08, 0, 0);
    let label = volume[cluster(2)][32..64].to_vec();
    assert_eq!(read(&volume, &["NACRE"]), Err(Error::NotFound));
    install(&mut volume, &["NACRE"], b"two").unwrap();
    assert_eq!(read(&volume, &["NACRE"]).unwrap(), b"two");
    assert_eq!(&volume[cluster(2)][32..64], &label[..]);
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
