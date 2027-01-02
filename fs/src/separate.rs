//! Separating: a part leaves an open pool, and everything it holds moves to the
//! others first (`docs/filesystem-format.md` 14.2, `docs/design-strands.md` 5).
//!
//! It is done in steps, each short, between which the pool is used as ever:
//! [`Fs::separate`] begins it and [`Fs::move_some`] does the next. Nothing of how
//! far it came is kept on the disk: what is not in the moved table has still to
//! be moved.

use alloc::vec;
use alloc::vec::Vec;

use crate::Error;
use crate::blake3;
use crate::device::{BLOCK, BlockDevice, DeviceError};
use crate::format::{Geometry, NODE, NODE_BLOCKS, PartEntry, PartState, PartTable, REUSE_DELAY, SLOTS};
use crate::fs::Fs;
use crate::rings::PartId;

/// Why a part does not leave, or stay: every text that [`Error::NotSeparated`]
/// has, as [`crate::join::REASONS`].
pub const REASONS: [&str; 4] = [
    "a partition is leaving already",
    "it is the only partition of the volume",
    "the partition is empty already, and leaves",
    "other blocks do not read now than those whose files were shown",
];
/// What is to be given up is not what the person was shown ([`Fs::unread_mark`]).
pub const NOT_SHOWN: Error = Error::NotSeparated(REASONS[3]);
const ONE_ALREADY: Error = Error::NotSeparated(REASONS[0]);
const ONLY: Error = Error::NotSeparated(REASONS[1]);
const EMPTY_ALREADY: Error = Error::NotSeparated(REASONS[2]);

/// The place in [`REASONS`] of what `error` says, if that is why it was refused.
pub fn reason(error: &Error) -> Option<usize> {
    match error {
        Error::NotSeparated(why) => REASONS.iter().position(|reason| reason == why),
        _ => None,
    }
}

/// Nodes of the pool's tree written anew in one step.
const NODES: u64 = 32;
/// Blocks moved, pieces they were cut into, and changed items of the moved
/// table, after which a checkpoint writes what the move changed.
const BLOCKS_BETWEEN: u64 = 16384;
const PIECES_BETWEEN: u64 = 4096;
/// Items and runs passed over in one step.
const LOOKS: usize = 256;
/// Free runs taken out of the table in one checkpoint.
const RUNS_OUT: usize = 4096;

/// How much one step of a move may do ([`Fs::move_some`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slice {
    /// Blocks read and written.
    pub blocks: u64,
    /// Pieces that the free space cuts them into.
    pub pieces: usize,
}

impl Default for Slice {
    fn default() -> Self {
        Self { blocks: 64, pieces: 16 }
    }
}

/// What a step of a move found ([`Fs::move_some`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Moving {
    /// There is more to do.
    More,
    /// There are no free blocks to move to. It goes on once files or versions
    /// are removed, or another partition has joined.
    NoRoom,
    /// Only blocks that do not read are left. It goes on once what uses them is
    /// removed ([`Fs::unread_files`]) or given up ([`Fs::give_up_unread`]).
    Unread,
    /// No part is leaving. If one just has, [`Fs::take_separated`] has its
    /// partition.
    Done,
}

/// A part that is not in use ([`Fs::separation`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Separation {
    /// Which.
    pub part: PartId,
    /// How far it is.
    pub state: PartState,
    /// The blocks it holds still.
    pub left: u64,
    /// How many of them were found not to read.
    pub unread: u64,
}

/// What separating a part takes ([`Fs::room_to_separate`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Room {
    /// The blocks to be moved, older versions included.
    pub holds: u64,
    /// The blocks that are free on the other parts.
    pub free: u64,
    /// How many free blocks are missing. 0: it can begin.
    pub missing: u64,
    /// What is left for programs until it has ended. Where they fill that, the
    /// oldest versions go, as on any full volume, and so perhaps sooner than they
    /// would have: a person is told before it begins.
    pub for_programs: u64,
}

/// What a step of the state "leaving" looks at, in this order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Stage {
    /// Nodes of the pool's tree: written anew, as by any change.
    #[default]
    Nodes,
    /// New places on the part, of blocks that an earlier part left there.
    Places,
    /// Everything else, in the order of its addresses.
    Runs,
    /// Every copy, against the original.
    Compare,
    /// What waits for reuse.
    Drain,
}

/// How far a move has come, as far as this opening knows.
#[derive(Default)]
pub(crate) struct Leaving {
    stage: Stage,
    /// The address the stage goes on from.
    at: u64,
    /// A copy was not what it should be: everything is compared once more.
    again: bool,
    /// Checkpoints in a row made only to find room.
    dry: u64,
    /// Nodes of the free and waiting tables that the next checkpoint writes for
    /// what was taken since the last root, at most.
    pub nodes: u64,
    /// Places given back since the last root, of blocks that were moved again.
    pub given_back: u64,
    /// Pieces and blocks written since the last root.
    pub pieces: u64,
    pub blocks: u64,
    /// Blocks of the part that do not read: each moved address, and the place.
    unread: Vec<(u64, u64)>,
    /// The blocks that just got another new place, not compared yet: the first
    /// moved address, the place they were at, and how many.
    fresh: Option<(u64, u64, u64)>,
    /// The oldest root that is known not to need the part that is out.
    since: u64,
}

impl Leaving {
    /// At an opening: of a part that is out nobody knows since when.
    pub fn found(sequence: u64) -> Self {
        Self { since: sequence, ..Self::default() }
    }

    fn enter(&mut self, stage: Stage, at: u64) {
        (self.stage, self.at) = (stage, at);
    }
}

/// What [`Fs::place_copy`] did.
enum Copied {
    Blocks(u64),
    /// A checkpoint instead, or nothing: there was no room.
    No(Moving),
}

impl<D: BlockDevice> Fs<D> {
    fn departing(&self) -> Option<PartEntry> {
        self.parts().iter().find(|part| part.state != PartState::InUse).copied()
    }

    /// The blocks that a part which is leaving still holds.
    pub(crate) fn to_move(&self) -> u64 {
        let part = self.departing().filter(|part| matches!(part.state, PartState::Leaving | PartState::Emptied));
        let (free, waiting) = self.st.space.closed_blocks();
        part.filter(|part| part.state == PartState::Leaving).map_or(0, |part| part.blocks.saturating_sub(part.held + free + waiting))
    }

    /// What is kept back from programs for them: the blocks, and the items of
    /// the moved table, at most one a block (format note, 8.1).
    pub(crate) fn room_for_move(&self) -> u64 {
        let blocks = self.to_move();
        blocks + blocks.div_ceil(16)
    }

    /// The part that is leaving, emptied or out, if there is one.
    pub fn separation(&self) -> Option<Separation> {
        let part = self.departing()?;
        Some(Separation { part: part.id, state: part.state, left: self.to_move(), unread: self.leaving.unread.len() as u64 })
    }

    /// The partition that has left, once [`Fs::move_some`] is done.
    pub fn take_separated(&mut self) -> Option<D> {
        self.separated.take()
    }

    /// Whether the other parts have room for what the part with this identifier
    /// holds, as the free space is now. Nothing is given up for it.
    pub fn room_to_separate(&self, id: &PartId) -> Result<Room, Error> {
        let part = self.parts().iter().find(|part| part.id == *id).ok_or(Error::NotFound)?;
        let (free_here, waiting_here, runs) = self.st.space.inside(&part.addresses());
        let holds = part.blocks.saturating_sub(part.held + free_here + waiting_here);
        let free = self.st.space.open_free().saturating_sub(free_here);
        // An item for each run that is used, for each free one that it may be
        // cut for, and where a slice ends.
        let entries = self.st.moved.entries;
        let items = holds.min(runs + 1 + entries + self.st.space.pieces() + holds / 64);
        let after = self.st.data_blocks().saturating_sub(part.blocks);
        let reserve = (after / 64).max(64) + entries.saturating_mul(3).div_ceil(64);
        let needed = holds + items.div_ceil(16) + reserve;
        // While it runs more is kept back than it is then found to need.
        let for_programs = free.saturating_sub(holds + holds.div_ceil(16) + self.reserve());
        Ok(Room { holds, free, missing: needed.saturating_sub(free), for_programs })
    }

    /// Begins to take the part with this identifier out of the pool: from now on
    /// nothing new is written to it, and [`Fs::move_some`] moves what it holds.
    /// Refused if another is not in use, if it is the last, or if the others do
    /// not have the room ([`Error::RoomMissing`]).
    pub fn separate(&mut self, id: &PartId) -> Result<(), Error> {
        self.writable()?;
        let part = *self.parts().iter().find(|part| part.id == *id).ok_or(Error::NotFound)?;
        if self.departing().is_some() {
            return Err(ONE_ALREADY);
        }
        if self.parts().len() < 2 {
            return Err(ONLY);
        }
        // Nothing in memory lies on the part after this, and what waited is
        // free where it can be.
        self.checkpoint()?;
        self.mature()?;
        let room = self.room_to_separate(id)?;
        if room.missing != 0 {
            return Err(Error::RoomMissing(room.missing));
        }
        if !self.room_for_checkpoint(0)? {
            return Err(Error::NoSpace);
        }
        *self.leaving = Leaving::default();
        self.change_part(&part, PartState::Leaving)
    }

    /// The part that is leaving stays. What was moved lies where it was moved
    /// to, and its addresses stay taken for as long as anything names them.
    pub fn stop_separating(&mut self) -> Result<(), Error> {
        self.writable()?;
        let part = self.departing().ok_or(Error::NotFound)?;
        if part.state != PartState::Leaving {
            return Err(EMPTY_ALREADY);
        }
        self.checkpoint()?;
        if !self.room_for_checkpoint(0)? {
            return Err(Error::NoSpace);
        }
        *self.leaving = Leaving::default();
        self.change_part(&part, PartState::InUse)
    }

    /// The checkpoint that changes the state of one part, and nothing else of
    /// the table of parts.
    fn change_part(&mut self, part: &PartEntry, state: PartState) -> Result<(), Error> {
        self.run_change(|fs| {
            fs.st.table.iter_mut().filter(|entry| entry.id == part.id).for_each(|entry| entry.state = state);
            match state {
                PartState::InUse => fs.st.space.close(None),
                PartState::Leaving => fs.st.space.close(Some(part.addresses())),
                PartState::Emptied => {}
                PartState::Out => {
                    fs.st.space.forget_closed();
                    let at = fs.st.parts.iter().position(|here| here.label.part == part.id);
                    fs.out = at.map(|at| fs.st.parts.remove(at));
                }
            }
            fs.pool_dirty = true;
            fs.leaving.since = fs.checkpoint_now()?;
            Ok(())
        })
    }

    /// The next step of a separation, about as long as `slice` says. An error of
    /// the device on reading what is to be moved, or on clearing the partition
    /// that is out, does not fail the pool. One on reading the nodes that a
    /// checkpoint changes does, as in every checkpoint.
    pub fn move_some(&mut self, slice: Slice) -> Result<Moving, Error> {
        self.writable()?;
        self.take_over()?;
        let slice = Slice { blocks: slice.blocks.max(1), pieces: slice.pieces.max(1) };
        let moving = self.one_step(slice)?;
        if moving != Moving::NoRoom || !self.unsaved() {
            return Ok(moving);
        }
        // What a program changed was let in only because its checkpoint fits,
        // with the nodes that its chunks change. Asked again when some of it is
        // placed, the estimate may say no: so that checkpoint is made, and the
        // step is judged by itself.
        self.checkpoint()?;
        self.one_step(slice)
    }

    fn one_step(&mut self, slice: Slice) -> Result<Moving, Error> {
        let Some(part) = self.departing() else { return Ok(Moving::Done) };
        match part.state {
            PartState::InUse => Ok(Moving::Done),
            PartState::Leaving => self.leave(&part, slice),
            PartState::Emptied => self.empty(&part),
            PartState::Out => self.clear(&part),
        }
    }

    /// A checkpoint that the move needs, if there is room for one: that it makes
    /// what waits free is often why.
    fn step_on(&mut self) -> Result<Moving, Error> {
        if !self.room_for_checkpoint(0)? {
            return Ok(Moving::NoRoom);
        }
        self.pool_dirty = true;
        self.checkpoint()?;
        Ok(Moving::More)
    }

    /// There was no room for a step. What waits may make some.
    fn no_room(&mut self) -> Result<Moving, Error> {
        if self.leaving.dry > REUSE_DELAY + 1 {
            // Asked again, it looks again.
            self.leaving.dry = REUSE_DELAY;
            return Ok(Moving::NoRoom);
        }
        self.leaving.dry += 1;
        self.step_on()
    }

    fn leave(&mut self, part: &PartEntry, slice: Slice) -> Result<Moving, Error> {
        let leaving = &self.leaving;
        if leaving.blocks >= BLOCKS_BETWEEN || leaving.pieces >= PIECES_BETWEEN || self.st.moved.changes() as u64 >= PIECES_BETWEEN {
            return self.step_on();
        }
        let places = part.addresses();
        match self.leaving.stage {
            Stage::Nodes => {
                let above = self.pool.height();
                let mut most = NODES;
                while !self.room_for_checkpoint(most + above)? {
                    most /= 4;
                    if most == 0 {
                        return self.no_room();
                    }
                }
                // Not inside the change: one that does not read has changed nothing.
                if self.pool.move_off(&mut self.st, &places, most)? {
                    self.leaving.dry = 0;
                    self.run_change(|fs| {
                        fs.pool_dirty = true;
                        fs.checkpoint_now()
                    })?;
                    return Ok(Moving::More);
                }
                // A node that a program's change has replaced since the last root
                // is in no table until the next, and would be taken for one that
                // is used. After the checkpoint there is none, and it puts none
                // on this part: the move goes on at once, or a program that
                // writes between any two steps would hold it here for ever.
                if self.unsaved() || !self.pool.freed.is_empty() {
                    let moving = self.step_on()?;
                    if moving != Moving::More {
                        return Ok(moving);
                    }
                }
                self.leaving.enter(Stage::Places, 0);
                self.leaving.dry = 0;
                Ok(Moving::More)
            }
            Stage::Places => self.move_places(&places, slice),
            Stage::Runs => self.move_runs(&places, slice),
            Stage::Compare => self.compare(&places, slice),
            Stage::Drain => {
                // In one step with what follows, as above. What waits comes to an
                // end by itself: the part only ever holds less.
                if self.unsaved() {
                    let moving = self.step_on()?;
                    if moving != Moving::More {
                        return Ok(moving);
                    }
                }
                if self.st.space.closed_blocks().1 != 0 {
                    return self.step_on();
                }
                let left = self.to_move();
                if left != 0 {
                    if left == self.leaving.unread.len() as u64 {
                        return Ok(Moving::Unread);
                    }
                    // Some of it went meanwhile, or came to be seen.
                    self.leaving.unread.clear();
                    self.leaving.enter(Stage::Nodes, 0);
                    return Ok(Moving::More);
                }
                if !self.room_for_checkpoint(0)? {
                    return self.no_room();
                }
                self.change_part(part, PartState::Emptied)?;
                Ok(Moving::More)
            }
        }
    }

    /// Items whose new place is on the part get another.
    /// Each is compared in the step after: once it is done nothing says any more
    /// where it was before.
    fn move_places(&mut self, places: &core::ops::Range<u64>, slice: Slice) -> Result<Moving, Error> {
        if let Some((at, from, count)) = self.leaving.fresh {
            let (mut first, mut copy) = (vec![0; BLOCK], vec![0; BLOCK]);
            for n in 0..count {
                // It may have been freed since.
                let Some(item) = self.st.covering(at + n)? else { continue };
                // Nothing was written over it: nothing is given out on the part.
                match self.st.read_places(from + n, &mut first) {
                    Ok(()) => {}
                    // It read when it was copied.
                    Err(Error::Device(DeviceError::Medium(_))) => continue,
                    Err(error) => return Err(error),
                }
                let read = self.st.read_places(item.place + (at + n - item.at), &mut copy);
                if let Err(error) = read.as_ref()
                    && !matches!(error, Error::Device(DeviceError::Medium(_)))
                {
                    return Err(*error);
                }
                if read.is_err() || first != copy {
                    return Ok(match self.place_copy(at + n, &first, slice)? {
                        Copied::Blocks(_) => Moving::More,
                        Copied::No(moving) => moving,
                    });
                }
            }
            self.leaving.fresh = None;
        }
        for _ in 0..LOOKS {
            let at = self.leaving.at;
            let item = match self.st.covering(at)? {
                Some(item) => Some(item),
                None => self.st.next_item(at)?,
            };
            let Some(item) = item else {
                self.leaving.enter(Stage::Runs, places.start);
                return Ok(Moving::More);
            };
            let at = at.max(item.at);
            let from = item.place + (at - item.at);
            let count = (item.at + item.count - at).min(slice.blocks);
            if !places.contains(&from) {
                self.leaving.at = item.at + item.count;
                continue;
            }
            self.leaving.at = at;
            return self.relocate(at, from, count, slice);
        }
        Ok(Moving::More)
    }

    /// Runs that are used at their own places are copied, and get an item.
    fn move_runs(&mut self, places: &core::ops::Range<u64>, slice: Slice) -> Result<Moving, Error> {
        for _ in 0..LOOKS {
            let at = self.leaving.at;
            if at >= places.end {
                // What is compared next is on the medium.
                let moving = self.step_on()?;
                if moving == Moving::More {
                    self.leaving.enter(Stage::Compare, places.start);
                }
                return Ok(moving);
            }
            if let Some(end) = self.st.space.idle_until(at) {
                self.leaving.at = end;
            } else if let Some(item) = self.st.covering(at)? {
                self.leaving.at = item.at + item.count;
            } else if self.leaving.unread.iter().any(|&(_, place)| place == at) {
                self.leaving.at += 1;
            } else {
                let item = self.st.next_item(at)?.map(|item| item.at);
                let unread = self.leaving.unread.iter().map(|&(_, place)| place).filter(|&place| place > at);
                let next = unread.chain(item).chain(self.st.space.next_idle(at)).min().unwrap_or(places.end);
                let count = next.min(places.end).min(at + slice.blocks) - at;
                return self.relocate(at, at, count, slice);
            }
        }
        Ok(Moving::More)
    }

    /// Copies are compared with their originals, which nothing has written over.
    fn compare(&mut self, places: &core::ops::Range<u64>, slice: Slice) -> Result<Moving, Error> {
        let at = self.leaving.at;
        let item = match self.st.covering(at)? {
            Some(item) => Some(item),
            None => self.st.next_item(at)?,
        };
        let Some(item) = item.filter(|item| item.at < places.end) else {
            if core::mem::take(&mut self.leaving.again) {
                let moving = self.step_on()?;
                self.leaving.again = moving != Moving::More;
                self.leaving.at = if moving == Moving::More { places.start } else { at };
                return Ok(moving);
            }
            self.leaving.enter(Stage::Drain, 0);
            return Ok(Moving::More);
        };
        let at = at.max(item.at);
        let count = (item.at + item.count - at).min(slice.blocks);
        let (mut first, mut copy) = (vec![0; count as usize * BLOCK], vec![0; count as usize * BLOCK]);
        let medium = |read: Result<(), Error>| match read {
            Ok(()) => Ok(true),
            Err(Error::Device(DeviceError::Medium(_))) => Ok(false),
            Err(error) => Err(error),
        };
        self.leaving.at = at;
        let place = item.place + (at - item.at);
        let same = medium(self.st.read_places(at, &mut first))? && medium(self.st.read_places(place, &mut copy))? && first == copy;
        if same {
            self.leaving.at = at + count;
            return Ok(Moving::More);
        }
        // The first block that is not the same in both, by itself: its
        // neighbours may be of other runs, and right where it is wrong.
        for n in 0..count {
            let (first, copy) = (&mut first[..BLOCK], &mut copy[..BLOCK]);
            self.leaving.at = at + n + 1;
            // An original that no longer reads was read when it was copied.
            if !medium(self.st.read_places(at + n, first))? {
                continue;
            }
            let reads = medium(self.st.read_places(place + n, copy))?;
            if reads && first == copy {
                continue;
            }
            // The original may be the one that is wrong: it may have been moved
            // long ago, before a separation that was stopped. Its hash says so.
            if !reads || self.original_is_right(at + n)? {
                match self.place_copy(at + n, first, slice)? {
                    Copied::Blocks(_) => self.leaving.again = true,
                    Copied::No(moving) => {
                        self.leaving.at = at + n;
                        return Ok(moving);
                    }
                }
            }
            break;
        }
        Ok(Moving::More)
    }

    /// Whether the block `at` is right at its own place, by the hash that a kept
    /// commit's pointer to its run says: of the run as it lies at its own places,
    /// or of the run as the table has it with only this block from its own place,
    /// since another block of the original may have decayed. It reads the records
    /// of every kept commit: it is asked only where a copy differs.
    fn original_is_right(&mut self, at: u64) -> Result<bool, Error> {
        for pointer in self.pointers_into(at..at + 1)? {
            let mut own = vec![0; pointer.blocks() as usize * BLOCK];
            let mut moved = own.clone();
            for (n, (own, moved)) in (0..).zip(own.chunks_exact_mut(BLOCK).zip(moved.chunks_exact_mut(BLOCK))) {
                let here = pointer.address + n;
                let place = self.st.resolve(here, 1)?[0].0;
                for (from, block) in [(here, &mut *own), (if here == at { at } else { place }, moved)] {
                    match self.st.read_places(from, block) {
                        // It stays zeros, and fails its hash unless it was that.
                        Ok(()) | Err(Error::Device(DeviceError::Medium(_)) | Error::Corrupt(_)) => {}
                        Err(error) => return Err(error),
                    }
                }
            }
            if [own, moved].iter().any(|bytes| blake3::hash(&bytes[..pointer.length as usize]) == pointer.hash) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Copies the blocks from place `from` on, which `at` and the addresses
    /// after it name, to other parts. The stage goes on behind them.
    fn relocate(&mut self, at: u64, from: u64, count: u64, slice: Slice) -> Result<Moving, Error> {
        let mut bytes = vec![0; count as usize * BLOCK];
        match self.st.read_places(from, &mut bytes) {
            Ok(()) => {}
            Err(Error::Device(DeviceError::Medium(_))) => {
                // As far as it reads.
                let mut good = 0;
                for (place, block) in (from..).zip(bytes.chunks_exact_mut(BLOCK)) {
                    match self.st.read_places(place, block) {
                        Ok(()) => good += 1,
                        Err(Error::Device(DeviceError::Medium(_))) => break,
                        Err(error) => return Err(error),
                    }
                }
                if good == 0 {
                    self.leaving.unread.push((at, from));
                    self.leaving.at = at + 1;
                    return Ok(Moving::More);
                }
                bytes.truncate(good * BLOCK);
            }
            Err(error) => return Err(error),
        }
        match self.place_copy(at, &bytes, slice)? {
            Copied::Blocks(count) => {
                self.leaving.at = at + count;
                self.leaving.fresh = (at != from).then_some((at, from, count));
                Ok(Moving::More)
            }
            Copied::No(moving) => Ok(moving),
        }
    }

    /// The nodes that the next checkpoint writes of the free and the waiting
    /// table, at most, for what the move took since the last one and `pieces`
    /// more. `again`: these were moved before, and their old places wait.
    ///
    /// A piece changes two entries at most, each in a leaf that is there or that
    /// one of them splits, so it is no more than those tables have. Old places
    /// are entries that were not there: they fill leaves of their own, half at
    /// least. And what is above the leaves.
    fn pending_after(&mut self, pieces: u64, again: bool) -> Result<u64, Error> {
        /// Entries of the waiting table in a leaf that is half full: 29 bytes
        /// each, and their lengths.
        const HALF: u64 = NODE as u64 / 2 / 40;
        let leaves = (2 * (self.leaving.pieces + pieces)).min(self.space_leaves()? + 2);
        let given_back = self.leaving.given_back + if again { pieces } else { 0 };
        let leaves = leaves + given_back.div_ceil(HALF);
        Ok(leaves + leaves.div_ceil(64) + 1)
    }

    /// Writes `bytes`, which `at` and the addresses after it name, to free
    /// blocks, and puts that into the moved table. Where they were moved to
    /// before is given up. How many blocks went.
    fn place_copy(&mut self, at: u64, bytes: &[u8], slice: Slice) -> Result<Copied, Error> {
        let again = self.st.covering(at)?.is_some();
        // Asked before anything is taken: also what is taken and given back is
        // written by the next checkpoint. Each piece may cost a place for a node
        // beside those it fills.
        let (mut count, mut most) = ((bytes.len() / BLOCK) as u64, slice.pieces as u64);
        loop {
            let pieces = most.min(count);
            let more = self.pending_after(pieces, again)?.saturating_sub(self.leaving.nodes) + (2 * pieces).min(self.moved_leaves()? + 1);
            if self.room_for_checkpoint(more + pieces + count.div_ceil(NODE_BLOCKS))? {
                break;
            }
            if count == 1 {
                return self.no_room().map(Copied::No);
            }
            (count, most) = ((count / 4).max(1), (most / 4).max(1));
        }
        let mut pieces: Vec<(u64, u64)> = Vec::new();
        let mut taken = 0;
        while taken < count && (pieces.len() as u64) < most {
            let Some(piece) = self.st.space.alloc_piece(count - taken) else { break };
            taken += piece.1;
            pieces.push(piece);
        }
        if taken == 0 {
            return self.no_room().map(Copied::No);
        }
        let pending = self.pending_after(pieces.len() as u64, again)?;
        self.run_change(|fs| {
            let k = fs.next();
            let mut at = at;
            let mut rest = bytes;
            for (place, count) in pieces.iter().copied() {
                let (piece, after) = rest.split_at(count as usize * BLOCK);
                fs.st.write_blocks(place, piece)?;
                let (mut old, end) = (at, at + count);
                while old < end {
                    let Some(item) = fs.st.covering(old)? else { break };
                    let blocks = (item.at + item.count).min(end) - old;
                    fs.st.unset_moved(old, blocks)?;
                    fs.st.space.defer(k, item.place + (old - item.at), blocks)?;
                    old += blocks;
                }
                fs.st.set_moved(at, place, count)?;
                at = end;
                rest = after;
            }
            fs.st.written.data_bytes += taken * BLOCK as u64;
            fs.leaving.nodes = fs.leaving.nodes.max(pending);
            fs.leaving.given_back += if again { pieces.len() as u64 } else { 0 };
            fs.leaving.pieces += pieces.len() as u64;
            fs.leaving.blocks += taken;
            fs.leaving.dry = 0;
            fs.pool_dirty = true;
            Ok(Copied::Blocks(taken))
        })
    }

    /// The blocks that do not read are given up: a block of zeros takes the place
    /// of each. Whatever has one of them fails its hash and reads as an error, as
    /// it did, and the move can end. A person has said so, who was shown
    /// [`Fs::unread_files`] or the pages of [`Fs::name_unread`], and
    /// [`Fs::unread_mark`] is still what it was then. `NoSpace` if there is no room
    /// for the zeros.
    pub fn give_up_unread(&mut self) -> Result<(), Error> {
        self.writable()?;
        self.take_over()?;
        while let Some(&(at, place)) = self.leaving.unread.last() {
            // It may have been freed since, or moved after all.
            let there = match self.st.covering(at)? {
                Some(item) => item.place + (at - item.at) == place,
                None => at == place && self.st.space.idle_until(at).is_none(),
            };
            if there {
                match self.place_copy(at, &[0; BLOCK], Slice::default())? {
                    Copied::Blocks(_) => {}
                    Copied::No(Moving::More) => continue,
                    Copied::No(_) => return Err(Error::NoSpace),
                }
            }
            self.leaving.unread.pop();
        }
        self.checkpoint().map(drop)
    }

    /// The blocks of the part that were found not to read: the address that names
    /// each.
    pub(crate) fn unread(&self) -> Vec<u64> {
        self.leaving.unread.iter().map(|&(at, _)| at).collect()
    }

    /// A number for which blocks do not read: another one where they are others.
    pub fn unread_mark(&self) -> u64 {
        let mut bad = self.unread();
        bad.sort_unstable();
        bad.iter().fold(0xcbf2_9ce4_8422_2325, |mark, at| (mark ^ at).wrapping_mul(0x100_0000_01b3).rotate_left(23))
    }

    /// The part is empty: its free runs leave the table, and then it is not
    /// needed any more.
    fn empty(&mut self, part: &PartEntry) -> Result<Moving, Error> {
        let leaves = self.space_leaves()?;
        if !self.room_for_checkpoint(leaves.min(2 * RUNS_OUT as u64))? {
            return self.no_room();
        }
        self.leaving.dry = 0;
        if self.st.space.closed_blocks().0 != 0 {
            return self.run_change(|fs| {
                fs.st.space.take_out(RUNS_OUT);
                fs.pool_dirty = true;
                fs.checkpoint_now()?;
                Ok(Moving::More)
            });
        }
        // What programs changed goes into a checkpoint of its own, as before a
        // joining.
        self.checkpoint()?;
        if !self.room_for_checkpoint(0)? {
            return self.no_room();
        }
        self.change_part(part, PartState::Out)?;
        Ok(Moving::More)
    }

    /// The part is out. Once no root that an opening could step back to needs
    /// it, its rings are erased, and then its labels, by which the next opening
    /// finds it; and then its entry goes.
    fn clear(&mut self, part: &PartEntry) -> Result<Moving, Error> {
        if self.seq < self.leaving.since + REUSE_DELAY {
            return self.step_on();
        }
        if let Some(out) = &mut self.out {
            erase(&mut out.dev, &out.geo).map_err(Error::Device)?;
        }
        let rest: Vec<PartEntry> = self.parts().iter().filter(|other| other.id != part.id).copied().collect();
        let table = PartTable::of(&rest).ok_or(Error::Internal("the table of parts"))?;
        self.checkpoint()?;
        if !self.room_for_checkpoint(0)? {
            return Ok(Moving::NoRoom);
        }
        self.run_change(|fs| {
            fs.st.table = table;
            fs.pool_dirty = true;
            fs.checkpoint_now()
        })?;
        self.separated = self.out.take().map(|out| out.dev);
        *self.leaving = Leaving::default();
        Ok(Moving::Done)
    }
}

/// Zeros over the rings, and after them over the labels.
fn erase<D: BlockDevice>(dev: &mut D, geo: &Geometry) -> Result<(), DeviceError> {
    const PIECE: u64 = 16;
    let zeros = vec![0; PIECE as usize * BLOCK];
    for ring in 0..2 {
        for from in (0..SLOTS).step_by(PIECE as usize) {
            dev.write(geo.slot(ring, from), &zeros, false)?;
        }
    }
    dev.flush()?;
    for at in geo.labels() {
        dev.write(at, &zeros[..BLOCK], false)?;
    }
    dev.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::MemDevice;
    use crate::format::TREE_POOL;
    use crate::store::Store;
    use crate::tree::{Body, Link};
    use crate::{Durability, FileFlags, FormatOptions, OpenOptions, Retention};
    extern crate std;

    const PIECE: u64 = BLOCK as u64;

    /// A part with 4,800 blocks to move, and another whose free space is mostly
    /// single blocks, 6,000 of them: the free table has many leaves.
    fn scattered() -> Vec<Vec<u8>> {
        scattered_on(22_000)
    }

    /// The same with a second part of `blocks`. What it has past about 18,700 is
    /// free in one piece.
    fn scattered_on(blocks: u64) -> Vec<Vec<u8>> {
        let mut fs = Fs::format(MemDevice::new(6800),FormatOptions { retention: Retention::NONE, ..FormatOptions::default() }).unwrap();
        let root = fs.root();
        let chunks = |fs: &mut Fs<MemDevice>, name: &str, chunks: &mut dyn Iterator<Item = u64>, byte: u8| {
            let mut left = true;
            while left {
                let mut txn = fs.begin();
                let file = match fs.lookup(Some(&mut txn), &root, name) {
                    Ok(file) => file,
                    Err(_) => fs.create_file_flagged(&mut txn, &root, name, 12, FileFlags::NO_HISTORY).unwrap(),
                };
                let some: Vec<u64> = chunks.take(100).collect();
                left = some.len() == 100;
                for n in some {
                    fs.write(&mut txn, &file, n * PIECE, &[byte; BLOCK]).unwrap();
                }
                fs.commit(txn, Durability::Durable).unwrap();
            }
        };
        let mut txn = fs.begin();
        for n in 0..200 {
            fs.create_file(&mut txn, &root, &std::format!("s{n}")).unwrap();
        }
        fs.commit(txn, Durability::Durable).unwrap();
        chunks(&mut fs, "left", &mut (0..4800), 1);
        fs.set_smallest_part(256);
        fs.join(MemDevice::new(blocks), [2; 16]).unwrap();
        chunks(&mut fs, "holes", &mut (0..12000), 2);
        chunks(&mut fs, "holes", &mut (0..12000).step_by(2), 3);
        fs.mature().unwrap();
        assert!(fs.check().unwrap().ok());
        fs.into_devices().into_iter().map(MemDevice::into_image).collect()
    }

    /// What a move has taken since the last root costs the next one nodes of the
    /// free table, whoever makes it. So a removal that comes between two steps
    /// asks for them too, and is refused where they are not there: a checkpoint
    /// that runs out part of the way fails the pool.
    #[test]
    fn what_a_move_has_taken_is_asked_for_with_every_change() {
        // What moves has to go to single blocks: no large piece is free.
        any_room_is_enough(&scattered_on(19_200), 0..60);
    }

    /// The same where what moves was moved here before, block by block, and now
    /// goes to free space in one piece: the free table is short, and it is the
    /// places given back that fill leaves.
    #[test]
    fn what_a_second_move_gives_back_is_asked_for_too() {
        let devices = scattered().into_iter().map(MemDevice::from_image).collect();
        let mut fs = Fs::open_parts(devices, OpenOptions::default()).unwrap();
        fs.set_smallest_part(256);
        let root = fs.root();
        // Runs of 16 blocks take the free space that is in one piece, and single
        // blocks, after the move, what is left.
        let fill = |fs: &mut Fs<MemDevice>, name: &str, shift: u8, most: u64| {
            let mut txn = fs.begin();
            fs.create_file_flagged(&mut txn, &root, name, shift, FileFlags::NO_HISTORY).unwrap();
            fs.commit(txn, Durability::Durable).unwrap();
            for n in 0..most {
                let mut txn = fs.begin();
                let file = fs.lookup(Some(&mut txn), &root, name).unwrap();
                let bytes = vec![4; 1 << shift];
                let wrote = fs.write(&mut txn, &file, n << shift, &bytes);
                match wrote.and_then(|()| fs.commit(txn, Durability::Atomic).map(drop)) {
                    Ok(()) => {}
                    Err(Error::NoSpace) => break,
                    Err(e) => panic!("{name}: {e:?}"),
                }
            }
            fs.mature().unwrap();
        };
        fill(&mut fs, "long", 16, 180);
        let id = fs.parts()[0].id;
        fs.separate(&id).unwrap();
        while fs.move_some(Slice::default()).unwrap() != Moving::Done {}
        fill(&mut fs, "short", 12, 3000);
        fs.join(MemDevice::new(26000), [3; 16]).unwrap();
        let images: Vec<Vec<u8>> = fs.into_devices().into_iter().map(MemDevice::into_image).collect();
        // Where it is refused or only just enough, and some that are more.
        any_room_is_enough(&images, (0..32).step_by(4).chain(32..64).chain((64..90).step_by(4)));
    }

    /// Nodes that do not read, and that the cache does not have: nothing is
    /// changed, so the step can answer the error without failing the pool. Once
    /// they read again they are moved.
    #[test]
    fn nodes_that_do_not_read_leave_the_tree_as_it_was() {
        fn leaves(link: &Link, st: &mut Store<MemDevice>, places: &core::ops::Range<u64>, out: &mut Vec<u64>) {
            let Link::Disk(pointer) = link else { panic!("a change is unwritten") };
            if pointer.level == 0 {
                out.extend(Some(pointer.address).filter(|at| places.contains(at)));
                return;
            }
            let node = st.load(pointer, TREE_POOL).unwrap();
            if let Body::Inner(children) = &node.body {
                children.iter().for_each(|(_, child)| leaves(child, st, places, out));
            }
        }
        let devices = scattered().into_iter().map(MemDevice::from_image).collect();
        let mut fs = Fs::open_parts(devices, OpenOptions::default()).unwrap();
        // The part that has nodes of the pool's tree, whichever that is.
        let (part, bad) = (0..2)
            .map(|n| {
                let mut out = Vec::new();
                let places = fs.st.table.iter().nth(n).unwrap().addresses();
                leaves(&fs.pool.root, &mut fs.st, &places, &mut out);
                (n, out)
            })
            .max_by_key(|(_, out)| out.len())
            .unwrap();
        std::println!("{} leaves on part {part}", bad.len());
        assert!(!bad.is_empty());
        let places = fs.st.table.iter().nth(part).unwrap().addresses();
        // Every bit of a block of each, so that twice is as it was.
        let turn = |fs: &mut Fs<MemDevice>| {
            for &at in &bad {
                let (n, block) = fs.st.place(at, 1).unwrap();
                let image = fs.st.parts[n].dev.image_mut();
                image[block as usize * BLOCK..][..BLOCK].iter_mut().for_each(|byte| *byte = !*byte);
            }
            fs.st.forget_nodes();
        };
        turn(&mut fs);
        for _ in 0..3 {
            assert!(fs.pool.move_off(&mut fs.st, &places, NODES).is_err());
            // Nothing was copied.
            assert!(matches!(fs.pool.root, Link::Disk(_)) && fs.pool.freed.is_empty());
        }
        turn(&mut fs);
        assert_eq!(fs.pool.move_off(&mut fs.st, &places, NODES), Ok(true));
    }

    /// Moves until much is taken and no root names it. Then, with every number
    /// of places for nodes that is enough for the checkpoint that is due, a
    /// removal is done or refused, and never fails the pool.
    fn any_room_is_enough(images: &[Vec<u8>], numbers: impl Iterator<Item = u64>) {
        let (mut done, mut refused) = (0, 0);
        for places in numbers {
            let devices = images.iter().cloned().map(MemDevice::from_image).collect();
            let mut fs = Fs::open_parts(devices, OpenOptions::default()).unwrap();
            let (root, id) = (fs.root(), fs.parts()[0].id);
            fs.separate(&id).unwrap();
            while fs.leaving.pieces < 3500 {
                let before = fs.leaving.pieces;
                assert_eq!(fs.move_some(Slice { blocks: 64, pieces: 64 }), Ok(Moving::More), "after {before} pieces");
            }
            assert!(fs.leaving.nodes > 12, "{} leaves", fs.leaving.nodes);
            // So many places for nodes and no more, if that is enough for the
            // checkpoint that is due.
            let space = &mut fs.st.space;
            let mut taken: Vec<u64> = core::iter::from_fn(|| space.alloc(NODE_BLOCKS)).collect();
            for at in taken.drain(..places as usize) {
                space.release(at, NODE_BLOCKS).unwrap();
            }
            if !fs.room_for_checkpoint(0).unwrap() {
                continue;
            }
            let mut txn = fs.begin();
            fs.remove(&mut txn, &root, "s7").unwrap();
            match fs.commit(txn, Durability::Atomic) {
                Ok(_) => {
                    fs.checkpoint().unwrap_or_else(|e| panic!("{places} places: {e:?}"));
                    done += 1;
                }
                Err(Error::NoSpace) => refused += 1,
                Err(e) => panic!("{places} places: {e:?}"),
            }
            assert!(!fs.info().failed, "{places} places");
        }
        std::println!("{done} done, {refused} refused");
        assert!(done > 5, "{done} done, {refused} refused");
    }
}
