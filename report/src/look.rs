//! What a kernel that looks at sticks and saves what it saw decides
//! (`docs/design-usb.md` 10.6): whether a stick is marked, which stick the
//! report goes to, how the report is put together, and the last line.

use core::fmt::{self, Write};

use nacre_fat::{find_capped, Device, Error, Volume};

use crate::{Status, MARKER, MAX_PARTITIONS};

/// What a stick has of [`MARKER`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Marked {
    /// On no volume that could be read.
    No,
    /// On a volume a report may go to, by the rules of [`crate::choose`].
    Yes,
    /// On EFI system partitions alone, which are never written.
    BootOnly,
}

/// Looks, and writes nothing.
pub fn marked(disk: &mut impl Device) -> Marked {
    let Ok(places) = find_capped(disk, MAX_PARTITIONS) else {
        return Marked::No;
    };
    let mut found = Marked::No;
    for place in places {
        let marker = Volume::open_at(&mut *disk, place).and_then(|mut volume| volume.size(&[MARKER]));
        match marker {
            Err(Error::Device) => return found,
            Err(_) => {}
            Ok(_) if place.kind.is_efi_system() => found = Marked::BootOnly,
            Ok(_) => return Marked::Yes,
        }
    }
    found
}

/// The marked sticks one look has seen.
#[derive(Clone, Copy, Debug, Default)]
pub struct Marks {
    sticks: u32,
    boot_only: bool,
}

/// Why no stick is chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotChosen {
    /// No stick that was looked at is marked.
    None,
    /// The only marks are on EFI system partitions.
    BootOnly,
    /// More than one stick is marked: none of them is written.
    Several,
}

impl Marks {
    /// Takes what [`marked`] said of one stick. `true`: the first marked one.
    pub fn take(&mut self, stick: Marked) -> bool {
        match stick {
            Marked::Yes => self.sticks += 1,
            Marked::BootOnly => self.boot_only = true,
            Marked::No => {}
        }
        stick == Marked::Yes && self.sticks == 1
    }

    /// Whether there is exactly one stick for the report.
    pub fn chosen(&self) -> Result<(), NotChosen> {
        match self.sticks {
            1 => Ok(()),
            0 if self.boot_only => Err(NotChosen::BootOnly),
            0 => Err(NotChosen::None),
            _ => Err(NotChosen::Several),
        }
    }
}

impl NotChosen {
    /// The last line.
    pub fn say(self) -> &'static str {
        match self {
            NotChosen::None => "NOT SAVED: no marked stick was found: a report goes only to a FAT32 stick with an \
                                empty file NACRE.RPT in its root, on a controller that is looked at (see above)",
            NotChosen::BootOnly => "NOT SAVED: NACRE.RPT is only on an EFI system partition, which a computer boots \
                                    from and which is never written: use another stick",
            NotChosen::Several => "NOT SAVED: more than one stick has NACRE.RPT: leave only one of them in, and \
                                   start again",
        }
    }
}

/// How the line of a report that `usbfat` did not say is saved begins: a
/// report that may be there is not said to be missing.
pub fn not_saved(status: Status) -> &'static str {
    match status {
        Status::Unknown | Status::Broken | Status::Mismatch => "NOT CONFIRMED SAVED",
        _ => "NOT SAVED",
    }
}

/// How a line that is not kept begins: a stage of a trace.
const STAGE: &str = "stage: ";
/// What stands where lines did not fit.
pub const CUT: &str = "lines left out: the report was full\n";

/// Adds `line` to the report's text, of which `used` bytes of `into` are
/// taken: the bytes taken now. Printable ASCII only, as `usbfat` takes it. A
/// line that does not fit is left out, which is said once: room for that is
/// kept.
pub fn keep(into: &mut [u8], used: usize, line: fmt::Arguments<'_>) -> usize {
    struct Plain<'a> {
        into: &'a mut [u8],
        at: usize,
    }
    impl Write for Plain<'_> {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            for c in s.chars() {
                let out = self.into.get_mut(self.at).ok_or(fmt::Error)?;
                *out = if c == '\n' || c == '\t' || (' '..='~').contains(&c) { c as u8 } else { b'?' };
                self.at += 1;
            }
            Ok(())
        }
    }
    let room = into.len().saturating_sub(CUT.len());
    let used = used.min(into.len());
    let mut out = Plain { into: &mut into[..room.max(used)], at: used };
    let fits = writeln!(out, "{line}").is_ok();
    let at = out.at;
    if fits {
        return if into[used..at].starts_with(STAGE.as_bytes()) { used } else { at };
    }
    if used <= room && !into[..used].ends_with(CUT.as_bytes()) {
        into[used..used + CUT.len()].copy_from_slice(CUT.as_bytes());
        return used + CUT.len();
    }
    used
}
