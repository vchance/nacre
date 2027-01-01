//! A volume the builder makes is read by the crate and by the checker that
//! shares no code with it.

mod common;

use common::{check, pattern, sound, Mem};
use nacre_fat::{format32, least_sectors, Error, Fault, Params, Volume, MAX_FILE};

fn params(sector: usize, sectors: u64) -> Params {
    Params { sector, sectors, hidden: 2048, serial: 0x1234_5678, label: *b"NACRE      " }
}

/// Formats into a zeroed image, or into one full of `fill`, and gives it back.
fn make(sector: usize, sectors: u64, fill: u8, files: &[(&str, &[u8])]) -> Result<Vec<u8>, Error> {
    let mut image = vec![fill; sectors as usize * sector];
    format32(&params(sector, sectors), files, &mut |at, bytes| {
        let at = at as usize * sector;
        image.get_mut(at..at + bytes.len()).ok_or(Fault)?.copy_from_slice(bytes);
        Ok(())
    })?;
    Ok(image)
}

#[test]
fn the_boot_file_is_read_back_by_the_crate_and_by_the_checker() {
    let boot = pattern(3, 5 * 512 + 77);
    let config = pattern(9, 40);
    let files: [(&str, &[u8]); 2] = [("EFI/BOOT/BOOTX64.EFI", &boot[..]), ("NACRE.CFG", &config[..])];
    let sectors = least_sectors(512) + 2_000;
    let image = make(512, sectors, 0, &files).unwrap();
    let mut volume = Volume::open(Mem::new(image.clone(), 512)).unwrap();
    assert_eq!(volume.read(&["EFI", "BOOT", "BOOTX64.EFI"], MAX_FILE).unwrap(), boot);
    assert_eq!(volume.read(&["NACRE.CFG"], MAX_FILE).unwrap(), config);
    assert_eq!(volume.serial(), 0x1234_5678);
    assert!(!volume.dirty().unwrap());
    let report = sound(&image);
    let mut seen: Vec<&Vec<u8>> = report.files.iter().filter(|(name, _)| !name.ends_with('/')).map(|(_, v)| v).collect();
    seen.sort();
    let mut wanted = vec![&boot, &config];
    wanted.sort();
    assert_eq!(seen, wanted);
}

#[test]
fn what_the_device_held_before_does_not_matter() {
    let boot = pattern(5, 1_000);
    let files: [(&str, &[u8]); 1] = [("EFI/BOOT/BOOTX64.EFI", &boot[..])];
    let sectors = least_sectors(512) + 100;
    let clean = make(512, sectors, 0, &files).unwrap();
    let dirty = make(512, sectors, 0xa5, &files).unwrap();
    // Everything the volume says is the same; only data sectors past the end of a file may differ.
    assert_eq!(check(&clean).unwrap(), check(&dirty).unwrap());
    let fat = u32::from_le_bytes(clean[36..40].try_into().unwrap()) as usize;
    assert_eq!(&clean[..(32 + 2 * fat) * 512], &dirty[..(32 + 2 * fat) * 512]);
    sound(&dirty);
}

#[test]
fn a_4096_byte_volume_is_made_and_read() {
    let boot = pattern(1, 10_000);
    let files: [(&str, &[u8]); 1] = [("EFI/BOOT/BOOTX64.EFI", &boot[..])];
    let sectors = least_sectors(4096) + 10;
    let image = make(4096, sectors, 0, &files).unwrap();
    sound(&image);
    let mut volume = Volume::open(Mem::new(image, 4096)).unwrap();
    assert_eq!(volume.read(&["EFI", "BOOT", "BOOTX64.EFI"], MAX_FILE).unwrap(), boot);
}

#[test]
fn an_empty_file_has_no_cluster() {
    let files: [(&str, &[u8]); 1] = [("NACRE.RPT", &b""[..])];
    let image = make(512, least_sectors(512), 0, &files).unwrap();
    let report = sound(&image);
    assert_eq!(report.files.values().filter(|v| v.is_empty()).count(), 1);
}

#[test]
fn what_is_wrong_is_refused() {
    let one: [(&str, &[u8]); 1] = [("A.TXT", &b"x"[..])];
    let big = least_sectors(512);
    assert_eq!(make(1024, big, 0, &one).err(), Some(Error::Sector));
    assert_eq!(make(512, big - 1_000, 0, &one).err(), Some(Error::Volume));
    let huge_volume = format32(&params(512, 1 << 22), &one, &mut |_, _| Ok(()));
    assert_eq!(huge_volume.err(), Some(Error::Volume));
    for bad in ["a.txt", "TOOLONGNAME.TXT", "A.TEXT", "A B.TXT", "", "EFI//A.TXT", "EFI.D/A.TXT", "CON"] {
        let files: [(&str, &[u8]); 1] = [(bad, &b"x"[..])];
        assert_eq!(make(512, big, 0, &files).err(), Some(Error::Name), "{bad}");
    }
    let twice: [(&str, &[u8]); 2] = [("A.TXT", &b"x"[..]), ("A.TXT", &b"y"[..])];
    assert_eq!(make(512, big, 0, &twice).err(), Some(Error::Exists));
}

#[test]
fn a_volume_that_cannot_hold_the_files_or_the_folder_is_refused() {
    let big = least_sectors(512);
    // More file than clusters.
    let huge = vec![0u8; (big as usize + 10) * 512];
    let files: [(&str, &[u8]); 1] = [("BIG.BIN", &huge[..])];
    assert_eq!(make(512, big, 0, &files).err(), Some(Error::Full));
    // A folder of one 512-byte cluster holds 16 names, and the root 16.
    let names: Vec<String> = (0..17).map(|n| format!("F{n}.TXT")).collect();
    let many: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b"x"[..])).collect();
    assert_eq!(make(512, big, 0, &many).err(), Some(Error::Full));
    assert!(make(512, big, 0, &many[..16]).is_ok());
}

#[test]
fn a_failing_device_is_an_error_not_a_panic() {
    let files: [(&str, &[u8]); 1] = [("A.TXT", &b"x"[..])];
    let result = format32(&params(512, least_sectors(512)), &files, &mut |_, _| Err(Fault));
    assert_eq!(result.err(), Some(Error::Device));
}
