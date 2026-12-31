//! The NVMe report that the kernel `nvme-save` saves to a marked stick
//! (`docs/design-usb.md` 10.8): the text is made from the lines the kernel kept
//! of the `nvme` driver (`nvr: `) and of its own about PCI functions and the
//! IOMMU. It is the text `scripts/laptop-stick.py` reads.
//!
//! **A report that is not whole has no `report: end`**, so that no reader takes
//! it for a window: lines the kernel's ring wrote over or lost, a driver that
//! did not reach its last line or stopped on the way, and a text that did not
//! fit all say `INCOMPLETE` in its place.

use crate::{keep, left_out};

/// How a line of the driver's begins; it is not part of the report's line.
const DRIVE: &[u8] = b"nvr: ";
/// The longest line that is taken whole: as long as the kernel keeps one
/// (`LINE_MOST` of its `nvmesave.rs`). A longer one counts as bytes missing.
const LINE: usize = 1024;

/// What the root task says, as the driver's status, when it has ended the
/// driver at its time limit; the limit follows.
pub const AT_LIMIT: &str = "status: STOPPED: the NVMe driver was ended at its time limit";

/// The kernel's line for a byte it dropped or a line it cut (`nvmesave.rs`).
const LOST: &[u8] = b"nvr-lost";
/// The partition types whose partitions the report hashes whole, as their
/// `gpt:` lines name them, and the name the hash line has.
const WHOLE: [(&[u8], &str); 3] = [
    (b"c12a7328-f81f-11d2-ba4b-00a0c93ec93b", "EFI system partition"),
    (b"e3c9e316-0b5c-4db8-817d-f92df00215ae", "reserved partition"),
    (b"de94bba4-06d1-4d40-a16a-bfd50179d6ac", "recovery partition"),
];
const NACRE: &[u8] = b"48b6bc8e-8ee2-4916-8b74-dcfd944aabca";

/// Why a whole report is not one to write the drive from: bits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Wrong(pub u8);

impl Wrong {
    /// The controller was not said to be reset.
    pub const RESET: u8 = 1;
    /// A partition table's CRC was not said to be right.
    pub const TABLE: u8 = 2;
    /// A hash line the partition table calls for is not there.
    pub const HASH: u8 = 4;
    /// There is not exactly one partition of the Nacre type.
    pub const PARTITION: u8 = 8;

    /// Each thing that is wrong, with what to do about it.
    pub fn say(self) -> impl Iterator<Item = &'static str> {
        [
            (Self::RESET, "the drive's controller did not reset (power off fully and start this stick again)"),
            (Self::TABLE, "a partition table CRC is wrong (write nothing to the drive)"),
            (Self::HASH, "a hash line is missing (start this stick again)"),
            (Self::PARTITION, "there is not exactly one Nacre partition (write nothing to the drive)"),
        ]
        .into_iter()
        .filter_map(move |(bit, text)| (self.0 & bit != 0).then_some(text))
    }
}

/// What the drive's lines showed of what a writing stick is made from.
#[derive(Default)]
struct Seen {
    reset: bool,
    header: bool,
    entries: bool,
    first: bool,
    backup: bool,
    before: bool,
    after: bool,
    nacre: u32,
    /// Partitions to be hashed whole, and hashed: a bit for each number, of
    /// each of `WHOLE`.
    wanted: [u128; 3],
    hashed: [u128; 3],
}

fn number(digits: &[u8]) -> Option<(u32, &[u8])> {
    let end = digits.iter().position(|b| !b.is_ascii_digit())?;
    let number = core::str::from_utf8(&digits[..end]).ok()?.parse().ok()?;
    Some((number, &digits[end..]))
}

/// Whether `line` ends in a whole SHA-256.
fn has_hash(line: &[u8]) -> bool {
    line.len() > 66
        && line[line.len() - 66..].starts_with(b": ")
        && line[line.len() - 64..].iter().all(u8::is_ascii_hexdigit)
}

impl Seen {
    fn take(&mut self, line: &[u8]) {
        self.reset |= line.starts_with(b"controller reset: done");
        self.header |= line.starts_with(b"gpt: header at LBA 1,") && line.ends_with(b"header CRC ok");
        self.entries |= line == b"gpt: entries CRC ok";
        if let Some((partition, rest)) = line.strip_prefix(b"gpt: partition ").and_then(number) {
            let Some(kind) = rest.strip_prefix(b" type ") else {
                return;
            };
            self.nacre += u32::from(kind.starts_with(NACRE));
            if let Some(at) = WHOLE.iter().position(|(guid, _)| kind.starts_with(guid)) {
                self.wanted[at] |= 1u128.checked_shl(partition - 1).unwrap_or(0);
            }
            return;
        }
        // A recovery partition too large to read has a line that says so.
        let (name, read) = match line.strip_prefix(b"sha256 of ") {
            Some(name) if has_hash(line) => (name, true),
            _ => match line.strip_prefix(b"not read, larger than ") {
                Some(rest) => match rest.windows(2).position(|w| w == b": ") {
                    Some(at) => (&rest[at + 2..], false),
                    None => return,
                },
                None => return,
            },
        };
        self.first |= read && name.starts_with(b"LBA 0 to 33 ");
        self.backup |= read && name.starts_with(b"backup GPT,");
        self.before |= read && name.starts_with(b"blocks before the Nacre partition ");
        self.after |= read && name.starts_with(b"blocks after the Nacre partition ");
        for (at, (_, kind)) in WHOLE.iter().enumerate() {
            let partition = name.strip_prefix(kind.as_bytes()).and_then(|r| r.strip_prefix(b" (partition ")).and_then(number);
            if let Some((partition, _)) = partition
                && (read || *kind == "recovery partition")
            {
                self.hashed[at] |= 1u128.checked_shl(partition.wrapping_sub(1)).unwrap_or(0);
            }
        }
    }

    fn wrong(&self) -> Wrong {
        let hashes = self.first
            && self.backup
            && self.before
            && self.after
            && self.wanted.iter().zip(&self.hashed).all(|(&wanted, &hashed)| wanted & !hashed == 0);
        let bit = |wrong: bool, bit: u8| if wrong { bit } else { 0 };
        Wrong(
            bit(!self.reset, Wrong::RESET)
                | bit(!(self.header && self.entries), Wrong::TABLE)
                // Without one Nacre partition there is nothing beside it to hash.
                | bit(!hashes && self.nacre == 1, Wrong::HASH)
                | bit(self.nacre != 1, Wrong::PARTITION),
        )
    }
}

/// What the report says of the drive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    /// The drive was read to the end.
    Complete,
    /// It was, and the report is whole, but no stick that writes is to be made
    /// from it.
    Unusable(Wrong),
    /// The drive was not touched: the report says why, and is whole.
    NotRead,
    /// The report is not whole, and says why.
    Incomplete(&'static str),
}

/// The kernel's lines: `get(i)` is byte `i` of `len`, `None` for one that is
/// not there. `lost`: the earliest were written over.
pub struct Lines<'a> {
    /// Byte `i`.
    pub get: &'a dyn Fn(usize) -> Option<u8>,
    /// Bytes there are.
    pub len: usize,
    /// Lines before the first byte were written over.
    pub lost: bool,
}

impl Lines<'_> {
    /// Calls `each` with every whole line; whether a byte was missing.
    pub(crate) fn each(&self, mut each: impl FnMut(&[u8])) -> bool {
        let (mut line, mut used, mut missing) = ([0; LINE], 0, false);
        for i in 0..self.len {
            let byte = (self.get)(i).unwrap_or_else(|| {
                missing = true;
                b'?'
            });
            if byte == b'\n' {
                each(&line[..used]);
                used = 0;
            } else if used < LINE {
                line[used] = byte;
                used += 1;
            } else {
                missing = true;
            }
        }
        missing
    }
}

fn text(line: &[u8]) -> &str {
    core::str::from_utf8(line).unwrap_or("(not text)")
}

/// Writes the report of `revision` into `into`: the bytes taken, and what it
/// says of the drive.
pub fn nvme_report(lines: &Lines<'_>, revision: &str, into: &mut [u8]) -> (usize, Look) {
    let mut used = 0;
    let mut add = |into: &mut [u8], line: core::fmt::Arguments<'_>| used = keep(into, used, line);
    add(into, format_args!("nacre NVMe read-only report, revision {revision}"));
    let top = used;
    let mut add = |into: &mut [u8], line: core::fmt::Arguments<'_>| used = keep(into, used, line);
    add(into, format_args!(
        "read-only: Identify, queue creation and Read (LBA 0 to 33, the backup GPT, the blocks on each side of a Nacre \
         partition and its first and last 64 KiB, the recovery, EFI system and reserved partitions, and the first \
         128 MiB of the Nacre partition to time reads) only; no Write, no Flush, no other command was sent to the drive."
    ));
    add(into, format_args!("the one thing written is this file, on the USB stick that has NACRE.RPT in its root.\n"));
    add(into, format_args!("== the kernel's lines about PCI functions and the IOMMU =="));
    let missing = lines.each(|line| {
        if !line.starts_with(DRIVE) && line != LOST {
            add(into, format_args!("{}", text(line)));
        }
    });
    add(into, format_args!("\n== the drive =="));
    let (mut complete, mut untouched, mut ended, mut dropped) = (false, false, false, false);
    let mut seen = Seen::default();
    let mut at_limit = false;
    lines.each(|line| {
        dropped |= line == LOST;
        if let Some(line) = line.strip_prefix(DRIVE) {
            complete |= line == b"status: complete";
            untouched |= line.starts_with(b"status: nothing written:");
            ended |= line == b"end";
            at_limit |= line.starts_with(AT_LIMIT.as_bytes());
            seen.take(line);
            add(into, format_args!("{}", text(line)));
        }
    });
    let cut = left_out(&into[..used]);
    let look = if lines.lost || missing {
        Look::Incomplete("lines the kernel kept were written over or lost")
    } else if dropped {
        Look::Incomplete("the kernel dropped a byte or cut a line")
    } else if cut {
        Look::Incomplete("lines were more than the report holds")
    } else if at_limit {
        Look::Incomplete("the NVMe driver was ended at its time limit, before it had finished")
    } else if !ended {
        Look::Incomplete("the driver did not get to its last line")
    } else if complete && seen.wrong() != Wrong::default() {
        Look::Unusable(seen.wrong())
    } else if complete {
        Look::Complete
    } else if untouched {
        Look::NotRead
    } else {
        Look::Incomplete("the drive was not read to the end")
    };
    let mut add = |into: &mut [u8], line: core::fmt::Arguments<'_>| used = keep(into, used, line);
    match look {
        Look::Incomplete(why) => add(into, format_args!("\nINCOMPLETE: {why}; no stick is made from this report")),
        _ => add(into, format_args!("\n{}", crate::END.trim_end())),
    }
    // A person reads the beginning first: said there too, under the first line.
    // Left out, as any line is, if the report is full.
    if let Look::Incomplete(why) = look {
        let end = used;
        used = keep(into, used, format_args!("INCOMPLETE: {why}. No stick is made from this report."));
        into[top..used].rotate_right(used - end);
    }
    (used, look)
}
