//! What `usbread` tells the root task about a stick that holds a Pearl
//! partition (`docs/design-pearl-sticks.md` 5): where the one partition is, in a
//! page of memory that both see. The root task copies the page once, checks the
//! copy with [`Report::check`] against what it knows of the disk, and only then
//! has a range of those blocks made. Nothing here trusts the numbers: `usbread`
//! parses a hostile stick.

/// The words of the page, in order: the magic, the first block, the blocks, the
/// disk's blocks, the bytes of a logical block. The page is zero beyond them.
pub const WORDS: usize = 5;
/// Tells a page that `usbread` wrote from one that it did not.
pub const MAGIC: u64 = 0x5045_4152_4c53_5449;
/// The first word of the page when the stick is not a Pearl stick: the root task then gives up what only a Pearl
/// partition needs. Not [`MAGIC`]: a page that is not whole is not taken for either.
pub const NOT_PEARL: u64 = 0x4e4f_5420_5045_4152;
/// The least a Pearl partition is: 1 MiB.
pub const LEAST_BYTES: u64 = 1 << 20;
/// A Pearl partition's block.
pub const BLOCK: u64 = 4096;

/// A Pearl partition as `usbread` found it, in the disk's logical blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    /// The first block.
    pub start: u64,
    /// How many blocks.
    pub blocks: u64,
    /// The disk's blocks, from the driver and not from the table.
    pub total: u64,
    /// The bytes of a logical block.
    pub logical: u64,
}

/// Why a report is not used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Not written by `usbread`.
    Magic,
    /// The block is neither 512 nor 4096 bytes.
    Logical,
    /// The disk has no blocks.
    Empty,
    /// It begins before the table's room (the first 34 blocks of 512 bytes) or its blocks are none.
    Place,
    /// It reaches past the disk, or the numbers do not fit.
    Past,
    /// Not whole 4,096-byte blocks, at a multiple of 4,096 bytes.
    Unaligned,
    /// Under [`LEAST_BYTES`].
    Small,
}

impl Report {
    /// The words of the page.
    pub fn words(&self) -> [u64; WORDS] {
        [MAGIC, self.start, self.blocks, self.total, self.logical]
    }

    /// The report in `words`, not yet checked.
    pub fn from_words(words: &[u64; WORDS]) -> Result<Report, Refused> {
        if words[0] != MAGIC {
            return Err(Refused::Magic);
        }
        Ok(Report { start: words[1], blocks: words[2], total: words[3], logical: words[4] })
    }

    /// Whether the partition is one to make a range of: inside the disk and
    /// after the table, whole 4,096-byte blocks at a multiple of 4,096 bytes,
    /// and at least [`LEAST_BYTES`].
    pub fn check(&self) -> Result<(), Refused> {
        if self.logical != 512 && self.logical != 4096 {
            return Err(Refused::Logical);
        }
        if self.total == 0 {
            return Err(Refused::Empty);
        }
        // The protective MBR, the header and the entries: 34 blocks of 512 bytes.
        let table = (34 * 512u64).div_ceil(self.logical);
        if self.blocks == 0 || self.start < table {
            return Err(Refused::Place);
        }
        match self.start.checked_add(self.blocks) {
            Some(end) if end <= self.total => {}
            _ => return Err(Refused::Past),
        }
        let (Some(from), Some(bytes)) = (self.start.checked_mul(self.logical), self.blocks.checked_mul(self.logical))
        else {
            return Err(Refused::Past);
        };
        if from % BLOCK != 0 || bytes % BLOCK != 0 {
            return Err(Refused::Unaligned);
        }
        if bytes < LEAST_BYTES {
            return Err(Refused::Small);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn good() -> Report {
        Report { start: 2048, blocks: 1 << 20, total: 1 << 22, logical: 512 }
    }

    #[test]
    fn a_good_report_passes_and_round_trips() {
        assert_eq!(good().check(), Ok(()));
        assert_eq!(Report::from_words(&good().words()), Ok(good()));
        let big = Report { start: 256, blocks: 1 << 16, total: 1 << 20, logical: 4096 };
        assert_eq!(big.check(), Ok(()));
    }

    #[test]
    fn every_way_a_report_can_be_wrong_is_refused() {
        let mut words = good().words();
        words[0] ^= 1;
        assert_eq!(Report::from_words(&words), Err(Refused::Magic));
        let of = |change: fn(&mut Report)| {
            let mut report = good();
            change(&mut report);
            report.check()
        };
        assert_eq!(of(|r| r.logical = 1024), Err(Refused::Logical));
        assert_eq!(of(|r| r.total = 0), Err(Refused::Empty));
        assert_eq!(of(|r| r.blocks = 0), Err(Refused::Place));
        assert_eq!(of(|r| r.start = 0), Err(Refused::Place));
        assert_eq!(of(|r| r.start = 33), Err(Refused::Place));
        assert_eq!(of(|r| r.start = (1 << 22) - 10), Err(Refused::Past));
        assert_eq!(of(|r| r.start = u64::MAX), Err(Refused::Past));
        assert_eq!(of(|r| r.blocks = u64::MAX), Err(Refused::Past));
        assert_eq!(of(|r| r.start = 2049), Err(Refused::Unaligned));
        assert_eq!(of(|r| r.blocks = (1 << 20) - 1), Err(Refused::Unaligned));
        assert_eq!(of(|r| r.blocks = 512), Err(Refused::Small));
        // The end is the disk's end, exactly, and one more is past it.
        assert_eq!(of(|r| r.blocks = (1 << 22) - 2048), Ok(()));
        assert_eq!(of(|r| r.blocks = (1 << 22) - 2047), Err(Refused::Past));
    }
}
