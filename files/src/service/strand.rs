//! A part that leaves the pool while sessions are open
//! (`docs/design-strands.md` 5): begun and stopped for the supervisor, and moved
//! on in steps between two requests, at a pace that spares programs.

use nacre_fs::separate::NOT_SHOWN;
use nacre_fs::unread::Naming;
use nacre_fs::{BlockDevice, Error, Fs, Moving, Room, Slice};

use super::{Clock, Service};
use crate::proto::{put_lost, unread};

/// The nodes that one call reads for the names of what is lost: 256 KiB, as a
/// step of the move.
const NAME_NODES: u32 = 16;

/// After the pool was opened, or opened again, a move that was going on waits
/// this long: what starts then needs the disk more.
pub const AFTER_OPEN_NS: u64 = 10_000_000_000;
/// While programs are at work, a step begins at most once in this long.
pub const BETWEEN_NS: u64 = 50_000_000;
/// Programs are at work if one has asked for something within this long.
pub const AT_WORK_NS: u64 = 200_000_000;
/// A move that cannot go on looks again after this long.
pub const AGAIN_NS: u64 = 5_000_000_000;

/// When the next step is made, and how the move goes.
#[derive(Default)]
pub(super) struct Pace {
    /// The opening of the pool that the rest is about.
    generation: u64,
    next: u64,
    /// When the last request came.
    asked: u64,
    /// When this opening made its first step, and what was still to move then.
    began: Option<(u64, u64)>,
    /// What keeps the move from going on, if anything does.
    stuck: Option<Moving>,
}

impl Pace {
    pub fn request(&mut self, now: u64) {
        self.asked = now;
    }
}

/// What [`Service::separate`] and [`Service::stop_separating`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Separated {
    /// The part leaves from now on, or stays.
    Done,
    /// So many free blocks are missing. Nothing was changed.
    Missing(u64),
    /// Not done, for the reason of this place in `nacre_fs::separate::REASONS`.
    Refused(usize),
    /// No such part, or none is leaving.
    NotFound,
    ReadOnly,
    /// The pool or its driver failed. Which of the two states the part is in,
    /// the pool says once it is open again.
    Failed,
}

impl Separated {
    /// The first two words of an answer.
    pub const fn words(self) -> [u64; 4] {
        let (what, more) = match self {
            Self::Done => (0, 0),
            Self::Missing(blocks) => (1, blocks),
            Self::Refused(why) => (2, why as u64),
            Self::NotFound => (3, 0),
            Self::ReadOnly => (4, 0),
            Self::Failed => (5, 0),
        };
        [what, more, 0, 0]
    }

    /// What such words say.
    pub fn of(words: [u64; 4]) -> Self {
        match words[0] {
            0 => Self::Done,
            1 => Self::Missing(words[1]),
            2 => Self::Refused(usize::try_from(words[1]).unwrap_or(usize::MAX)),
            3 => Self::NotFound,
            4 => Self::ReadOnly,
            _ => Self::Failed,
        }
    }
}

/// `op::UNREAD`: one step, and the page if it is whole. `anew`: the pool was
/// opened again, or nobody asked before.
pub(super) fn name_unread<D: BlockDevice>(fs: &mut Fs<D>, naming: &mut Naming, anew: bool, what: u64, buffer: &mut [u8]) -> Result<(u64, usize), Error> {
    match what {
        unread::BEGIN => *naming = Naming::default(),
        _ if anew => *naming = Naming::default(),
        unread::ON => {}
        unread::NEXT => naming.next_page(),
        _ => return Err(Error::InvalidArgument),
    }
    if fs.separation().is_none_or(|separation| separation.unread == 0) {
        *naming = Naming::default();
        return Ok((unread::LAST, 0));
    }
    // It reads what the last checkpoint wrote.
    if fs.unsaved() {
        fs.checkpoint()?;
    }
    if !fs.name_unread(naming, NAME_NODES)? {
        return Ok((unread::LOOKING, 0));
    }
    let mut end = 0;
    for lost in naming.page() {
        end += buffer.get_mut(end..).and_then(|out| put_lost(lost, out)).ok_or(Error::Internal("a page of names is longer than the buffer"))?;
    }
    Ok((if naming.is_last() { unread::LAST } else { unread::PAGE }, end))
}

/// How a move stands, for a person.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    /// Seconds until everything is moved and compared, if that can be said.
    pub seconds: Option<u32>,
    /// It waits for free blocks.
    pub no_room: bool,
    /// Blocks that do not read, which hold it up once all else is moved.
    pub unread: u64,
}

impl<D: BlockDevice + Clone> Service<D> {
    /// The part whose partition begins at `place` of its drive, in bytes.
    fn part_at(&self, place: u64) -> Option<[u8; 16]> {
        let fs = self.fs.as_ref().filter(|_| !self.detached)?;
        fs.partitions().find(|(_, device, state)| state.is_some() && device.place() == Some(place)).map(|(id, ..)| id)
    }

    /// What separating the part at `place` would take, and leave for programs.
    pub fn room_to_separate(&self, place: u64) -> Option<Room> {
        let id = self.part_at(place)?;
        self.fs.as_ref()?.room_to_separate(&id).ok()
    }

    /// Runs `change`, which makes checkpoints, outside any request. The calls
    /// parked for a group checkpoint are answered by the caller first.
    fn between_requests(&mut self, change: impl FnOnce(&mut nacre_fs::Fs<D>) -> Result<(), Error>) -> Separated {
        self.latch();
        let Some(fs) = self.fs.as_mut().filter(|_| !self.detached) else { return Separated::Failed };
        fs.set_time(self.stamp);
        fs.set_time_kind(self.time_said);
        let before = fs.checkpointed();
        let done = change(fs);
        // A read that fails does not fail the pool, and may be the driver's end.
        let failed = self.settle(before, self.last_checkpoint) || (done.is_err() && self.note_loss());
        self.changed = true;
        match done {
            Ok(()) => Separated::Done,
            Err(_) if failed => Separated::Failed,
            Err(Error::RoomMissing(blocks)) => Separated::Missing(blocks),
            Err(Error::NotFound) => Separated::NotFound,
            Err(Error::ReadOnly) => Separated::ReadOnly,
            Err(error) => nacre_fs::separate::reason(&error).map_or(Separated::Failed, Separated::Refused),
        }
    }

    /// The part at `place` begins to leave. Its blocks are moved by
    /// [`Service::move_on`].
    // Out of line, as [`Self::recover`].
    #[inline(never)]
    pub fn separate(&mut self, place: u64) -> Separated {
        let Some(id) = self.part_at(place) else {
            return if self.fs.is_none() || self.detached { Separated::Failed } else { Separated::NotFound };
        };
        let done = self.between_requests(|fs| fs.separate(&id));
        if done == Separated::Done {
            self.pace = Pace { generation: self.generation, asked: self.pace.asked, ..Pace::default() };
        }
        done
    }

    /// The part that is leaving stays.
    #[inline(never)]
    pub fn stop_separating(&mut self) -> Separated {
        self.between_requests(|fs| fs.stop_separating())
    }

    /// The blocks that do not read are given up, as a person has said who was
    /// shown what is lost with them; `shown` is the mark that `op::UNREAD` gave
    /// with it. Refused if they are others by now.
    #[inline(never)]
    pub fn give_up_unread(&mut self, shown: u64) -> Separated {
        let done = self.between_requests(|fs| if fs.unread_mark() == shown { fs.give_up_unread() } else { Err(NOT_SHOWN) });
        self.pace.next = 0;
        done
    }

    /// When the next step of a move is to be made; `None` while no part is
    /// leaving, or nothing may be written.
    pub fn move_due(&mut self, now: u64) -> Option<u64> {
        let fs = self.fs.as_ref().filter(|_| !self.detached && !(self.hold && !self.changed))?;
        if fs.info().read_only || fs.separation().is_none() {
            return None;
        }
        if self.pace.generation != self.generation {
            self.pace = Pace { generation: self.generation, next: now.saturating_add(AFTER_OPEN_NS), asked: self.pace.asked, ..Pace::default() };
        }
        Some(self.pace.next)
    }

    /// One step of the move, which the caller makes when it is due and between
    /// two requests. What it found; `None` if it failed, and then the pool was
    /// opened again or waits for its driver, or the step is made again later.
    #[inline(never)]
    pub fn move_on(&mut self, clock: &Clock) -> Option<Moving> {
        let now = clock.monotonic;
        let fs = self.fs.as_mut().filter(|_| !self.detached)?;
        fs.set_time(clock.stamp);
        fs.set_time_kind(clock.time);
        let left = fs.separation().map_or(0, |separation| separation.left);
        let before = fs.checkpointed();
        let moved = fs.move_some(Slice::default());
        // Its partition is closed here; the caller has the other end of it.
        drop(fs.take_separated());
        let failed = self.settle(before, now) || (moved.is_err() && self.note_loss());
        self.changed = true;
        self.pace.began.get_or_insert((now, left));
        let at_work = now.saturating_sub(self.pace.asked) < AT_WORK_NS;
        self.pace.stuck = moved.as_ref().ok().copied().filter(|moved| matches!(moved, Moving::NoRoom | Moving::Unread));
        self.pace.next = match moved {
            Ok(Moving::More) if at_work => now.saturating_add(BETWEEN_NS),
            Ok(Moving::More) => now,
            _ => now.saturating_add(AGAIN_NS),
        };
        moved.ok().filter(|_| !failed)
    }

    /// How the move stands, if a part is leaving.
    pub(super) fn progress(&self, now: u64) -> Option<Progress> {
        let separation = self.fs.as_ref()?.separation()?;
        let seconds = self.pace.began.filter(|_| self.pace.generation == self.generation && self.pace.stuck.is_none()).and_then(|(at, left)| {
            let moved = left.checked_sub(separation.left).filter(|&moved| moved != 0 && separation.left != 0)?;
            // Comparing reads both again, which is taken to be as long as the copying.
            let nanos = u128::from(now.saturating_sub(at)) * u128::from(2 * separation.left + moved) / u128::from(moved);
            u32::try_from(nanos / 1_000_000_000).ok()
        });
        Some(Progress { seconds, no_room: self.pace.stuck == Some(Moving::NoRoom), unread: separation.unread })
    }

    /// Of the partitions `given` to the pool, the first that it does not have: it
    /// has left, or was to join and did not. Nothing is said while the pool is
    /// not open.
    ///
    /// One that has its label already, and that no root names, is let go of as
    /// well, or it could not be tried again ([`Fs::aside`]). Not where the pool
    /// takes no writes: a newer root may be there that did not read, and name it.
    pub fn not_held(&mut self, given: &[D]) -> Option<usize> {
        let fs = self.fs.as_mut().filter(|_| !self.detached)?;
        if !fs.info().read_only {
            for id in fs.aside() {
                drop(fs.take_aside(&id));
            }
        }
        given.iter().position(|one| one.place().is_some() && fs.partitions().all(|(_, device, _)| device.place() != one.place()))
    }
}
