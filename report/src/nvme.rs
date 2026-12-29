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
/// The longest line that is taken whole.
const LINE: usize = 256;

/// What the report says of the drive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    /// The drive was read to the end.
    Complete,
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
    fn each(&self, mut each: impl FnMut(&[u8])) -> bool {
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
    add(into, format_args!(
        "read-only: Identify, queue creation and Read (LBA 0 to 33, the backup GPT, the blocks on each side of a Nacre \
         partition and its first and last 64 KiB, the recovery, EFI system and reserved partitions, and the first \
         128 MiB of the Nacre partition to time reads) only; no Write, no Flush, no other command was sent to the drive."
    ));
    add(into, format_args!("the one thing written is this file, on the USB stick that has NACRE.RPT in its root.\n"));
    add(into, format_args!("== the kernel's lines about PCI functions and the IOMMU =="));
    let missing = lines.each(|line| {
        if !line.starts_with(DRIVE) {
            add(into, format_args!("{}", text(line)));
        }
    });
    add(into, format_args!("\n== the drive =="));
    let (mut complete, mut untouched, mut ended) = (false, false, false);
    lines.each(|line| {
        if let Some(line) = line.strip_prefix(DRIVE) {
            complete |= line == b"status: complete";
            untouched |= line.starts_with(b"status: nothing written:");
            ended |= line == b"end";
            add(into, format_args!("{}", text(line)));
        }
    });
    let cut = left_out(&into[..used]);
    let look = if lines.lost || missing {
        Look::Incomplete("lines the kernel kept were written over or lost")
    } else if cut {
        Look::Incomplete("lines were more than the report holds")
    } else if !ended {
        Look::Incomplete("the driver did not get to its last line")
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
    (used, look)
}
