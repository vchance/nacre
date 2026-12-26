//! What a kernel that looks at sticks and saves what it saw decides
//! (`docs/design-usb.md` 10.7): whether a stick is marked, which stick the
//! report goes to, how the report is put together, and the last line.

use alloc::vec;
use core::fmt::{self, Write};

use nacre_fat::{find_capped, Device, Error, Volume};

use crate::{Status, MARKER, MAX_PARTITIONS};

/// What a stick has of [`MARKER`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Marked {
    /// Read, and it has none.
    No,
    /// On a volume a report may go to, by the rules of [`crate::choose`].
    Yes(Identity),
    /// On EFI system partitions alone, which are never written.
    BootOnly,
    /// A read failed or ran out of time: it may be marked.
    Unread,
}

/// What a marked stick is known again by, after its driver was ended: its
/// size, and a digest of its first block and of the marked volume's boot
/// sector, which holds the volume's serial number. Two sticks that are copies
/// in all of these are not told apart. Only compared, never printed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    blocks: u64,
    block: usize,
    /// The first block of the marked volume.
    volume: u64,
    digest: u64,
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Identity")
    }
}

/// Whether a stick is the one an [`Identity`] was taken of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Same {
    Yes,
    Other,
    /// It could not be read, so that is not known.
    Unread,
}

impl Identity {
    fn of(disk: &mut impl Device, volume: u64) -> Option<Identity> {
        let (blocks, block) = (disk.blocks(), disk.block_bytes());
        let mut bytes = vec![0; block];
        // FNV-1a, of 64 bits.
        let mut digest = 0xcbf2_9ce4_8422_2325_u64;
        for at in [0, volume] {
            disk.read(at, &mut bytes).ok()?;
            for &byte in &bytes {
                digest = (digest ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
            }
        }
        Some(Identity { blocks, block, volume, digest })
    }

    /// Reads `disk` again, and writes nothing.
    pub fn check(&self, disk: &mut impl Device) -> Same {
        if (disk.blocks(), disk.block_bytes()) != (self.blocks, self.block) {
            return Same::Other;
        }
        match Identity::of(disk, self.volume) {
            None => Same::Unread,
            Some(now) if now == *self => Same::Yes,
            Some(_) => Same::Other,
        }
    }
}

/// Looks, and writes nothing.
pub fn marked(disk: &mut impl Device) -> Marked {
    let places = match find_capped(disk, MAX_PARTITIONS) {
        Ok(places) => places,
        Err(Error::Device) => return Marked::Unread,
        Err(_) => return Marked::No,
    };
    let mut found = Marked::No;
    for place in places {
        let marker = Volume::open_at(&mut *disk, place).and_then(|mut volume| volume.size(&[MARKER]));
        match marker {
            Err(Error::Device) => return Marked::Unread,
            Err(_) => {}
            Ok(_) if place.kind.is_efi_system() => found = Marked::BootOnly,
            Ok(_) => return Identity::of(disk, place.start).map_or(Marked::Unread, Marked::Yes),
        }
    }
    found
}

/// The marked sticks one look has seen.
#[derive(Clone, Copy, Debug, Default)]
pub struct Marks {
    sticks: u32,
    boot_only: bool,
    unread: bool,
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
    /// A stick could not be read, and it may be a second marked one.
    Unread,
}

impl Marks {
    /// Takes what [`marked`] said of one stick. `true`: the first marked one.
    pub fn take(&mut self, stick: Marked) -> bool {
        match stick {
            Marked::Yes(_) => self.sticks += 1,
            Marked::BootOnly => self.boot_only = true,
            Marked::Unread => self.unread = true,
            Marked::No => {}
        }
        matches!(stick, Marked::Yes(_)) && self.sticks == 1
    }

    /// Whether there is exactly one stick for the report.
    pub fn chosen(&self) -> Result<(), NotChosen> {
        match self.sticks {
            2.. => Err(NotChosen::Several),
            _ if self.unread => Err(NotChosen::Unread),
            1 => Ok(()),
            0 if self.boot_only => Err(NotChosen::BootOnly),
            0 => Err(NotChosen::None),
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
            NotChosen::Unread => "NOT SAVED: a stick could not be read for the mark (see above), so it is not known \
                                  that only one has NACRE.RPT: take that stick out and start again",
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

/// The report's last line.
pub const END: &str = "report: end\n";

/// Ends the text, of which `used` bytes of `into` are taken, with [`END`]:
/// [`keep`] left room for it.
pub fn end(into: &mut [u8], used: usize) -> usize {
    let used = used.min(into.len().saturating_sub(END.len()));
    let Some(last) = into.get_mut(used..used + END.len()) else {
        return used;
    };
    last.copy_from_slice(END.as_bytes());
    used + END.len()
}

/// Whether [`keep`] left a line out of `text`.
pub fn left_out(text: &[u8]) -> bool {
    text.windows(CUT.len()).any(|at| at == CUT.as_bytes())
}

/// Adds `line` to the report's text, of which `used` bytes of `into` are
/// taken: the bytes taken now. Printable ASCII only, as `usbfat` takes it. A
/// line that does not fit is left out, which is said once: room for that, and
/// for [`END`], is kept.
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
    let room = into.len().saturating_sub(CUT.len() + END.len());
    let used = used.min(into.len());
    let mut out = Plain { into: &mut into[..room.max(used)], at: used };
    let fits = writeln!(out, "{line}").is_ok();
    let at = out.at;
    // A stage that did not fit is not missed either.
    if into[used..at].starts_with(STAGE.as_bytes()) {
        return used;
    }
    if fits {
        return at;
    }
    if used <= room && !into[..used].ends_with(CUT.as_bytes()) {
        into[used..used + CUT.len()].copy_from_slice(CUT.as_bytes());
        return used + CUT.len();
    }
    used
}
