//! What the shell asks the root task of the drive's partitions
//! (`docs/design-strands.md` 7.1 and 7.5), and what it is answered. The shell
//! signals first, for the root task waits for many things at once, and then
//! calls. Only the shell has the capability, for the person at the console.

/// The labels of its calls.
pub mod op {
    /// (the place in the list, from zero) -> [`super::Line`], or `END`.
    pub const LIST: u32 = 1;
    /// (number, first block, blocks), all three as a line said them and a person
    /// confirmed them -> [`super::Joined`].
    pub const JOIN: u32 = 2;
}

/// The label of an answer to `LIST` that is a line.
pub const LINE: u32 = 1;
/// And of the one that says that there are no more.
pub const END: u32 = 2;

/// How long the root task waits for the call after the signal. Nobody calls
/// where the shell gave up waiting before.
pub const CALL_NS: u64 = 1_000_000_000;

/// What a partition is to the volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// It is handed out with the volume.
    Volume,
    /// It is in no volume, and may join.
    Free,
}

/// A partition of the drive, in logical blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Line {
    /// Its number in the partition table, from one; 0 where it is not known.
    pub number: u32,
    /// What it is to the volume.
    pub kind: Kind,
    /// The first of its blocks on the drive.
    pub start: u64,
    /// How many they are.
    pub blocks: u64,
    /// The bytes of a logical block.
    pub logical: u32,
}

impl Line {
    /// The words of the answer.
    pub const fn words(self) -> [u64; 4] {
        [self.number as u64 | (self.kind as u64) << 32, self.start, self.blocks, self.logical as u64]
    }

    /// From them; `None` if they are no line.
    pub const fn of([first, start, blocks, logical]: [u64; 4]) -> Option<Self> {
        let kind = match first >> 32 {
            0 => Kind::Volume,
            1 => Kind::Free,
            _ => return None,
        };
        if logical > u32::MAX as u64 {
            return None;
        }
        Some(Self { number: first as u32, kind, start, blocks, logical: logical as u32 })
    }

    /// Its first byte on the drive, and its bytes.
    pub const fn bytes(self) -> (u64, u64) {
        let logical = self.logical as u64;
        (self.start.saturating_mul(logical), self.blocks.saturating_mul(logical))
    }
}

/// What became of a partition that was to join.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Joined {
    /// It is a part of the volume.
    Done,
    /// The file service refused it, for the reason at this place of
    /// `nacre_fs::join::REASONS`.
    Refused(u32),
    /// It is not among the partitions that may join, as the root task has them.
    NotFree,
    /// The drive or the volume takes no writes.
    ReadOnly,
    /// The file service or the driver does not run now. Nothing was done.
    NotNow,
    /// It is no part: something failed before the volume named it. What was on
    /// the partition may be gone.
    Failed,
    /// Nobody answered for it. It may be a part.
    Unknown,
}

impl Joined {
    /// The label of the answer, and its first word.
    pub const fn answer(self) -> (u32, u64) {
        match self {
            Self::Done => (0, 0),
            Self::Refused(why) => (1, why as u64),
            Self::NotFree => (2, 0),
            Self::ReadOnly => (3, 0),
            Self::NotNow => (4, 0),
            Self::Failed => (5, 0),
            Self::Unknown => (6, 0),
        }
    }

    /// From them. What is no answer is not known.
    pub const fn of(label: u32, word: u64) -> Self {
        match label {
            0 => Self::Done,
            1 if word <= u32::MAX as u64 => Self::Refused(word as u32),
            2 => Self::NotFree,
            3 => Self::ReadOnly,
            4 => Self::NotNow,
            5 => Self::Failed,
            _ => Self::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_and_an_answer_come_back_as_they_were() {
        for kind in [Kind::Volume, Kind::Free] {
            let line = Line { number: u32::MAX, kind, start: 34, blocks: 1 << 40, logical: 4096 };
            assert_eq!(Line::of(line.words()), Some(line));
            assert_eq!(line.bytes(), (34 * 4096, 1 << 52));
        }
        assert_eq!(Line::of([2 << 32, 0, 0, 512]), None);
        assert_eq!(Line::of([1, 0, 0, 1 << 32]), None);
        let all = [Joined::Done, Joined::Refused(7), Joined::NotFree, Joined::ReadOnly, Joined::NotNow, Joined::Failed, Joined::Unknown];
        for joined in all {
            let (label, word) = joined.answer();
            assert_eq!(Joined::of(label, word), joined);
        }
        assert_eq!(Joined::of(99, 0), Joined::Unknown);
    }
}
