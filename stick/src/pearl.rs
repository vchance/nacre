//! What `usbread` tells the root task about a stick that holds a Pearl
//! partition (`docs/design-pearl-sticks.md` 5): where the one partition is, in a
//! page of memory that both see. The root task copies the page once, checks the
//! copy with [`Report::check`] against what it knows of the disk, and only then
//! has a range of those blocks made. Nothing here trusts the numbers: `usbread`
//! parses a hostile stick.

/// The words of the page, in order: the magic, the first block, the blocks, the
/// disk's blocks, the bytes of a logical block, whether the table marks the partition read only (0 or 1). The page is zero beyond them.
pub const WORDS: usize = 6;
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
    /// The table marks the partition read only: nothing is written to it (`nacre_fat::Place::read_only`).
    pub read_only: bool,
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
    /// A word that is no flag.
    Flag,
    /// For a write pin: the partition reaches the table's room at the disk's end, or the table marks it read only.
    NotWritable,
}

impl Report {
    /// The words of the page.
    pub fn words(&self) -> [u64; WORDS] {
        [MAGIC, self.start, self.blocks, self.total, self.logical, u64::from(self.read_only)]
    }

    /// The report in `words`, not yet checked.
    pub fn from_words(words: &[u64; WORDS]) -> Result<Report, Refused> {
        if words[0] != MAGIC {
            return Err(Refused::Magic);
        }
        if words[5] > 1 {
            return Err(Refused::Flag);
        }
        Ok(Report { start: words[1], blocks: words[2], total: words[3], logical: words[4], read_only: words[5] == 1 })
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

    /// Whether a pin that may write can be asked for: [`Report::check`], and the table does not mark the partition read only, and it ends before
    /// the backup table at the disk's end (33 blocks of 512 bytes, bounded here from the disk's own size and not from anything `usbread` says
    /// of the table's usable blocks). What root only reads from `usbread` and trusts it for: that the entry is of type Pearl, the only one of
    /// its type, and overlaps no other (`docs/design-pearl-sticks.md` 7.1, (a) 3).
    pub fn check_writable(&self) -> Result<(), Refused> {
        self.check()?;
        let backup = (33 * 512u64).div_ceil(self.logical);
        let end = self.start.checked_add(self.blocks).ok_or(Refused::Past)?;
        if self.read_only || end > self.total.saturating_sub(backup) {
            return Err(Refused::NotWritable);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn good() -> Report {
        Report { start: 2048, blocks: 1 << 20, total: 1 << 22, logical: 512, read_only: false }
    }

    #[test]
    fn a_good_report_passes_and_round_trips() {
        assert_eq!(good().check(), Ok(()));
        assert_eq!(Report::from_words(&good().words()), Ok(good()));
        let big = Report { start: 256, blocks: 1 << 16, total: 1 << 20, logical: 4096, read_only: false };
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

    #[test]
    fn a_write_pin_needs_a_partition_the_table_does_not_mark_read_only_and_that_ends_before_the_backup_table() {
        assert_eq!(good().check_writable(), Ok(()));
        let of = |change: fn(&mut Report)| {
            let mut report = good();
            change(&mut report);
            report.check_writable()
        };
        assert_eq!(of(|r| r.read_only = true), Err(Refused::NotWritable));
        // The disk's end is the backup table's: 33 blocks of 512 bytes.
        assert_eq!(of(|r| r.blocks = (1 << 22) - 2048 - 40), Ok(()));
        assert_eq!(of(|r| r.blocks = (1 << 22) - 2048 - 32), Err(Refused::NotWritable));
        assert_eq!(of(|r| r.blocks = (1 << 22) - 2048), Err(Refused::NotWritable));
        // Whatever `check` refuses is refused.
        assert_eq!(of(|r| r.start = 0), Err(Refused::Place));
        // A flag that is none.
        let mut words = good().words();
        words[5] = 2;
        assert_eq!(Report::from_words(&words), Err(Refused::Flag));
        words[5] = 1;
        assert!(Report::from_words(&words).unwrap().read_only);
    }
}

/// How long root gives a file service to make its stick safe, in all (nanoseconds): each pass of the supervisor waits for the answer for
/// [`QUIESCE_ROUND_NS`] at most and then goes on supervising (`xhci`, the keyboard, the network adapter); the next pass asks again, which the
/// service answers once its checkpoint is done (a repeated quiesce is safe: it makes durable what the pool holds).
pub const QUIESCE_NS: u64 = 20_000_000_000;
/// How long one round waits for the answer of the service.
pub const QUIESCE_ROUND_NS: u64 = 300_000_000;

/// What root does after a round of a quiesce that was not answered in time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterBusy {
    /// Ask again at the next pass; `say` is true for the first round only (root says once that it is waiting).
    Again {
        /// Whether to say that the service is still busy.
        say: bool,
    },
    /// The time is up: the stick could not be made safe and stays served.
    GiveUp,
}

/// The decision after an unanswered round of a quiesce that was first asked at `started` (nanoseconds on the clock), `now`; `first` is
/// whether this round was the first ask.
pub fn after_busy(started: u64, now: u64, first: bool) -> AfterBusy {
    if now.saturating_sub(started) < QUIESCE_NS { AfterBusy::Again { say: first } } else { AfterBusy::GiveUp }
}

/// What the shell does before a change to a Pearl stick, given who wrote the newest root of its pool (`WRITER`) and the newest sequence this start
/// has seen of the same pool (`docs/design-pearl-sticks.md` 7.2, "the writer of a stick").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Writing {
    /// Write. This start wrote the newest root, or this opening has, or nothing will be written at all.
    Go,
    /// Write, and say once that the stick was last written by another start (the normal case of a stick that travels; `sequence` is its root).
    GoSaid,
    /// Do not write: the stick is older than this start has seen it, whoever wrote it. A copy restored over it, or a clone.
    Refuse,
}

/// The rule: older than what was seen is refused; a root written by another start is said and allowed; the rest is allowed. `seen` is the newest
/// sequence this start has seen of this pool's identifier, if any.
pub fn may_write(seen: Option<u64>, sequence: u64, this_start: bool, written_here: bool, read_only: bool) -> Writing {
    if read_only {
        return Writing::Go;
    }
    if seen.is_some_and(|seen| sequence < seen) {
        return Writing::Refuse;
    }
    if this_start || written_here { Writing::Go } else { Writing::GoSaid }
}
