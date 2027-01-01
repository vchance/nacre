//! The program that makes a stick (`docs/design-pearl-sticks.md` 7): a GPT
//! with a FAT32 boot partition and a Pearl partition holding a formatted pool.
//!
//! It runs on another computer, never on Nacre. It erases what is on its
//! target, so everything before the first write is a check: what the target
//! is, what it holds, a typed line that names it, and the same look again
//! through the handle that then writes. The order of writing is such that a
//! stick pulled out half way has no partition table, or one whose partitions
//! were written and checked first.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use nacre_fat::{Device, Fault, Params, Volume, format32, least_sectors};
use nacre_gpt::{ESP, NewPartition};

use crate::device::{BLOCK, FileDevice};
use crate::{Durability, FormatOptions, Fs, OpenOptions, Retention, Stamp};

/// The Pearl partition's type GUID, `48b6bc8e-8ee2-4916-8b74-dcfd944aabca`, as
/// a GPT entry holds it.
pub const PEARL_TYPE: [u8; 16] = [
    0x8e, 0xbc, 0xb6, 0x48, 0xe2, 0x8e, 0x16, 0x49, 0x8b, 0x74, 0xdc, 0xfd, 0x94, 0x4a, 0xab, 0xca,
];
/// A mebibyte.
pub const MIB: u64 = 1 << 20;
/// The boot partition's size when nothing is said, at least.
pub const ESP_DEFAULT_MIB: u64 = 64;
/// The Pearl partition's largest size when nothing is said.
pub const PEARL_DEFAULT_MIB: u64 = 16 * 1024;
/// What the last written write is cleared of at each end of the disk: where
/// an old table, its backup, a boot sector or a pool label can be.
const CLEAR: u64 = MIB;

/// Why nothing was written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The target is not a block device (on macOS a raw disk), and `--device`
    /// was given.
    NotADevice,
    /// A device, and `--device` was not given.
    IsADevice,
    /// Neither a device nor an ordinary file, or a link to one.
    NotAFile,
    /// The target is not known to be a removable disk attached by USB. Nothing
    /// in the tool overrides this.
    NotRemovable,
    /// The boot partition asked for has more clusters than FAT32 of this tool
    /// makes; this many MiB is the most.
    EspTooLarge(u64),
    /// The folder for the pool cannot be put in.
    Tree(String),
    /// The boot volume cannot be made from the files given.
    Boot(String),
    /// A tool the program needs is not there.
    NoTool(String),
    /// This is not run from a terminal, and a device is asked for.
    NotATerminal,
    /// A device cannot be made on this system.
    NoDevices,
    /// Something on the target is mounted or in use, or it is not known not
    /// to be.
    Mounted,
    /// The system says the disk is busy: the open was refused and nothing was written.
    Busy,
    /// The target could not be looked at or opened, before anything was written.
    Open(String),
    /// An image file of that name exists, and `--overwrite` was not given.
    Exists,
    /// It holds an EFI system partition, an `EFI` folder or `NACRE.CFG`: a
    /// stick a computer boots from. With no override.
    HasEfi(Vec<String>),
    /// What it holds could not be read as what it says it is.
    Unreadable(String),
    /// The boot partition asked for is too small for a FAT32 volume of the
    /// disk's block size; this many MiB is the least.
    EspTooSmall(u64),
    /// No room for a Pearl partition of a mebibyte or more, or less room
    /// than asked for.
    PearlTooSmall,
    /// The disk is too small for a table.
    TooSmall,
    /// A block size other than 512 or 4096.
    Block,
    /// A new image file needs a size.
    NeedsSize,
    /// A disk larger than [`DEVICE_MOST`]: the size.
    TooLarge(u64),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::NotADevice => f.write_str("it is not a disk device"),
            Refusal::IsADevice => f.write_str("it is a device: say --device, which checks what a disk needs"),
            Refusal::NotAFile => f.write_str("it is neither a device nor an ordinary file (links to such are not followed)"),
            Refusal::NotRemovable => f.write_str(
                "it is not known to be a removable disk attached by USB (a system or internal disk is never written; \
                 what the system does not say clearly counts as no)",
            ),
            Refusal::EspTooLarge(most) => write!(f, "a boot partition of this tool is at most {most} MiB"),
            Refusal::NoTool(what) => write!(f, "{what}"),
            Refusal::Tree(why) => write!(f, "the folder for the pool cannot be put in: {why}"),
            Refusal::NotATerminal => f.write_str("a device is made only with the line typed at a terminal, not piped"),
            Refusal::NoDevices => f.write_str("devices are made on Linux and macOS only (an image file anywhere)"),
            Refusal::Mounted => f.write_str("something on it is mounted or in use, or that could not be told"),
            Refusal::Busy => f.write_str(
                "the system says the disk is busy, which it is when something of it is mounted or open (macOS mounts a stick when it is put in). \
Nothing was written. Eject it the way Finder or Disk Utility does (not pulling it out), or unmount it, and start again",
            ),
            Refusal::Open(why) => write!(f, "it could not be opened: {why}. Nothing was written"),
            Refusal::Exists => f.write_str("the image file exists; say --overwrite to make it again"),
            Refusal::HasEfi(lines) => write!(
                f,
                "it holds something a computer boots from ({}). This tool does not erase that, with no override. \
                 To use the stick, erase it first with the system's own disk tool (on Linux `wipefs -a` or \
                 GParted, on macOS `diskutil eraseDisk MS-DOS X MBR diskN`, on Windows Disk Management or `diskpart clean`), then run this again",
                lines.join("; ")
            ),
            Refusal::Unreadable(why) => write!(
                f,
                "what it holds could not be looked at: {why}. If a run of this program left it half made, erase it first with the system's own disk tool (as for a stick with an EFI partition), then run this again"
            ),
            Refusal::Boot(why) => write!(f, "the boot volume cannot be made: {why}"),
            Refusal::EspTooSmall(least) => write!(f, "a boot partition of this disk's block size has at least {least} MiB"),
            Refusal::PearlTooSmall => f.write_str("there is no room for a Pearl partition of the size asked for"),
            Refusal::TooSmall => f.write_str("the disk is too small"),
            Refusal::Block => f.write_str("the block size is not 512 or 4096"),
            Refusal::NeedsSize => f.write_str("a new image file needs --size-mib"),
            Refusal::TooLarge(bytes) => write!(f, "it is {}: more than a stick is ({}); this program does not make a stick of a disk that large, which is more likely one of the person's drives", size_text(*bytes), size_text(DEVICE_MOST)),
        }
    }
}

/// Why a stick was not made, or not made whole.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MakeError {
    /// Nothing was written.
    Refused(Refusal),
    /// The line typed was not the line asked for. Nothing was written.
    NotConfirmed,
    /// After the line was typed, the target was not what had been shown.
    /// Nothing was written.
    Changed,
    /// Something failed before the partition table was written: the stick
    /// has no table of ours and is not a usable stick. Make it again.
    Failed(String),
    /// Everything was written and what was read back was not what was
    /// written. The stick is not to be used.
    NotVerified(String),
}

impl std::fmt::Display for MakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MakeError::Refused(why) => write!(f, "refused, nothing was written: {why}"),
            MakeError::NotConfirmed => f.write_str("not confirmed, nothing was written"),
            MakeError::Changed => f.write_str("the target changed after it was shown, nothing was written"),
            MakeError::Failed(why) => write!(
                f,
                "failed: {why}. The stick is not finished and is not to be used. To make it again, run this again: if it says that what the stick holds cannot be looked at, or that it holds something a computer boots from, erase the stick first with the system's own disk tool"
            ),
            MakeError::NotVerified(why) => write!(
                f,
                "NOT FINISHED: {why}. The stick is not to be used. To make it again, erase it first with the system's own disk tool"
            ),
        }
    }
}

impl From<Refusal> for MakeError {
    fn from(why: Refusal) -> Self {
        MakeError::Refused(why)
    }
}

/// An error before the first write: a refusal, in words that are true (nothing was written).
fn not_begun(e: std::io::Error) -> MakeError {
    if e.raw_os_error() == Some(16) { Refusal::Busy.into() } else { Refusal::Open(e.to_string()).into() }
}

fn pre<T>(result: std::io::Result<T>) -> Result<T, MakeError> {
    result.map_err(not_begun)
}

fn io<T>(result: std::io::Result<T>) -> Result<T, MakeError> {
    result.map_err(|e| MakeError::Failed(e.to_string()))
}

// ---- the disk ------------------------------------------------------------

/// The target, open once: reads, writes and flushes through one handle.
pub struct Disk {
    file: File,
    block: usize,
    blocks: u64,
    writes: usize,
    stop_after: Option<usize>,
    /// A raw character device (macOS): `F_FULLFSYNC` is not taken by one.
    raw: bool,
}

impl Disk {
    /// A disk of `block`-byte blocks in `file`: as many as it holds. `said` is
    /// what the system said its size is, for a device whose end cannot be
    /// found by seeking (a raw disk of macOS).
    pub fn new(mut file: File, block: usize, said: Option<u64>) -> std::io::Result<Disk> {
        let mut len = file.seek(SeekFrom::End(0))?;
        if len == 0 {
            len = said.unwrap_or(0);
        }
        let raw = kind_of(&file.metadata()?) == Kind::Char;
        Ok(Disk { file, block, blocks: len / block as u64, writes: 0, stop_after: None, raw })
    }

    /// Blocks on the disk.
    pub fn blocks(&self) -> u64 {
        self.blocks
    }

    /// Bytes on the disk.
    pub fn bytes(&self) -> u64 {
        self.blocks * self.block as u64
    }

    fn zero(&mut self, first: u64, count: u64) -> Result<(), Fault> {
        let chunk = (MIB / self.block as u64).max(1);
        let zeros = vec![0u8; chunk as usize * self.block];
        let mut at = first;
        let end = first + count;
        while at < end {
            let take = chunk.min(end - at);
            self.write(at, &zeros[..take as usize * self.block])?;
            at += take;
        }
        Ok(())
    }
}

impl Device for Disk {
    fn block_bytes(&self) -> usize {
        self.block
    }
    fn blocks(&self) -> u64 {
        self.blocks
    }
    fn read(&mut self, block: u64, into: &mut [u8]) -> Result<(), Fault> {
        if into.len() % self.block != 0 || block + (into.len() / self.block) as u64 > self.blocks {
            return Err(Fault);
        }
        self.file.seek(SeekFrom::Start(block * self.block as u64)).map_err(|_| Fault)?;
        self.file.read_exact(into).map_err(|_| Fault)
    }
    fn write(&mut self, block: u64, from: &[u8]) -> Result<(), Fault> {
        if from.len() % self.block != 0 || block + (from.len() / self.block) as u64 > self.blocks {
            return Err(Fault);
        }
        if self.stop_after.is_some_and(|n| self.writes >= n) {
            return Err(Fault);
        }
        self.writes += 1;
        self.file.seek(SeekFrom::Start(block * self.block as u64)).map_err(|_| Fault)?;
        self.file.write_all(from).map_err(|_| Fault)
    }
    fn flush(&mut self) -> Result<(), Fault> {
        match self.file.sync_all() {
            Ok(()) => Ok(()),
            // Only "this call is not taken" of a raw disk passes (`flush_not_taken`); the
            // stick's own cache is not flushed then, which the program says.
            Err(e) if crate::device::flush_not_taken(self.raw, &e) => Ok(()),
            Err(_) => Err(Fault),
        }
    }
}

/// A range of a disk, as a device of its own.
struct Part<'a> {
    disk: &'a mut Disk,
    start: u64,
    blocks: u64,
}

impl Device for Part<'_> {
    fn block_bytes(&self) -> usize {
        self.disk.block
    }
    fn blocks(&self) -> u64 {
        self.blocks
    }
    fn read(&mut self, block: u64, into: &mut [u8]) -> Result<(), Fault> {
        if into.len() % self.disk.block != 0 || block + (into.len() / self.disk.block) as u64 > self.blocks {
            return Err(Fault);
        }
        self.disk.read(self.start + block, into)
    }
    fn write(&mut self, _: u64, _: &[u8]) -> Result<(), Fault> {
        Err(Fault)
    }
    fn flush(&mut self) -> Result<(), Fault> {
        Ok(())
    }
}

// ---- what is on it -------------------------------------------------------

/// What a disk holds, in words, and what that means for the tool.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Contents {
    /// One line for each thing found, for the person to read.
    pub lines: Vec<String>,
    /// An EFI system partition, an `EFI` folder or `NACRE.CFG` at the top of
    /// a volume: something a computer boots from.
    pub efi: bool,
    /// What could not be looked at, if anything.
    pub unreadable: Option<String>,
}

/// The size as a person reads it.
pub fn size_text(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
    } else {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    }
}

fn blank(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim_end().to_string()
}

fn le32(bytes: &[u8]) -> u64 {
    u64::from(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// A volume of FAT boot-sector shape: what a FAT volume, and a FAT16 or
/// FAT12 one the tool cannot look into, start with.
fn is_fat_boot(sector: &[u8]) -> bool {
    sector.len() >= 512
        && sector[510] == 0x55
        && sector[511] == 0xAA
        && (&sector[82..90] == b"FAT32   " || &sector[54..62] == b"FAT16   " || &sector[54..62] == b"FAT12   ")
}

/// Looks into the volume at `start`, if it is a FAT one: its label, and
/// whether its top holds an `EFI` folder or `NACRE.CFG`.
/// Text from a stick with what would rewrite a line of the terminal taken out.
fn plain(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { '?' } else { c }).collect()
}

/// `must`: it is a partition of a FAT type, so it has to look like one.
fn look_fat(disk: &mut Disk, start: u64, blocks: u64, must: bool, out: &mut Contents) {
    let mut first = vec![0; disk.block];
    if start >= disk.blocks || disk.read(start, &mut first).is_err() {
        out.unreadable.get_or_insert_with(|| format!("block {start} does not read"));
        return;
    }
    if &first[3..11] == b"NTFS    " || &first[3..11] == b"EXFAT   " || &first[3..11] == b"-FVE-FS-" {
        out.lines.push("    a volume of another kind (NTFS, exFAT or BitLocker)".into());
        return;
    }
    if !is_fat_boot(&first) {
        if must {
            out.unreadable.get_or_insert_with(|| format!("the FAT partition at block {start} has no FAT boot sector"));
        }
        return;
    }
    match Volume::open(Part { disk, start, blocks }) {
        Ok(mut volume) => {
            let label = match volume.label() {
                Ok(label) => label.map(|l| plain(&blank(&l))).unwrap_or_default(),
                Err(e) => {
                    out.unreadable.get_or_insert_with(|| format!("the label of the volume at block {start} does not read ({e})"));
                    return;
                }
            };
            let names = match volume.root_names() {
                Ok(names) => names,
                Err(e) => {
                    out.unreadable.get_or_insert_with(|| format!("the top of the volume at block {start} does not read ({e})"));
                    return;
                }
            };
            let boot = names.iter().any(|n| n == b"EFI        " || n == b"NACRE   CFG");
            out.lines.push(format!(
                "    a FAT32 volume, label \"{label}\", {} names at its top{}",
                names.len(),
                if boot { ", among them an EFI folder or NACRE.CFG" } else { "" }
            ));
            out.efi |= boot;
        }
        Err(nacre_fat::Error::ExFat | nacre_fat::Error::Ntfs | nacre_fat::Error::BitLocker) => {
            out.lines.push("    a volume of another kind (NTFS, exFAT or BitLocker)".into());
        }
        Err(e) => {
            out.unreadable.get_or_insert_with(|| format!("a FAT volume at block {start} does not read ({e})"));
        }
    }
}

/// Looks at what `disk` holds: its partition table, and into each FAT
/// volume. Reads a few blocks and the tops of the volumes, and writes nothing.
pub fn inspect(disk: &mut Disk) -> Contents {
    let mut out = Contents::default();
    let block = disk.block;
    let (mut b0, mut b1) = (vec![0; block], vec![0; block]);
    if disk.blocks < 2 || disk.read(0, &mut b0).is_err() || disk.read(1, &mut b1).is_err() {
        out.unreadable = Some("its first blocks do not read".into());
        return out;
    }
    if b0.iter().chain(b1.iter()).all(|&b| b == 0) {
        out.lines.push("nothing (zeros where a table would be)".into());
        return out;
    }
    if &b1[..8] == b"EFI PART" {
        let blocks = disk.blocks;
        let read = nacre_gpt::partitions_from(blocks, block, &mut |at, into| {
            disk.read(at, into).map_err(|_| nacre_gpt::Error::Read)
        });
        match read {
            Err(e) => out.unreadable = Some(format!("its GPT does not read ({e:?})")),
            Ok(parts) => {
                for (n, p) in parts.iter().enumerate() {
                    let count = p.blocks().unwrap_or(0);
                    out.lines.push(format!(
                        "GPT partition {}: \"{}\", {}",
                        n + 1,
                        plain(&p.name),
                        size_text(count * block as u64)
                    ));
                    if p.type_guid == ESP {
                        out.lines.push("    an EFI system partition".into());
                        out.efi = true;
                    } else if p.type_guid == PEARL_TYPE {
                        out.lines.push("    a Pearl partition".into());
                    } else {
                        look_fat(disk, p.start, count, false, &mut out);
                    }
                }
            }
        }
    } else if b0[510] == 0x55 && b0[511] == 0xAA {
        if is_fat_boot(&b0) {
            out.lines.push("a FAT volume over the whole disk".into());
            let blocks = disk.blocks;
            look_fat(disk, 0, blocks, true, &mut out);
        } else {
            for n in 0..4 {
                let entry = &b0[446 + 16 * n..446 + 16 * n + 16];
                let kind = entry[4];
                if kind == 0 {
                    continue;
                }
                let (start, count) = (le32(&entry[8..12]), le32(&entry[12..16]));
                out.lines.push(format!(
                    "MBR partition {}: type {kind:#04x}, {}",
                    n + 1,
                    size_text(count * 512)
                ));
                // The start and length are in 512-byte units.
                let (first, blocks) = (start * 512 / block as u64, count * 512 / block as u64);
                match kind {
                    0xEF => {
                        out.lines.push("    an EFI system partition".into());
                        out.efi = true;
                    }
                    0xEE => out.unreadable = Some("a protective MBR with no GPT header".into()),
                    0x05 | 0x0F | 0x85 => {
                        out.unreadable = Some("an extended partition, whose contents are not looked at".into())
                    }
                    0x01 | 0x04 | 0x06 | 0x0B | 0x0C | 0x0E => look_fat(disk, first, blocks, true, &mut out),
                    _ => {}
                }
            }
        }
    } else {
        out.lines.push("data that is neither a partition table nor a volume".into());
    }
    out
}

// ---- what is checked, and what is asked -----------------------------------

/// What is known of the target before anything is written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Facts {
    /// Its name as the typed line says it: `sdb`, or the image file's name.
    pub name: String,
    /// A device, not an image file.
    pub device: bool,
    /// An image file that was there before. (A device always is.)
    pub exists: bool,
    /// Bytes on it.
    pub bytes: u64,
    /// Known removable, or known not, or not known.
    pub removable: Option<bool>,
    /// Known attached by USB, or known not, or not known.
    pub usb: Option<bool>,
    /// Known to have nothing mounted, or to have, or not known.
    pub mounted: Option<bool>,
    /// What the system calls the disk (vendor and model), if it says: what tells the person which of their disks it is.
    pub model: Option<String>,
    /// What it holds.
    pub contents: Contents,
}

/// The most a disk may be that this program makes a stick of: a stick is a few GiB to a few tens; a disk of a terabyte is somebody's drive.
pub const DEVICE_MOST: u64 = 256 << 30;

/// The refusals that need only the facts. Nothing overrides one but
/// `overwrite`, which is only for an image file of our own making.
pub fn refuse(facts: &Facts, overwrite: bool) -> Result<(), Refusal> {
    if facts.device {
        if facts.bytes > DEVICE_MOST {
            return Err(Refusal::TooLarge(facts.bytes));
        }
        if facts.removable != Some(true) || facts.usb != Some(true) {
            return Err(Refusal::NotRemovable);
        }
        if facts.mounted != Some(false) {
            return Err(Refusal::Mounted);
        }
    } else if facts.exists && !overwrite {
        return Err(Refusal::Exists);
    }
    if let Some(why) = &facts.contents.unreadable {
        return Err(Refusal::Unreadable(why.clone()));
    }
    if facts.contents.efi {
        return Err(Refusal::HasEfi(facts.contents.lines.clone()));
    }
    Ok(())
}

/// Whether a line has to be typed: always for a device, and for an image file
/// that is being written over.
pub fn must_confirm(facts: &Facts) -> bool {
    facts.device || facts.exists
}

/// The line to type: the name, the size as shown, and ERASE.
pub fn typed_line(facts: &Facts) -> String {
    format!("{} {} ERASE", facts.name, size_text(facts.bytes))
}

/// What the person is shown before they type.
pub fn question(facts: &Facts, plan: &Plan) -> String {
    let mut text = format!(
        "{}: {} ({} bytes), {}{}.\nIt holds:\n",
        facts.name,
        size_text(facts.bytes),
        facts.bytes,
        if facts.device { "a removable disk attached by USB" } else { "an image file" },
        facts.model.as_ref().map(|m| format!(", called \"{m}\" by the system")).unwrap_or_default()
    );
    for line in &facts.contents.lines {
        text.push_str(&format!("  {line}\n"));
    }
    if facts.contents.lines.iter().any(|line| line.to_lowercase().contains("pearl")) {
        text.push_str("It already holds a Pearl partition: that may be somebody's files, and they will be lost.\n");
    }
    text.push_str(&format!(
        "Everything on it will be erased. It will become: a boot partition of {} and a Pearl partition of {}.\n\
         To go on, type exactly:  {}\n> ",
        size_text(plan.esp.1 * plan.block as u64),
        size_text(plan.pearl.1 * plan.block as u64),
        typed_line(facts)
    ));
    text
}

// ---- the layout -----------------------------------------------------------

/// Where the two partitions go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    /// Bytes in a block of the disk.
    pub block: usize,
    /// Blocks on the disk.
    pub total: u64,
    /// The boot partition: first block and blocks.
    pub esp: (u64, u64),
    /// The Pearl partition: first block and blocks.
    pub pearl: (u64, u64),
}

/// The layout for a disk of `total` blocks: both partitions start on a
/// mebibyte. The boot partition is `esp_mib` (by default 64, or the least a
/// FAT32 volume of this block size can be); the Pearl partition is `pearl_mib`
/// (by default what is left, up to 16 GiB).
pub fn plan(total: u64, block: usize, esp_mib: Option<u64>, pearl_mib: Option<u64>) -> Result<Plan, Refusal> {
    if block != 512 && block != 4096 {
        return Err(Refusal::Block);
    }
    let (first, last) = nacre_gpt::usable(total, block).map_err(|_| Refusal::TooSmall)?;
    let per = MIB / block as u64;
    let least = (least_sectors(block) * block as u64).div_ceil(MIB) + 1;
    let esp_mib = match esp_mib {
        Some(n) if n < least => return Err(Refusal::EspTooSmall(least)),
        Some(n) => n,
        None => ESP_DEFAULT_MIB.max(least),
    };
    if esp_mib.checked_mul(per).is_none_or(|blocks| blocks > 1 << 20) {
        return Err(Refusal::EspTooLarge((1 << 20) / per));
    }
    let esp_start = first.div_ceil(per) * per;
    let esp_blocks = esp_mib * per;
    let pearl_start = esp_start + esp_blocks;
    if pearl_start > last {
        return Err(Refusal::TooSmall);
    }
    let room = (last + 1 - pearl_start) / per;
    let pearl_mib = match pearl_mib {
        Some(n) if n == 0 || n > room => return Err(Refusal::PearlTooSmall),
        Some(n) => n,
        None => room.min(PEARL_DEFAULT_MIB),
    };
    if pearl_mib == 0 {
        return Err(Refusal::PearlTooSmall);
    }
    Ok(Plan { block, total, esp: (esp_start, esp_blocks), pearl: (pearl_start, pearl_mib * per) })
}

/// The table's writes in the order they are made: the entry arrays, then the
/// backup header, then the primary header, and the protective MBR last. A
/// disk is a GPT disk to a computer only when the MBR and the primary header
/// are both there.
pub fn order(total: u64, mut writes: Vec<(u64, Vec<u8>)>) -> Vec<(u64, Vec<u8>)> {
    writes.sort_by_key(|(at, _)| match *at {
        0 => 4,
        1 => 3,
        at if at == total - 1 => 2,
        _ => 1,
    });
    writes
}

// ---- probes of the system --------------------------------------------------

/// What the operating system says of a disk. What it did not say clearly is
/// `None`, and every decision takes `None` as no.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Probe {
    /// A removable disk.
    pub removable: Option<bool>,
    /// Attached by USB (and, on macOS, external).
    pub usb: Option<bool>,
    /// Anything of it mounted or in use.
    pub mounted: Option<bool>,
    /// The disk's logical block size.
    pub block: Option<usize>,
    /// Its size, where seeking to its end does not tell it (macOS).
    pub bytes: Option<u64>,
}

/// What a path is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// An ordinary file.
    File,
    /// A block device.
    Block,
    /// A character device (a raw disk of macOS).
    Char,
    /// Anything else.
    Other,
}

/// Whether a target of this kind may be made, given whether `--device` was
/// said. What a path is decides, never the option: a device without the
/// option is refused, and so is anything that is neither a device nor an
/// ordinary file. A disk is a block device on Linux and a character device
/// (`/dev/rdiskN`) on macOS.
pub fn kind_allowed(kind: Kind, device_option: bool) -> Result<(), Refusal> {
    match (device_option, kind) {
        (false, Kind::File) => Ok(()),
        (false, Kind::Block | Kind::Char) => Err(Refusal::IsADevice),
        (false, Kind::Other) => Err(Refusal::NotAFile),
        (true, Kind::Block) if cfg!(target_os = "linux") => Ok(()),
        (true, Kind::Char) if cfg!(target_os = "macos") => Ok(()),
        (true, _) => Err(Refusal::NotADevice),
    }
}

#[cfg(unix)]
fn kind_of(meta: &std::fs::Metadata) -> Kind {
    use std::os::unix::fs::FileTypeExt;
    let t = meta.file_type();
    if t.is_file() {
        Kind::File
    } else if t.is_block_device() {
        Kind::Block
    } else if t.is_char_device() {
        Kind::Char
    } else {
        Kind::Other
    }
}

#[cfg(not(unix))]
fn kind_of(meta: &std::fs::Metadata) -> Kind {
    if meta.is_file() { Kind::File } else { Kind::Other }
}

fn is_part_of(name: &str, device: &str) -> bool {
    let Some(rest) = device.strip_prefix(name) else { return false };
    if rest.is_empty() {
        return true;
    }
    // A name that ends in a digit (`nvme0n1`, `disk4`) has its partitions after a
    // `p` or `s`; `sdb` has them as digits.
    let digits = if name.ends_with(|c: char| c.is_ascii_digit()) {
        rest.strip_prefix('p').or_else(|| rest.strip_prefix('s'))
    } else {
        Some(rest)
    };
    digits.is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
}

fn mounted_in(device: &str, table: &str) -> bool {
    table.lines().filter_map(|line| line.split_whitespace().next()).any(|source| is_part_of(device, source))
}

/// Linux: `name` is `sdb`; `removable` is `/sys/block/sdb/removable`,
/// `block` is `/sys/block/sdb/queue/logical_block_size`, `mounts` is
/// `/proc/mounts`, and `device_path` is where `/sys/block/sdb/device` leads:
/// a disk on USB has a `usbN` folder on the way. Each is `None` if it could
/// not be read.
pub fn linux_probe(
    name: &str,
    removable: Option<&str>,
    block: Option<&str>,
    mounts: Option<&str>,
    device_path: Option<&str>,
) -> Probe {
    let dev = format!("/dev/{name}");
    Probe {
        removable: removable.map(|text| text.trim() == "1"),
        usb: device_path.map(|path| {
            path.split('/').any(|part| part.strip_prefix("usb").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())))
        }),
        mounted: mounts.map(|table| mounted_in(&dev, table)),
        block: block.and_then(|text| text.trim().parse().ok()),
        bytes: None,
    }
}

/// The byte count in `(32015679488 Bytes)`.
fn parse_bytes(text: &str) -> Option<u64> {
    text.split('(').find_map(|part| part.trim_end().strip_suffix(" Bytes)").and_then(|n| n.trim().parse().ok()))
}

/// macOS: `name` is `disk4` (for `/dev/rdisk4` too); `info` is the text of
/// `diskutil info /dev/disk4`, `list` of `diskutil list /dev/disk4`, `mount`
/// the output of `mount`; each is `None` if the program did not run and
/// succeed. A disk with an APFS container is not told apart from one in use:
/// the volumes of a container are mounted from a disk of their own.
pub fn macos_probe(name: &str, info: Option<&str>, list: Option<&str>, mount: Option<&str>) -> Probe {
    let value = |key: &str| {
        info.and_then(|text| text.lines().find_map(|line| line.trim().strip_prefix(key)).map(|rest| rest.trim().to_string()))
    };
    let flag = |key: &str, yes: &str| value(key).map(|v| v == yes);
    let all = |parts: [Option<bool>; 3]| {
        if parts.contains(&Some(false)) {
            Some(false)
        } else if parts.contains(&None) {
            None
        } else {
            Some(true)
        }
    };
    let whole = flag("Whole:", "Yes");
    let external = flag("Device Location:", "External");
    let usb = flag("Protocol:", "USB");
    let removable = flag("Removable Media:", "Removable");
    let dev = format!("/dev/{name}");
    let apfs = list.map(|text| text.contains("APFS"));
    let mounted = match (apfs, mount) {
        (Some(false), Some(table)) => Some(mounted_in(&dev, table)),
        _ => None,
    };
    Probe {
        removable: all([whole, external, removable]),
        usb: all([whole, external, usb]),
        mounted,
        block: value("Device Block Size:").and_then(|v| v.split_whitespace().next().and_then(|n| n.parse().ok())),
        bytes: value("Disk Size:").or_else(|| value("Total Size:")).and_then(|v| parse_bytes(&v)),
    }
}

/// Where the Pearl partition is in a disk image (or the file of a whole disk): its first byte and its length, if the file begins with a GPT (512 or
/// 4096-byte blocks) that has a partition of the Pearl type. What the read commands of `nacre-fs` use, so that a copy of a stick (`dd`) is looked at as it is.
#[cfg(unix)]
pub fn pearl_partition(file: &File) -> Option<(u64, u64)> {
    use std::os::unix::fs::FileExt;
    let len = file.metadata().ok()?.len();
    for block in [512usize, 4096] {
        let mut signature = [0u8; 8];
        if file.read_exact_at(&mut signature, block as u64).is_err() || &signature != b"EFI PART" {
            continue;
        }
        let parts = nacre_gpt::partitions_from(len / block as u64, block, &mut |lba, into| {
            file.read_exact_at(into, lba.checked_mul(block as u64).ok_or(nacre_gpt::Error::Read)?).map_err(|_| nacre_gpt::Error::Read)
        })
        .ok()?;
        let found = parts.iter().find(|p| p.type_guid == PEARL_TYPE)?;
        return Some((found.start.checked_mul(block as u64)?, found.blocks()?.checked_mul(block as u64)?));
    }
    None
}

#[cfg(not(unix))]
pub fn pearl_partition(_: &File) -> Option<(u64, u64)> {
    None
}

/// What a program printed, if it ran and succeeded.
#[cfg(target_os = "macos")]
fn output(program: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(program).args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).to_string())
}

/// Asks the system about the device at `path` (already made canonical).
#[allow(unused_variables)]
fn probe_system(path: &Path) -> Probe {
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    #[cfg(target_os = "linux")]
    {
        let sys = |file: &str| std::fs::read_to_string(format!("/sys/block/{name}/{file}")).ok();
        let mounts = std::fs::read_to_string("/proc/mounts").ok();
        let device = std::fs::canonicalize(format!("/sys/block/{name}/device")).ok().map(|p| p.to_string_lossy().to_string());
        return linux_probe(&name, sys("removable").as_deref(), sys("queue/logical_block_size").as_deref(), mounts.as_deref(), device.as_deref());
    }
    #[cfg(target_os = "macos")]
    {
        let name = name.strip_prefix('r').unwrap_or(&name).to_string();
        let dev = format!("/dev/{name}");
        return macos_probe(
            &name,
            output("diskutil", &["info", &dev]).as_deref(),
            output("diskutil", &["list", &dev]).as_deref(),
            output("mount", &[]).as_deref(),
        );
    }
    #[allow(unreachable_code)]
    Probe::default()
}

/// What the system calls the disk at `path` (vendor and model), for the question; `None` if it does not say.
#[allow(unused_variables)]
fn model_system(path: &Path) -> Option<String> {
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    #[cfg(target_os = "linux")]
    {
        let sys = |file: &str| std::fs::read_to_string(format!("/sys/block/{name}/device/{file}")).ok().map(|t| t.trim().to_string());
        let text = [sys("vendor"), sys("model")].into_iter().flatten().filter(|t| !t.is_empty()).collect::<Vec<_>>().join(" ");
        return (!text.is_empty()).then_some(plain(&text));
    }
    #[cfg(target_os = "macos")]
    {
        let name = name.strip_prefix('r').unwrap_or(&name).to_string();
        let info = output("diskutil", &["info", &format!("/dev/{name}")])?;
        let value = info.lines().find_map(|line| line.trim().strip_prefix("Device / Media Name:")).map(|v| v.trim().to_string())?;
        return (!value.is_empty()).then_some(plain(&value));
    }
    #[allow(unreachable_code)]
    None
}

/// What the system says of the disk at `path` (a canonical path: `/dev/sdb`,
/// `/dev/disk4` or `/dev/rdisk4`).
pub fn probe_device(path: &Path) -> Probe {
    probe_system(path)
}

/// Opens the device, once and exclusively: on Linux `O_EXCL`, which a block
/// device refuses when anything of it is mounted or in use; on macOS
/// `O_EXLOCK`, on the raw device. Elsewhere devices are not made.
fn open_device(path: &Path) -> std::io::Result<File> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(target_os = "linux")]
        const EXCLUSIVE: i32 = 0o200;
        #[cfg(target_os = "macos")]
        const EXCLUSIVE: i32 = 0x20;
        std::fs::OpenOptions::new().read(true).write(true).custom_flags(EXCLUSIVE).open(path)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = path;
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "devices are made on Linux and macOS only"))
    }
}

/// Makes what the handle will read come from the disk and not from the
/// system's cache: on Linux the device's cached pages are dropped
/// (`blockdev --flushbufs`); a raw disk of macOS has no cache.
fn drop_cache(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        return match std::process::Command::new("blockdev").arg("--flushbufs").arg(path).status() {
            Ok(status) if status.success() => Ok(()),
            _ => Err("`blockdev --flushbufs` did not run and succeed".to_string()),
        };
    }
    #[allow(unreachable_code)]
    {
        let _ = path;
        Ok(())
    }
}

// ---- making ---------------------------------------------------------------

/// What to make, and from what.
pub struct Options {
    /// The image file or the device.
    pub target: PathBuf,
    /// The target is a device.
    pub device: bool,
    /// What the probe says of it. Ignored for an image file.
    pub probe: Probe,
    /// What the system calls the disk (for the question only).
    pub model: Option<String>,
    /// An existing image file may be written over.
    pub overwrite: bool,
    /// The size of an image file that does not exist yet.
    pub size_mib: Option<u64>,
    /// The boot partition, in MiB.
    pub esp_mib: Option<u64>,
    /// The Pearl partition, in MiB.
    pub pearl_mib: Option<u64>,
    /// The block size of an image file, 512 or 4096. A device's is its own.
    pub block: usize,
    /// The boot file, `EFI/BOOT/BOOTX64.EFI`.
    pub boot: Vec<u8>,
    /// `NACRE.CFG`, if the stick is to have one.
    pub config: Option<Vec<u8>>,
    /// The Pearl volume's name.
    pub name: String,
    /// Whether the pool keeps history: off, the retention tiers are all zero.
    pub history: bool,
    /// A folder of the host that is put into the pool, in one transaction.
    pub tree: Option<PathBuf>,
    /// For tests: after this many writes to the disk every write fails, as a
    /// stick pulled out does.
    pub stop_after: Option<usize>,
    /// Asks the system about the device again, after the line is typed.
    pub reprobe: Option<fn(&Path) -> Probe>,
    /// The line is typed at a terminal. A device is refused when it is not.
    pub terminal: bool,
}

impl Options {
    /// An image file, 512-byte blocks, history on, nothing else said.
    pub fn new(target: PathBuf, boot: Vec<u8>) -> Self {
        Options {
            target,
            device: false,
            probe: Probe::default(),
            model: None,
            overwrite: false,
            size_mib: None,
            esp_mib: None,
            pearl_mib: None,
            block: 512,
            boot,
            config: None,
            name: "pearl".into(),
            history: true,
            tree: None,
            stop_after: None,
            reprobe: None,
            terminal: true,
        }
    }
}

/// What was made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Done {
    /// The layout.
    pub plan: Plan,
    /// Writes to the disk it took.
    pub writes: usize,
    /// Files put into the pool from `tree`.
    pub files: usize,
    /// The pool's identifier.
    pub pool: [u8; 16],
}

fn random16(salt: &[u8]) -> [u8; 16] {
    use std::hash::{BuildHasher, Hasher};
    let state = std::collections::hash_map::RandomState::new();
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let mut out = [0u8; 16];
    for (n, chunk) in out.chunks_mut(8).enumerate() {
        let mut hasher = state.build_hasher();
        hasher.write(salt);
        hasher.write_u64(n as u64);
        hasher.write_u128(nanos);
        hasher.write_u32(std::process::id());
        chunk.copy_from_slice(&hasher.finish().to_le_bytes());
    }
    out
}

fn guid() -> [u8; 16] {
    let mut bytes = random16(b"guid");
    bytes[7] = bytes[7] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    bytes
}

fn stamp() -> Stamp {
    let wall = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    Stamp { boot: [0; 16], monotonic: 0, wall: Some(wall) }
}

fn failed<T>(what: &str, result: Result<T, Fault>) -> Result<T, MakeError> {
    result.map_err(|_| MakeError::Failed(format!("{what}: the device did not take the write")))
}

/// Writes `bytes` at block `first`, a mebibyte at a time.
fn write_all(disk: &mut Disk, first: u64, bytes: &[u8]) -> Result<(), Fault> {
    let chunk = (MIB as usize / disk.block).max(1) * disk.block;
    for (n, part) in bytes.chunks(chunk).enumerate() {
        disk.write(first + (n * chunk / disk.block) as u64, part)?;
    }
    Ok(())
}

/// Whether `bytes` is what the disk holds from block `first` on.
fn same(disk: &mut Disk, first: u64, bytes: &[u8]) -> Result<bool, Fault> {
    let chunk = (MIB as usize / disk.block).max(1) * disk.block;
    let mut read = vec![0; chunk];
    for (n, part) in bytes.chunks(chunk).enumerate() {
        let into = &mut read[..part.len()];
        disk.read(first + (n * chunk / disk.block) as u64, into)?;
        if into != part {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The folders and files of a folder of the host, parents first, as paths
/// with `/`; an error for anything that is neither, or not UTF-8.
pub fn tree_entries(folder: &Path) -> Result<Vec<(String, bool, PathBuf)>, String> {
fn walk(base: &Path, relative: &str, out: &mut Vec<(String, bool, PathBuf)>) -> Result<(), String> {
    let mut entries: Vec<_> = std::fs::read_dir(base)
        .map_err(|e| format!("{}: {e}", base.display()))?
        .collect::<Result<_, _>>()
        .map_err(|e| format!("{}: {e}", base.display()))?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().into_string().map_err(|n| format!("{n:?}: not a name in UTF-8"))?;
        let path = if relative.is_empty() { name.clone() } else { format!("{relative}/{name}") };
        let kind = entry.file_type().map_err(|e| format!("{path}: {e}"))?;
        if kind.is_dir() {
            out.push((path.clone(), true, entry.path()));
            walk(&entry.path(), &path, out)?;
        } else if kind.is_file() {
            out.push((path, false, entry.path()));
        } else {
            return Err(format!("{path}: neither a folder nor a plain file"));
        }
    }
    Ok(())
}
    let mut entries = Vec::new();
    walk(folder, "", &mut entries)?;
    Ok(entries)
}

/// Copies a folder of the host into the pool in one transaction; how many
/// files. Nothing but folders and plain files is taken.
pub fn put_tree(fs: &mut Fs<FileDevice>, folder: &Path) -> Result<usize, String> {
    let entries = tree_entries(folder)?;
    let mut txn = fs.begin();
    let mut files = 0;
    for (path, is_dir, host) in &entries {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path.as_str()));
        let mut at = fs.root();
        for part in parent.split('/').filter(|p| !p.is_empty()) {
            at = fs.lookup(Some(&mut txn), &at, part).map_err(|e| format!("{path}: {e}"))?;
        }
        if *is_dir {
            fs.create_dir(&mut txn, &at, name).map_err(|e| format!("{path}: {e}"))?;
        } else {
            let bytes = std::fs::read(host).map_err(|e| format!("{path}: {e}"))?;
            let file = fs.create_file(&mut txn, &at, name).map_err(|e| format!("{path}: {e}"))?;
            for (n, part) in bytes.chunks(MIB as usize).enumerate() {
                fs.write(&mut txn, &file, n as u64 * MIB, part).map_err(|e| format!("{path}: {e}"))?;
            }
            files += 1;
        }
    }
    fs.commit(txn, Durability::Durable).map_err(|e| format!("the commit: {e}"))?;
    Ok(files)
}

/// Makes the stick. `ask` is given the question and gives back the line typed;
/// it is not called when nothing on the target would be lost.
pub fn make(o: &Options, ask: &mut dyn FnMut(&str) -> String) -> Result<Done, MakeError> {
    if o.device {
        if !cfg!(any(target_os = "linux", target_os = "macos")) {
            return Err(Refusal::NoDevices.into());
        }
        if !o.terminal {
            return Err(Refusal::NotATerminal.into());
        }
    } else if o.block != 512 && o.block != 4096 {
        return Err(Refusal::Block.into());
    }
    // What the path is decides, and never the option: looked at before it is
    // opened (which would block on a pipe), and again on what was opened.
    let existed = match std::fs::metadata(&o.target) {
        Ok(meta) => {
            kind_allowed(kind_of(&meta), o.device)?;
            true
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !o.device => false,
        Err(e) => return Err(not_begun(e)),
    };
    // Open once. Everything after is through this handle.
    let file = if o.device {
        pre(open_device(&o.target))?
    } else {
        if existed && !o.overwrite {
            return Err(Refusal::Exists.into());
        }
        let size = match (existed, o.size_mib) {
            (true, _) => 0,
            (false, Some(mib)) => mib.checked_mul(MIB).ok_or(Refusal::TooSmall)?,
            (false, None) => return Err(Refusal::NeedsSize.into()),
        };
        // A new file must not exist when it is made: one that appeared since the look is not taken for new.
        let mut open = std::fs::OpenOptions::new();
        open.read(true).write(true);
        if !existed {
            open.create_new(true);
        }
        let file = pre(open.open(&o.target))?;
        if !existed {
            pre(file.set_len(size))?;
        }
        file
    };
    kind_allowed(kind_of(&pre(file.metadata())?), o.device)?;
    let block = if o.device { o.probe.block.unwrap_or(0) } else { o.block };
    if block != 512 && block != 4096 {
        let why = if o.device { Refusal::Unreadable("the block size of the disk is not known".into()) } else { Refusal::Block };
        return Err(why.into());
    }
    let said = if o.device { o.probe.bytes } else { None };
    let mut disk = pre(Disk::new(file, block, said))?;
    let name = o.target.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let facts = Facts {
        name: plain(name.strip_prefix('r').filter(|_| o.device && cfg!(target_os = "macos")).unwrap_or(&name)),
        device: o.device,
        exists: existed,
        bytes: disk.bytes(),
        removable: if o.device { o.probe.removable } else { None },
        usb: if o.device { o.probe.usb } else { None },
        mounted: if o.device { o.probe.mounted } else { None },
        model: if o.device { o.model.clone() } else { None },
        contents: inspect(&mut disk),
    };
    // An image file that this call made is not left behind when it is refused.
    let cleanup = |why: MakeError| {
        if !o.device && !existed {
            let _ = std::fs::remove_file(&o.target);
        }
        why
    };
    refuse(&facts, o.overwrite).map_err(|r| cleanup(r.into()))?;
    let plan = plan(disk.blocks, block, o.esp_mib, o.pearl_mib).map_err(|r| cleanup(r.into()))?;
    // What is wrong with the folder is found before anything is erased.
    if let Some(folder) = &o.tree {
        tree_entries(folder).map_err(|e| cleanup(Refusal::Tree(e).into()))?;
    }
    // And everything else that can be known beforehand.
    if o.name.len() > 255 {
        return Err(cleanup(Refusal::Tree("the volume's name is longer than 255 bytes".into()).into()));
    }
    if let Some(folder) = &o.tree {
        let total: u64 = tree_entries(folder)
            .map_err(|e| cleanup(Refusal::Tree(e).into()))?
            .iter()
            .filter(|(_, dir, _)| !dir)
            .map(|(_, _, host)| std::fs::metadata(host).map_or(u64::MAX, |m| m.len()))
            .fold(0u64, u64::saturating_add);
        if total > plan.pearl.1 * block as u64 / 2 {
            return Err(cleanup(Refusal::Tree("the files are more than half of the Pearl partition".into()).into()));
        }
    }
    let esp = build_esp(o, &plan).map_err(|e| cleanup(Refusal::Boot(e).into()))?;
    if o.device {
        drop_cache(&o.target).map_err(|e| cleanup(Refusal::NoTool(e).into()))?;
    }
    if must_confirm(&facts) {
        let line = ask(&question(&facts, &plan));
        if line.trim_end_matches(['\r', '\n']) != typed_line(&facts) {
            return Err(MakeError::NotConfirmed);
        }
        // Once more, through the same handle, and asking the system again:
        // what was shown is what is there.
        let now = if o.device { o.reprobe.map_or(o.probe, |probe| probe(&o.target)) } else { Probe::default() };
        let mut bytes = pre(disk.file.seek(SeekFrom::End(0)))?;
        if bytes == 0 && o.device {
            // What the system says now, not what it said before.
            bytes = now.bytes.unwrap_or(0);
        }
        let again = Facts {
            bytes: bytes / block as u64 * block as u64,
            removable: if o.device { now.removable } else { None },
            usb: if o.device { now.usb } else { None },
            mounted: if o.device { now.mounted } else { None },
            contents: inspect(&mut disk),
            ..facts.clone()
        };
        if again != facts {
            return Err(MakeError::Changed);
        }
    }
    disk.stop_after = o.stop_after;
    write_stick(o, &mut disk, plan, esp)
}

fn read_ok<T>(what: &str, result: Result<T, Fault>) -> Result<T, MakeError> {
    result.map_err(|_| MakeError::NotVerified(format!("{what} could not be read back")))
}

/// The boot volume, built in memory: the files of the stick, in the size the plan gives it.
fn build_esp(o: &Options, plan: &Plan) -> Result<Vec<u8>, String> {
    let block = plan.block;
    let (esp_start, esp_blocks) = plan.esp;
    let salt = o.target.to_string_lossy().to_string();
    let mut esp = vec![0u8; esp_blocks as usize * block];
    let mut files: Vec<(&str, &[u8])> = vec![("EFI/BOOT/BOOTX64.EFI", &o.boot[..])];
    if let Some(config) = &o.config {
        // Where the kernel reads it: `\EFI\BOOT\NACRE.CFG` (kernel/src/arch/x86_64/options.rs), beside the boot file.
        files.push(("EFI/BOOT/NACRE.CFG", &config[..]));
    }
    let params = Params {
        sector: block,
        sectors: esp_blocks,
        hidden: esp_start as u32,
        serial: u32::from_le_bytes(random16(salt.as_bytes())[..4].try_into().unwrap()),
        label: *b"NACRE      ",
    };
    format32(&params, &files, &mut |at, bytes| {
        let at = at as usize * block;
        esp.get_mut(at..at + bytes.len()).ok_or(Fault)?.copy_from_slice(bytes);
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    Ok(esp)
}

fn write_stick(o: &Options, disk: &mut Disk, plan: Plan, esp: Vec<u8>) -> Result<Done, MakeError> {
    let block = plan.block;
    let total = plan.total;
    let (esp_start, esp_blocks) = plan.esp;
    let (pearl_start, pearl_blocks) = plan.pearl;
    let bad = |what: &str| MakeError::NotVerified(format!("{what} does not read back as written"));
    // What is read back comes from the disk, not from the system's cache.
    let uncached = || if o.device { drop_cache(&o.target).map_err(MakeError::NotVerified) } else { Ok(()) };

    // 1. Old signatures: the first and last mebibyte, where an old table, its
    // backup and a boot sector are.
    let per = (CLEAR / block as u64).min(total / 2);
    failed("clearing the start", disk.zero(0, per))?;
    failed("clearing the end", disk.zero(total - per, per))?;
    failed("flush", disk.flush())?;

    // 2. The contents of the partitions.
    failed("the boot volume", write_all(disk, esp_start, &esp))?;
    let pool = random16(b"pool");
    let window = io(disk.file.try_clone())?;
    let device = FileDevice::window(window, pearl_start * block as u64, pearl_blocks * block as u64 / BLOCK as u64, false);
    let options = FormatOptions {
        pool,
        name: o.name.clone(),
        retention: if o.history { Retention::DEFAULT } else { Retention::NONE },
        stamp: stamp(),
        version: 1,
    };
    let mut fs = Fs::format(device, options).map_err(|e| MakeError::Failed(format!("the pool: {e}")))?;
    fs.set_time(stamp());
    let put = match &o.tree {
        Some(folder) => put_tree(&mut fs, folder).map_err(|e| MakeError::Failed(format!("the pool: {e}")))?,
        None => 0,
    };
    fs.checkpoint().map_err(|e| MakeError::Failed(format!("the pool: {e}")))?;
    drop(fs);
    failed("flush", disk.flush())?;

    // 3. The arrays and headers of the table, but not the protective MBR,
    // which is what makes a computer take the disk for a GPT one. Then all of
    // it is read back, past the cache.
    let parts = [
        NewPartition {
            type_guid: ESP,
            unique_guid: guid(),
            start: esp_start,
            end: esp_start + esp_blocks - 1,
            attributes: 0,
            name: "ESP",
        },
        NewPartition {
            type_guid: PEARL_TYPE,
            unique_guid: guid(),
            start: pearl_start,
            end: pearl_start + pearl_blocks - 1,
            attributes: 0,
            name: "PEARL",
        },
    ];
    let writes = nacre_gpt::table(total, block, guid(), &parts).map_err(|e| MakeError::Failed(format!("the table: {e:?}")))?;
    let (mbr, rest): (Vec<_>, Vec<_>) = order(total, writes).into_iter().partition(|(at, _)| *at == 0);
    for (at, bytes) in &rest {
        failed("the table", disk.write(*at, bytes))?;
    }
    failed("flush", disk.flush())?;
    uncached()?;
    for (at, bytes) in &rest {
        if !read_ok("the table", same(disk, *at, bytes))? {
            return Err(bad("the partition table"));
        }
    }
    if !read_ok("the boot partition", same(disk, esp_start, &esp))? {
        return Err(bad("the boot partition"));
    }
    let window = io(disk.file.try_clone())?;
    let device = FileDevice::window(window, pearl_start * block as u64, pearl_blocks * block as u64 / BLOCK as u64, true);
    let mut fs = Fs::open(device, OpenOptions { read_only: true, ..OpenOptions::default() })
        .map_err(|e| MakeError::NotVerified(format!("the pool: {e}")))?;
    let report = fs.check().map_err(|e| MakeError::NotVerified(format!("the pool: {e}")))?;
    if !report.errors.is_empty() || fs.info().pool != pool {
        return Err(bad("the pool"));
    }
    drop(fs);

    // 4. The protective MBR, last, and the disk read once more.
    for (at, bytes) in &mbr {
        failed("the protective MBR", disk.write(*at, bytes))?;
    }
    failed("flush", disk.flush())?;
    uncached()?;
    for (at, bytes) in &mbr {
        if !read_ok("the protective MBR", same(disk, *at, bytes))? {
            return Err(bad("the protective MBR"));
        }
    }
    let blocks = disk.blocks;
    let read = nacre_gpt::partitions_from(blocks, block, &mut |at, into| disk.read(at, into).map_err(|_| nacre_gpt::Error::Read))
        .map_err(|e| MakeError::NotVerified(format!("the table: {e:?}")))?;
    let placed: Vec<(u64, u64)> = read.iter().map(|p| (p.start, p.end)).collect();
    if placed != [(esp_start, esp_start + esp_blocks - 1), (pearl_start, pearl_start + pearl_blocks - 1)] {
        return Err(bad("the partition table"));
    }
    let mut volume = Volume::open(Part { disk: &mut *disk, start: esp_start, blocks: esp_blocks })
        .map_err(|e| MakeError::NotVerified(format!("the boot partition: {e}")))?;
    let boot = volume
        .read(&["EFI", "BOOT", "BOOTX64.EFI"], o.boot.len().max(1))
        .map_err(|e| MakeError::NotVerified(format!("the boot file: {e}")))?;
    if boot != o.boot {
        return Err(bad("the boot file"));
    }
    drop(volume);
    Ok(Done { plan, writes: disk.writes, files: put, pool })
}

// ---- the command ----------------------------------------------------------

/// Text for `nacre-fs` with no arguments.
pub const USAGE: &str = "\
nacre-fs mkstick <target> --boot-file BOOTX64.EFI [flags]
    Makes a stick: a GPT, a FAT32 boot partition holding EFI/BOOT/BOOTX64.EFI,
    and a Pearl partition holding a new pool. <target> is an image file, or with
    --device a removable disk, which is named, sized and listed, and erased
    only after a line is typed. A disk with an EFI system partition, an EFI
    folder or NACRE.CFG is refused, as is one that is not removable or is in use.
    --config-file FILE  put FILE on the boot partition as EFI/BOOT/NACRE.CFG (where the kernel reads it)
    --esp-mib N         size of the boot partition (default 64)
    --pearl-mib N       size of the Pearl partition (default what is left, up to 16 GiB)
    --name NAME         the volume's name (default pearl)
    --no-history        the pool keeps no history
    --pearl-dir DIR     put the files of DIR into the pool, in one transaction
    --size-mib N        the size of a new image file
    --block 512|4096    the block size of an image file
    --overwrite         an image file that exists may be made again";

/// The raw disk of a disk on macOS; the path itself elsewhere.
pub fn raw_path(path: PathBuf) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    if cfg!(target_os = "macos") && name.starts_with("disk") {
        return path.with_file_name(format!("r{name}"));
    }
    path
}

/// macOS: has the system eject the disk that was confirmed (the same disk name, with the same size, block size, removability and bus:
/// a like one exchanged in that moment would be ejected too, which is harmless), which empties its
/// cache and keeps the system from mounting the new boot volume and writing to it.
/// The disk is looked at again first: it must be what was shown.
pub fn eject(disk: &Path, confirmed: Probe) -> Result<(), String> {
    eject_by(disk, confirmed, probe_system, "diskutil")
}

/// [`eject`] with the look at the disk and the program that ejects put in, so that what happens when the disk has changed, or the
/// program fails or is not there, is tried where no real eject can be.
pub fn eject_by(disk: &Path, confirmed: Probe, look: fn(&Path) -> Probe, program: &str) -> Result<(), String> {
    let now = look(disk);
    // What it holds and whether it is mounted have changed; what the disk is has not.
    let same = (now.bytes, now.block, now.removable, now.usb) == (confirmed.bytes, confirmed.block, confirmed.removable, confirmed.usb);
    if !same || confirmed.bytes.is_none() {
        return Err("the disk is not what was confirmed any more, so nothing is ejected".to_string());
    }
    match std::process::Command::new(program).arg("eject").arg(disk).output() {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => {
            let said = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let said = if said.is_empty() { String::from_utf8_lossy(&out.stdout).trim().to_string() } else { said };
            // A program that fails without a word still says that it did.
            Err(if said.is_empty() { format!("`{program}` failed: {}", out.status) } else { said })
        }
        Err(e) => Err(format!("`{program}` did not run: {e}")),
    }
}

/// Runs `mkstick` with the arguments after the target, asking on the terminal.
pub fn command(target: &str, flags: &[String]) -> Result<bool, String> {
    let mut o = Options::new(PathBuf::from(target), Vec::new());
    let mut boot: Option<String> = None;
    let mut config: Option<String> = None;
    let mut it = flags.iter();
    let number = |text: Option<&String>, flag: &str| -> Result<u64, String> {
        text.and_then(|t| t.parse().ok()).ok_or_else(|| format!("{flag} needs a number"))
    };
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--device" => o.device = true,
            "--overwrite" => o.overwrite = true,
            "--no-history" => o.history = false,
            "--boot-file" => boot = Some(it.next().ok_or("--boot-file needs a file")?.clone()),
            "--config-file" => config = Some(it.next().ok_or("--config-file needs a file")?.clone()),
            "--esp-mib" => o.esp_mib = Some(number(it.next(), flag)?),
            "--pearl-mib" => o.pearl_mib = Some(number(it.next(), flag)?),
            "--size-mib" => o.size_mib = Some(number(it.next(), flag)?),
            "--block" => o.block = number(it.next(), flag)? as usize,
            "--name" => o.name = it.next().ok_or("--name needs a name")?.clone(),
            "--pearl-dir" => o.tree = Some(PathBuf::from(it.next().ok_or("--pearl-dir needs a folder")?)),
            other => return Err(format!("{other}: not a flag of mkstick\n\n{USAGE}")),
        }
    }
    let boot = boot.ok_or_else(|| format!("--boot-file is needed\n\n{USAGE}"))?;
    o.boot = std::fs::read(&boot).map_err(|e| format!("{boot}: {e}"))?;
    if let Some(config) = config {
        o.config = Some(std::fs::read(&config).map_err(|e| format!("{config}: {e}"))?);
    }
    if o.device {
        let canonical = std::fs::canonicalize(&o.target).map_err(|e| format!("{target}: {e}"))?;
        // Resolved once: what is probed, shown and opened is this one path. On
        // macOS the raw disk is opened (no cache, whole sectors), `/dev/rdiskN`.
        o.target = raw_path(canonical.clone());
        o.probe = probe_system(&canonical);
        o.model = model_system(&canonical);
        o.reprobe = Some(probe_system);
        o.terminal = std::io::IsTerminal::is_terminal(&std::io::stdin());
    }
    let mut ask = |text: &str| {
        print!("{text}");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        line
    };
    match make(&o, &mut ask) {
        Ok(done) => {
            let what = if o.device && cfg!(target_os = "macos") { "written and read back" } else { "finished and read back" };
            println!(
                "{target}: {what}. Boot partition {}, Pearl partition {} ({} files put in).",
                size_text(done.plan.esp.1 * done.plan.block as u64),
                size_text(done.plan.pearl.1 * done.plan.block as u64),
                done.files
            );
            if o.device && cfg!(target_os = "macos") {
                // The program cannot ask the stick to empty its own cache (that call needs `unsafe`).
                match std::fs::canonicalize(target).map_err(|e| format!("{target}: {e}")).and_then(|disk| eject(&disk, o.probe)) {
                    Ok(()) => println!("Ejected: finished, you can pull it out."),
                    Err(why) => println!(
                        "NOT ejected ({why}). Eject it before you pull it out (`diskutil eject {target}`): until then, what the stick holds in its own cache may not be on it."
                    ),
                }
            }
            Ok(true)
        }
        Err(e) => Err(format!("{target}: {e}")),
    }
}
