//! The program that makes a stick: what it makes, what it refuses, the line it
//! asks for, and the order it writes in. Every target here is an image file.
#![cfg(feature = "stick")]

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use nacre_fat::{Params, format32};
use nacre_fs::device::{BLOCK, BlockDevice, FileDevice};
use nacre_fs::stick::*;
use nacre_fs::{Fs, OpenOptions};

/// A temporary file that is removed at the end.
struct Tmp(PathBuf);

impl Tmp {
    fn new(name: &str) -> Tmp {
        let path = std::env::temp_dir().join(format!("nacre-stick-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        Tmp(path)
    }
    fn path(&self) -> PathBuf {
        self.0.clone()
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn boot() -> Vec<u8> {
    (0..3000u32).map(|i| (i * 7 + 1) as u8).collect()
}

fn no_question(_: &str) -> String {
    panic!("nothing on a new image file is lost: no question");
}

/// A small new image: a 36 MiB boot partition and the rest for the pool.
fn small(path: PathBuf, size_mib: u64) -> Options {
    let mut o = Options::new(path, boot());
    o.size_mib = Some(size_mib);
    o.esp_mib = Some(36);
    o
}

fn disk(path: &Path, block: usize) -> Disk {
    Disk::new(File::options().read(true).write(true).open(path).unwrap(), block, None).unwrap()
}

/// The pool in the Pearl partition reads and passes `check`.
fn pool_is_sound(path: &Path, block: usize, plan: &Plan, pool: [u8; 16]) {
    let file = File::open(path).unwrap();
    let device = FileDevice::window(file, plan.pearl.0 * block as u64, plan.pearl.1 * block as u64 / BLOCK as u64, true);
    let mut fs = Fs::open(device, OpenOptions { read_only: true, ..OpenOptions::default() }).unwrap();
    assert!(fs.check().unwrap().errors.is_empty());
    assert_eq!(fs.info().pool, pool);
}

fn line_for(name: &str, bytes: u64) -> String {
    format!("{name} {} ERASE\n", size_text(bytes))
}

#[test]
fn a_new_image_is_a_gpt_with_a_boot_volume_and_a_pool() {
    let image = Tmp::new("new512");
    let tree = Tmp::new("tree512");
    std::fs::create_dir_all(tree.path().join("wasm/deep")).unwrap();
    std::fs::write(tree.path().join("wasm/run.bin"), vec![7u8; 3 * 1024 * 1024 + 5]).unwrap();
    std::fs::write(tree.path().join("wasm/deep/x.txt"), b"x").unwrap();
    let mut o = small(image.path(), 100);
    o.config = Some(b"console=serial\n".to_vec());
    o.tree = Some(tree.path());
    let done = make(&o, &mut no_question).unwrap();
    assert_eq!(done.files, 2);
    assert_eq!(done.plan.esp, (2048, 36 * 2048));
    assert_eq!(done.plan.pearl.0, 2048 + 36 * 2048);
    assert_eq!(done.plan.pearl.1 % 2048, 0);
    assert!(done.writes >= 5 + 2, "it wrote {} times", done.writes);
    pool_is_sound(&image.path(), 512, &done.plan, done.pool);
    // What `inspect` says of it is what a second run would refuse.
    let mut d = disk(&image.path(), 512);
    let seen = inspect(&mut d);
    assert!(seen.efi && seen.unreadable.is_none(), "{seen:?}");
    assert!(seen.lines.iter().any(|l| l.contains("\"PEARL\"")), "{seen:?}");
    let parts = nacre_gpt::partitions(&std::fs::read(image.path()).unwrap(), 512).unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!((parts[0].type_guid, parts[0].name.as_str()), (nacre_gpt::ESP, "ESP"));
    assert_eq!((parts[1].type_guid, parts[1].name.as_str()), (PEARL_TYPE, "PEARL"));
    assert_eq!(parts[1].start, done.plan.pearl.0);
    assert_eq!(parts[1].end, done.plan.pearl.0 + done.plan.pearl.1 - 1);
}

#[test]
fn a_4096_byte_image_has_a_boot_volume_large_enough_for_fat32() {
    let image = Tmp::new("new4096");
    let mut o = Options::new(image.path(), boot());
    o.block = 4096;
    o.size_mib = Some(420);
    let done = make(&o, &mut no_question).unwrap();
    assert!(done.plan.esp.1 * 4096 >= 256 * MIB, "a boot volume of {} blocks", done.plan.esp.1);
    assert_eq!(done.plan.esp.0, 256);
    pool_is_sound(&image.path(), 4096, &done.plan, done.pool);
    assert!(inspect(&mut disk(&image.path(), 4096)).efi);
}

#[test]
fn a_boot_volume_too_small_for_the_block_size_is_refused() {
    let image = Tmp::new("small4096");
    let mut o = small(image.path(), 400);
    o.block = 4096;
    assert!(matches!(make(&o, &mut no_question), Err(MakeError::Refused(Refusal::EspTooSmall(n))) if n >= 257));
    assert!(!image.path().exists(), "a refused new image is not left behind");
}

#[test]
fn an_image_needs_a_size_and_no_name_is_taken() {
    let image = Tmp::new("nosize");
    let o = Options::new(image.path(), boot());
    assert_eq!(make(&o, &mut no_question), Err(MakeError::Refused(Refusal::NeedsSize)));
    assert!(!image.path().exists());
    std::fs::write(image.path(), vec![0u8; 1 << 20]).unwrap();
    let o = small(image.path(), 100);
    assert_eq!(make(&o, &mut no_question), Err(MakeError::Refused(Refusal::Exists)));
    assert_eq!(std::fs::read(image.path()).unwrap(), vec![0u8; 1 << 20]);
}

#[test]
fn a_stick_this_tool_made_is_not_made_again() {
    let image = Tmp::new("again");
    let mut o = small(image.path(), 60);
    make(&o, &mut no_question).unwrap();
    let before = std::fs::read(image.path()).unwrap();
    o.overwrite = true;
    let mut asked = 0;
    let result = make(&o, &mut |_| {
        asked += 1;
        String::new()
    });
    assert!(matches!(result, Err(MakeError::Refused(Refusal::HasEfi(_)))), "{result:?}");
    assert_eq!(asked, 0, "a refusal comes before the question");
    assert_eq!(std::fs::read(image.path()).unwrap(), before, "nothing was written");
    let message = result.unwrap_err().to_string();
    assert!(message.contains("erase it first"), "{message}");
}

/// A disk image of `mib` MiB with `bytes` at `at`, each as a file of its own.
fn disk_with(path: &Path, mib: u64, parts: &[(u64, Vec<u8>)]) {
    let mut f = File::create(path).unwrap();
    f.set_len(mib * MIB).unwrap();
    for (at, bytes) in parts {
        f.seek(SeekFrom::Start(*at)).unwrap();
        f.write_all(bytes).unwrap();
    }
}

fn fat_volume(sectors: u64, hidden: u32, files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut image = vec![0u8; sectors as usize * 512];
    let p = Params { sector: 512, sectors, hidden, serial: 1, label: *b"STICK      " };
    format32(&p, files, &mut |at, bytes| {
        let at = at as usize * 512;
        image[at..at + bytes.len()].copy_from_slice(bytes);
        Ok(())
    })
    .unwrap();
    image
}

fn mbr(entries: &[(u8, u32, u32)]) -> Vec<u8> {
    let mut sector = vec![0u8; 512];
    for (n, (kind, start, count)) in entries.iter().enumerate() {
        let at = 446 + 16 * n;
        sector[at + 4] = *kind;
        sector[at + 8..at + 12].copy_from_slice(&start.to_le_bytes());
        sector[at + 12..at + 16].copy_from_slice(&count.to_le_bytes());
    }
    sector[510] = 0x55;
    sector[511] = 0xAA;
    sector
}

/// Makes over `path`, which holds something, and says what came of it. The
/// question is answered with a right line, so that only a refusal stops it.
fn remake(path: &Path) -> (Result<Done, MakeError>, Vec<u8>) {
    let before = std::fs::read(path).unwrap();
    let name = path.file_name().unwrap().to_string_lossy().to_string();
    let mut o = small(path.to_path_buf(), 0);
    o.overwrite = true;
    let line = line_for(&name, before.len() as u64);
    let result = make(&o, &mut |_| line.clone());
    (result, before)
}

#[test]
fn every_kind_of_boot_stick_is_refused_and_left_as_it_was() {
    let efi_file: &[(&str, &[u8])] = &[("EFI/BOOT/BOOTX64.EFI", &b"boot"[..])];
    let cfg_only: &[(&str, &[u8])] = &[("NACRE.CFG", &b"x"[..])];
    let sectors = 70_000;
    // A volume over the whole disk with an EFI folder; with NACRE.CFG only.
    for (name, files) in [("whole-efi", efi_file), ("whole-cfg", cfg_only)] {
        let tmp = Tmp::new(name);
        disk_with(&tmp.path(), 40, &[(0, fat_volume(sectors, 0, files))]);
        let (result, before) = remake(&tmp.path());
        assert!(matches!(result, Err(MakeError::Refused(Refusal::HasEfi(_)))), "{name}: {result:?}");
        assert_eq!(std::fs::read(tmp.path()).unwrap(), before, "{name}");
    }
    // A stick of the common kind: an MBR, a FAT32 partition of type 0x0C, and the boot folder in it.
    let tmp = Tmp::new("mbr-fat");
    let volume = fat_volume(sectors, 2048, efi_file);
    disk_with(&tmp.path(), 40, &[(0, mbr(&[(0x0C, 2048, sectors as u32)])), (2048 * 512, volume)]);
    let (result, before) = remake(&tmp.path());
    assert!(matches!(result, Err(MakeError::Refused(Refusal::HasEfi(_)))), "{result:?}");
    assert_eq!(std::fs::read(tmp.path()).unwrap(), before);
    // An MBR partition of type 0xEF.
    let tmp = Tmp::new("mbr-ef");
    disk_with(&tmp.path(), 40, &[(0, mbr(&[(0xEF, 2048, 4096)]))]);
    let (result, before) = remake(&tmp.path());
    assert!(matches!(result, Err(MakeError::Refused(Refusal::HasEfi(_)))), "{result:?}");
    assert_eq!(std::fs::read(tmp.path()).unwrap(), before);
}

#[test]
fn what_cannot_be_looked_at_is_refused() {
    let sectors = 70_000;
    let mut cases: Vec<(&str, Vec<(u64, Vec<u8>)>)> = Vec::new();
    // A GPT header's signature with nothing behind it.
    cases.push(("bad-gpt", vec![(0, mbr(&[(0xEE, 1, 0xFFFF)])), (512, b"EFI PART".to_vec())]));
    // A protective MBR and no header.
    cases.push(("lone-protective", vec![(0, mbr(&[(0xEE, 1, 0xFFFF)]))]));
    // An extended partition.
    cases.push(("extended", vec![(0, mbr(&[(0x0F, 2048, 4096)]))]));
    // A FAT volume whose size does not hold together.
    let mut broken = fat_volume(sectors, 2048, &[("A.TXT", &b"a"[..])]);
    broken[36..40].copy_from_slice(&0u32.to_le_bytes());
    cases.push(("broken-fat", vec![(0, mbr(&[(0x0C, 2048, sectors as u32)])), (2048 * 512, broken)]));
    for (name, parts) in cases {
        let tmp = Tmp::new(name);
        disk_with(&tmp.path(), 40, &parts);
        let (result, before) = remake(&tmp.path());
        assert!(matches!(result, Err(MakeError::Refused(Refusal::Unreadable(_)))), "{name}: {result:?}");
        assert_eq!(std::fs::read(tmp.path()).unwrap(), before, "{name}");
    }
}

#[test]
fn a_disk_of_other_data_is_shown_and_made_on_a_right_line() {
    // A FAT volume that holds no boot files, with a label to show.
    let tmp = Tmp::new("plain-fat");
    disk_with(&tmp.path(), 60, &[(0, mbr(&[(0x0C, 2048, 70_000)])), (2048 * 512, fat_volume(70_000, 2048, &[("A.TXT", &b"a"[..])]))]);
    let name = tmp.path().file_name().unwrap().to_string_lossy().to_string();
    let mut asked = Vec::new();
    let mut o = small(tmp.path(), 0);
    o.overwrite = true;
    let done = make(&o, &mut |q| {
        asked.push(q.to_string());
        line_for(&name, 60 * MIB)
    })
    .unwrap();
    assert_eq!(asked.len(), 1);
    let q = &asked[0];
    assert!(q.contains(&name) && q.contains("60.0 MiB") && q.contains("MBR partition 1") && q.contains("label \"STICK\""), "{q}");
    assert!(q.contains(&format!("{name} 60.0 MiB ERASE")), "{q}");
    pool_is_sound(&tmp.path(), 512, &done.plan, done.pool);
}

#[test]
fn the_wrong_line_writes_nothing() {
    let tmp = Tmp::new("wrong-line");
    std::fs::write(tmp.path(), vec![0u8; 50 * MIB as usize]).unwrap();
    let name = tmp.path().file_name().unwrap().to_string_lossy().to_string();
    let mut o = small(tmp.path(), 0);
    o.overwrite = true;
    let wrong = [
        String::new(),
        "ERASE\n".to_string(),
        "yes\n".to_string(),
        format!("{name} 50.0 MiB erase\n"),
        format!("{name} 50.0 MiB ERASE now\n"),
        format!("other 50.0 MiB ERASE\n"),
        format!("{name} 50 MiB ERASE\n"),
        format!("{name} 60.0 MiB ERASE\n"),
        format!(" {name} 50.0 MiB ERASE\n"),
    ];
    for line in wrong {
        let result = make(&o, &mut |_| line.clone());
        assert_eq!(result, Err(MakeError::NotConfirmed), "{line:?}");
        assert!(std::fs::read(tmp.path()).unwrap().iter().all(|&b| b == 0), "{line:?}");
    }
    let right = make(&o, &mut |_| format!("{name} 50.0 MiB ERASE\r\n")).unwrap();
    pool_is_sound(&tmp.path(), 512, &right.plan, right.pool);
}

#[test]
fn a_target_that_changes_after_it_was_shown_is_not_written() {
    let tmp = Tmp::new("changed");
    std::fs::write(tmp.path(), vec![0u8; 50 * MIB as usize]).unwrap();
    let name = tmp.path().file_name().unwrap().to_string_lossy().to_string();
    let mut o = small(tmp.path(), 0);
    o.overwrite = true;
    let path = tmp.path();
    let result = make(&o, &mut |_| {
        // Another program puts a boot sector signature on the disk.
        let mut f = File::options().write(true).open(&path).unwrap();
        f.seek(SeekFrom::Start(510)).unwrap();
        f.write_all(&[0x55, 0xAA]).unwrap();
        line_for(&name, 50 * MIB)
    });
    assert_eq!(result, Err(MakeError::Changed));
    let now = std::fs::read(tmp.path()).unwrap();
    assert_eq!(&now[510..512], &[0x55, 0xAA]);
    assert!(now.iter().enumerate().all(|(n, &b)| b == 0 || n == 510 || n == 511), "only the other program wrote");
}

#[test]
fn a_regular_file_is_not_a_device() {
    let tmp = Tmp::new("not-a-device");
    std::fs::write(tmp.path(), vec![0u8; 50 * MIB as usize]).unwrap();
    let mut o = small(tmp.path(), 0);
    o.device = true;
    o.probe = Probe { removable: Some(true), usb: Some(true), mounted: Some(false), block: Some(512), bytes: None };
    let result = make(&o, &mut |_| panic!("no question"));
    assert!(matches!(result, Err(MakeError::Refused(Refusal::NotADevice))), "{result:?}");
    assert!(std::fs::read(tmp.path()).unwrap().iter().all(|&b| b == 0));
}

fn facts(device: bool) -> Facts {
    Facts {
        name: "sdb".into(),
        device,
        exists: true,
        bytes: 64_000_000_000,
        removable: Some(true),
        usb: Some(true),
        mounted: Some(false),
        model: None,
        contents: Contents { lines: vec!["GPT partition 1: \"x\", 1.0 GiB".into()], efi: false, unreadable: None },
    }
}

#[test]
fn a_device_is_refused_unless_it_is_known_removable_and_not_in_use() {
    assert_eq!(refuse(&facts(true), false), Ok(()));
    for removable in [None, Some(false)] {
        let f = Facts { removable, ..facts(true) };
        assert_eq!(refuse(&f, true), Err(Refusal::NotRemovable), "{removable:?}");
    }
    // Removable is not enough: it has to be attached by USB.
    for usb in [None, Some(false)] {
        let f = Facts { usb, ..facts(true) };
        assert_eq!(refuse(&f, true), Err(Refusal::NotRemovable), "{usb:?}");
    }
    for mounted in [None, Some(true)] {
        let f = Facts { mounted, ..facts(true) };
        assert_eq!(refuse(&f, true), Err(Refusal::Mounted), "{mounted:?}");
    }
    // Overwrite is for image files: it lifts nothing for a device.
    let efi = Facts { contents: Contents { efi: true, lines: vec!["an EFI system partition".into()], unreadable: None }, ..facts(true) };
    assert!(matches!(refuse(&efi, true), Err(Refusal::HasEfi(_))));
    let odd = Facts { contents: Contents { unreadable: Some("x".into()), ..Contents::default() }, ..facts(true) };
    assert!(matches!(refuse(&odd, true), Err(Refusal::Unreadable(_))));
    // An image file.
    assert_eq!(refuse(&facts(false), false), Err(Refusal::Exists));
    assert_eq!(refuse(&facts(false), true), Ok(()));
    assert_eq!(refuse(&Facts { exists: false, ..facts(false) }, false), Ok(()));
    // Says what to do.
    let text = Refusal::HasEfi(vec![]).to_string();
    assert!(text.contains("erase it first") && text.contains("no override"), "{text}");
}

#[test]
fn the_line_to_type_names_the_disk_and_its_size() {
    let f = facts(true);
    assert_eq!(typed_line(&f), "sdb 59.6 GiB ERASE");
    assert_eq!(typed_line(&Facts { name: "sdc".into(), ..f.clone() }), "sdc 59.6 GiB ERASE");
    assert_eq!(typed_line(&Facts { bytes: 31_914_983_424, ..f.clone() }), "sdb 29.7 GiB ERASE");
    assert_eq!(size_text(50 * MIB), "50.0 MiB");
    assert!(must_confirm(&f) && must_confirm(&facts(false)));
    assert!(!must_confirm(&Facts { exists: false, ..facts(false) }));
    let p = plan(f.bytes / 512, 512, None, None).unwrap();
    let text = question(&f, &p);
    for wanted in ["sdb", "59.6 GiB", "64000000000 bytes", "GPT partition 1", "erased", "sdb 59.6 GiB ERASE"] {
        assert!(text.contains(wanted), "{wanted}: {text}");
    }
}

#[test]
fn the_layout_is_aligned_inside_the_usable_range_and_bounded() {
    for (block, per) in [(512usize, 2048u64), (4096, 256)] {
        let total = (40u64 << 30) / block as u64;
        let p = plan(total, block, None, None).unwrap();
        let (first, last) = nacre_gpt::usable(total, block).unwrap();
        assert_eq!(p.esp.0 % per, 0);
        assert_eq!(p.pearl.0 % per, 0);
        assert_eq!(p.pearl.0, p.esp.0 + p.esp.1);
        assert!(p.esp.0 >= first && p.pearl.0 + p.pearl.1 - 1 <= last);
        assert_eq!(p.pearl.1 * block as u64, PEARL_DEFAULT_MIB * MIB, "capped");
        assert!(p.esp.1 * block as u64 >= ESP_DEFAULT_MIB * MIB);
        // What is asked for is what is made.
        let q = plan(total, block, Some(300), Some(1000)).unwrap();
        assert_eq!((q.esp.1, q.pearl.1), (300 * per, 1000 * per));
    }
    let total = (1u64 << 30) / 512;
    assert_eq!(plan(total, 512, Some(10), None), Err(Refusal::EspTooSmall(34)));
    assert_eq!(plan(total, 512, None, Some(0)), Err(Refusal::PearlTooSmall));
    assert_eq!(plan(total, 512, None, Some(2000)), Err(Refusal::PearlTooSmall));
    assert_eq!(plan(total, 512, Some(513), None), Err(Refusal::EspTooLarge(512)));
    let total = (400u64 << 20) / 512;
    assert_eq!(plan(total, 512, Some(397), None).unwrap().pearl.1, 2048);
    assert_eq!(plan(total, 512, Some(398), None), Err(Refusal::PearlTooSmall));
    assert_eq!(plan(total, 512, Some(399), None), Err(Refusal::TooSmall));
    assert_eq!(plan(10, 512, None, None), Err(Refusal::TooSmall));
    assert_eq!(plan(total, 1024, None, None), Err(Refusal::Block));
}

#[test]
fn the_table_is_written_last_and_the_mbr_after_everything() {
    let total = 200_000u64;
    let parts = [nacre_gpt::NewPartition {
        type_guid: PEARL_TYPE,
        unique_guid: [3; 16],
        start: 2048,
        end: 4095,
        attributes: 0,
        name: "P",
    }];
    let writes = nacre_gpt::table(total, 512, [9; 16], &parts).unwrap();
    let mut sorted = order(total, writes.clone());
    assert_eq!(sorted.len(), writes.len());
    let at: Vec<u64> = sorted.iter().map(|w| w.0).collect();
    assert_eq!(at[at.len() - 1], 0, "the protective MBR is last: {at:?}");
    assert_eq!(at[at.len() - 2], 1, "the primary header before it: {at:?}");
    assert_eq!(at[at.len() - 3], total - 1, "the backup header before that: {at:?}");
    sorted.sort();
    let mut all = writes;
    all.sort();
    assert_eq!(sorted, all, "the same writes");
}

#[test]
fn a_stick_pulled_out_half_way_does_not_look_finished() {
    // How many writes a whole run takes.
    let whole = Tmp::new("pull-whole");
    let total = make(&small(whole.path(), 50), &mut no_question).unwrap().writes;
    assert!(total > 10);
    let mut cuts: Vec<usize> = (0..6).chain((6..total).step_by(9)).chain(total - 6..total).collect();
    cuts.sort();
    cuts.dedup();
    for n in cuts {
        let tmp = Tmp::new(&format!("pull-{n}"));
        let mut o = small(tmp.path(), 50);
        o.stop_after = Some(n);
        let result = make(&o, &mut no_question);
        assert!(matches!(result, Err(MakeError::Failed(_))), "cut after {n} of {total}: {result:?}");
        let bytes = std::fs::read(tmp.path()).unwrap_or_default();
        // A new image that failed is not left behind; if one were, it would have no table.
        if bytes.is_empty() {
            continue;
        }
        assert!(bytes[..512].iter().all(|&b| b == 0), "cut after {n}: the protective MBR is there");
        assert!(nacre_gpt::partitions(&bytes, 512).is_err(), "cut after {n}: a table reads");
    }
}

#[test]
fn a_window_of_a_file_is_a_device_of_its_own() {
    let tmp = Tmp::new("window");
    let f = File::create(tmp.path()).unwrap();
    f.set_len(2 * MIB).unwrap();
    let mut d = FileDevice::window(File::options().read(true).write(true).open(tmp.path()).unwrap(), 10 * 4096, 4, false);
    assert_eq!(d.info().blocks, 4);
    d.write(1, &vec![0xAB; BLOCK], false).unwrap();
    d.flush().unwrap();
    let bytes = std::fs::read(tmp.path()).unwrap();
    assert!(bytes[11 * 4096..12 * 4096].iter().all(|&b| b == 0xAB));
    assert!(bytes[..11 * 4096].iter().all(|&b| b == 0) && bytes[12 * 4096..].iter().all(|&b| b == 0));
    let mut back = vec![0; BLOCK];
    d.read(1, &mut back).unwrap();
    assert!(back.iter().all(|&b| b == 0xAB));
}

#[test]
fn the_system_is_asked_the_right_question() {
    let mounts = "/dev/sda2 / ext4 rw 0 0\n/dev/sdb1 /media/u vfat rw 0 0\n/dev/nvme0n1p3 /home ext4 rw 0 0\ntmpfs /run tmpfs rw 0 0\n";
    let usb = "/sys/devices/pci0000:00/0000:00:14.0/usb2/2-1/2-1:1.0/host6/target6:0:0/6:0:0:0";
    let sata = "/sys/devices/pci0000:00/0000:00:17.0/ata1/host0/target0:0:0/0:0:0:0";
    let p = linux_probe("sdb", Some("1\n"), Some("512\n"), Some(mounts), Some(usb));
    assert_eq!(p, Probe { removable: Some(true), usb: Some(true), mounted: Some(true), block: Some(512), bytes: None });
    let p = linux_probe("sdc", Some("1\n"), Some("4096\n"), Some(mounts), Some(usb));
    assert_eq!((p.mounted, p.block, p.usb), (Some(false), Some(4096), Some(true)));
    // An internal disk that the kernel calls removable is not on USB.
    assert_eq!(linux_probe("sdc", Some("1"), None, Some(mounts), Some(sata)).usb, Some(false));
    assert_eq!(linux_probe("sda", Some("0\n"), None, Some(mounts), Some(usb)).removable, Some(false));
    assert_eq!(linux_probe("sda", Some("0\n"), None, Some(mounts), Some(usb)).mounted, Some(true));
    // What could not be read is not said.
    let none = linux_probe("sdb", None, None, None, None);
    assert_eq!((none.removable, none.usb, none.mounted), (None, None, None));
    assert_eq!(linux_probe("nvme0n1", Some("0"), None, Some(mounts), None).mounted, Some(true));
    assert_eq!(linux_probe("nvme0n2", Some("1"), None, Some(mounts), None).mounted, Some(false));
    assert_eq!(linux_probe("sdba", Some("1"), None, Some(mounts), None).mounted, Some(false), "sdb1 is not sdba's");

    let info = "   Device Identifier:         disk4\n   Whole:                     Yes\n   Device Location:           External\n   Removable Media:           Removable\n   Protocol:                  USB\n   Device Block Size:         512 Bytes\n   Disk Size:                 32.0 GB (32015679488 Bytes) (exactly 62530624 512-Byte-Units)\n";
    let list = "/dev/disk4 (external, physical):\n   #:  TYPE NAME SIZE IDENTIFIER\n   0:  FDisk_partition_scheme  *32.0 GB disk4\n   1:  DOS_FAT_32 STICK  32.0 GB disk4s1\n";
    let mount = "/dev/disk3s1s1 on / (apfs, local)\n/dev/disk4s1 on /Volumes/STICK (msdos, local)\n";
    let p = macos_probe("disk4", Some(info), Some(list), Some(mount));
    assert_eq!(p, Probe { removable: Some(true), usb: Some(true), mounted: Some(true), block: Some(512), bytes: Some(32_015_679_488) });
    assert_eq!(macos_probe("disk5", Some(info), Some(list), Some(mount)).mounted, Some(false));
    assert_eq!(macos_probe("disk40", Some(info), Some(list), Some(mount)).mounted, Some(false), "disk4s1 is not disk40's");
    // A disk with an APFS container is not said to be unmounted: its volumes are mounted from a disk of their own.
    let apfs = "/dev/disk4 (external, physical):\n   0: GUID_partition_scheme  *32.0 GB disk4\n   2: Apple_APFS Container disk5  31.8 GB disk4s2\n";
    assert_eq!(macos_probe("disk4", Some(info), Some(apfs), Some("")).mounted, None);
    // Programs that did not run say nothing.
    let silent = macos_probe("disk4", None, None, None);
    assert_eq!((silent.removable, silent.usb, silent.mounted), (None, None, None));
    assert_eq!(macos_probe("disk4", Some(info), Some(list), None).mounted, None);
    let internal = "   Whole:                     Yes\n   Device Location:           Internal\n   Removable Media:           Fixed\n   Protocol:                  Apple Fabric\n";
    assert_eq!(macos_probe("disk0", Some(internal), Some(list), Some(mount)).usb, Some(false));
    assert_eq!(macos_probe("disk0", Some(internal), Some(list), Some(mount)).removable, Some(false));
    let external_ssd = "   Whole:                     Yes\n   Device Location:           External\n   Removable Media:           Fixed\n   Protocol:                  USB\n";
    assert_eq!(macos_probe("disk6", Some(external_ssd), Some(list), Some(mount)).removable, Some(false), "not removable");
    let partition = "   Whole:                     No\n   Device Location:           External\n   Removable Media:           Removable\n   Protocol:                  USB\n";
    assert_eq!(macos_probe("disk4s1", Some(partition), Some(list), Some(mount)).usb, Some(false), "not a whole disk");
    assert_eq!(macos_probe("disk4", Some(""), Some(list), Some(mount)).removable, None, "no answer is no");
}

#[test]
fn what_a_path_is_decides_and_never_the_option() {
    let device = if cfg!(target_os = "macos") { Kind::Char } else { Kind::Block };
    let other = if cfg!(target_os = "macos") { Kind::Block } else { Kind::Char };
    assert_eq!(kind_allowed(Kind::File, false), Ok(()));
    assert_eq!(kind_allowed(Kind::Block, false), Err(Refusal::IsADevice));
    assert_eq!(kind_allowed(Kind::Char, false), Err(Refusal::IsADevice));
    assert_eq!(kind_allowed(Kind::Other, false), Err(Refusal::NotAFile));
    assert_eq!(kind_allowed(Kind::File, true), Err(Refusal::NotADevice));
    assert_eq!(kind_allowed(Kind::Other, true), Err(Refusal::NotADevice));
    assert_eq!(kind_allowed(other, true), Err(Refusal::NotADevice));
    if cfg!(any(target_os = "linux", target_os = "macos")) {
        assert_eq!(kind_allowed(device, true), Ok(()));
    }
}

#[cfg(unix)]
#[test]
fn a_device_without_the_option_is_refused_before_anything_else() {
    // /dev/null is a character device that always exists; --overwrite lifts nothing for it.
    let mut o = small(PathBuf::from("/dev/null"), 100);
    o.overwrite = true;
    let result = make(&o, &mut |_| panic!("no question"));
    assert_eq!(result, Err(MakeError::Refused(Refusal::IsADevice)));
    // And a link to a device is the device.
    let link = Tmp::new("link-to-null");
    std::os::unix::fs::symlink("/dev/null", link.path()).unwrap();
    let mut o = small(link.path(), 100);
    o.overwrite = true;
    assert_eq!(make(&o, &mut |_| panic!("no question")), Err(MakeError::Refused(Refusal::IsADevice)));
    // A folder is not a file.
    let mut o = small(std::env::temp_dir(), 100);
    o.overwrite = true;
    assert_eq!(make(&o, &mut |_| panic!("no question")), Err(MakeError::Refused(Refusal::NotAFile)));
}

#[test]
fn a_device_is_not_made_unless_the_line_is_typed_at_a_terminal() {
    let tmp = Tmp::new("piped");
    std::fs::write(tmp.path(), vec![0u8; 50 * MIB as usize]).unwrap();
    let mut o = small(tmp.path(), 0);
    o.device = true;
    o.terminal = false;
    let result = make(&o, &mut |_| panic!("no question"));
    let expected = if cfg!(any(target_os = "linux", target_os = "macos")) { Refusal::NotATerminal } else { Refusal::NoDevices };
    assert_eq!(result, Err(MakeError::Refused(expected)));
    assert!(std::fs::read(tmp.path()).unwrap().iter().all(|&b| b == 0));
}

#[cfg(unix)]
#[test]
fn a_folder_that_cannot_be_put_in_is_found_before_anything_is_written() {
    let image = Tmp::new("badtree-img");
    let tree = Tmp::new("badtree");
    std::fs::create_dir_all(tree.path()).unwrap();
    std::os::unix::fs::symlink("/etc", tree.path().join("link")).unwrap();
    let mut o = small(image.path(), 100);
    o.tree = Some(tree.path());
    let result = make(&o, &mut no_question);
    assert!(matches!(result, Err(MakeError::Refused(Refusal::Tree(_)))), "{result:?}");
    assert!(!image.path().exists());
    let _ = std::fs::remove_dir_all(tree.path());
}

/// Answers the question with the line it asks for.
fn typed(question: &str) -> String {
    let line = question.split("type exactly:  ").nth(1).unwrap().lines().next().unwrap();
    format!("{line}\n")
}

#[test]
fn a_half_made_stick_is_taken_again_or_the_program_says_what_to_do() {
    let whole = Tmp::new("again-whole");
    let total = make(&small(whole.path(), 50), &mut no_question).unwrap().writes;
    for n in [0, 1, 2, 10, total - 6, total - 3, total - 2, total - 1] {
        let tmp = Tmp::new(&format!("again-{n}"));
        let mut cut = small(tmp.path(), 50);
        cut.stop_after = Some(n);
        let first = make(&cut, &mut no_question);
        let message = first.unwrap_err().to_string();
        assert!(message.contains("erase"), "cut after {n}: {message}");
        // Run it again on what the failed run left, with a right line.
        let mut again = small(tmp.path(), 50);
        again.overwrite = true;
        let result = make(&again, &mut |q| typed(q));
        match result {
            Ok(done) => pool_is_sound(&tmp.path(), 512, &done.plan, done.pool),
            Err(MakeError::Refused(why @ (Refusal::Unreadable(_) | Refusal::HasEfi(_)))) => {
                assert!(why.to_string().contains("erase"), "cut after {n}: {why}");
            }
            other => panic!("cut after {n}: {other:?}"),
        }
    }
}

#[test]
fn what_can_be_known_beforehand_is_checked_before_anything_is_erased() {
    // A name that the pool refuses.
    let image = Tmp::new("long-name");
    let mut o = small(image.path(), 100);
    o.name = "n".repeat(300);
    assert!(matches!(make(&o, &mut no_question), Err(MakeError::Refused(Refusal::Tree(_)))));
    assert!(!image.path().exists());
    // A boot file that does not fit its partition.
    let mut o = small(image.path(), 100);
    o.boot = vec![1u8; 40 * MIB as usize];
    assert!(matches!(make(&o, &mut no_question), Err(MakeError::Refused(Refusal::Boot(_)))));
    assert!(!image.path().exists());
    // The same on a disk that holds something: no question, and nothing written.
    std::fs::write(image.path(), vec![0u8; 100 * MIB as usize]).unwrap();
    let mut o = small(image.path(), 0);
    o.overwrite = true;
    o.boot = vec![1u8; 40 * MIB as usize];
    assert!(matches!(make(&o, &mut |_| panic!("no question")), Err(MakeError::Refused(Refusal::Boot(_)))));
    assert!(std::fs::read(image.path()).unwrap().iter().all(|&b| b == 0));
    // Sizes that would overflow.
    assert_eq!(plan(1 << 40, 512, Some(u64::MAX), None), Err(Refusal::EspTooLarge(512)));
}

#[test]
fn only_not_supported_passes_as_the_answer_to_a_flush_of_a_raw_disk() {
    use nacre_fs::device::flush_not_taken;
    let error = |n: i32| std::io::Error::from_raw_os_error(n);
    assert!(flush_not_taken(true, &error(25)), "ENOTTY");
    assert!(flush_not_taken(true, &error(45)), "ENOTSUP");
    for other in [5, 6, 16, 19] {
        assert!(!flush_not_taken(true, &error(other)), "errno {other}");
    }
    // A disk that is not raw is never excused.
    assert!(!flush_not_taken(false, &error(25)));
    assert!(!flush_not_taken(true, &std::io::Error::other("no number")));
}

#[test]
fn a_disk_that_cannot_be_opened_is_refused_with_words_that_are_true() {
    let mut o = Options::new(PathBuf::from("/nonexistent/disk"), vec![1]);
    o.device = true;
    o.terminal = true;
    o.probe = Probe { removable: Some(true), usb: Some(true), block: Some(512), bytes: Some(1 << 30), mounted: Some(false) };
    let refused = make(&o, &mut no_question);
    assert!(matches!(refused, Err(MakeError::Refused(_))), "{refused:?}");
    let text = MakeError::Refused(Refusal::Busy).to_string();
    assert!(text.contains("Nothing was written") && text.contains("Eject"), "{text}");
}

#[test]
fn a_disk_of_a_terabyte_is_never_made_a_stick_of_and_the_question_says_what_the_system_calls_the_disk() {
    let big = Facts { bytes: 1_000_204_886_016, ..facts(true) };
    assert_eq!(refuse(&big, false), Err(Refusal::TooLarge(1_000_204_886_016)));
    // An image file of that size is the person's own choice: the limit is for disks.
    assert_eq!(refuse(&Facts { exists: false, bytes: 1_000_204_886_016, ..facts(false) }, false), Ok(()));
    let at_most = Facts { bytes: DEVICE_MOST, ..facts(true) };
    assert_eq!(refuse(&at_most, false), Ok(()));
    let named = Facts { model: Some("SanDisk Cruzer".into()), ..facts(true) };
    let plan = plan(64_000_000_000 / 512, 512, None, None).unwrap();
    let asked = question(&named, &plan);
    assert!(asked.contains("a removable disk attached by USB, called \"SanDisk Cruzer\" by the system"), "{asked}");
    assert!(question(&facts(true), &plan).contains("a removable disk attached by USB.\n"), "no model is said when the system does not say one");
}

#[test]
fn the_pearl_partition_of_a_whole_image_is_found_and_read_as_a_pool() {
    let image = Tmp::new("whole512");
    let o = small(image.path(), 100);
    let done = make(&o, &mut no_question).unwrap();
    let file = std::fs::File::open(image.path()).unwrap();
    let (first, bytes) = pearl_partition(&file).expect("a Pearl partition");
    assert_eq!((first, bytes), (done.plan.pearl.0 * 512, done.plan.pearl.1 * 512));
    // An image with no table, a pool alone, has none: it is read as it is.
    let alone = Tmp::new("alone512");
    std::fs::write(alone.path(), vec![0u8; 1 << 20]).unwrap();
    assert_eq!(pearl_partition(&std::fs::File::open(alone.path()).unwrap()), None);
}
