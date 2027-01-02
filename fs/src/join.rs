//! Joining: a partition becomes a part of an open pool
//! (`docs/filesystem-format.md` 14.1, `docs/design-strands.md` 4).

use alloc::vec;

use crate::Error;
use crate::device::{BLOCK, BlockDevice, DeviceError};
use crate::format::{ADDRESS_END, Geometry, LABEL_MAGIC, Label, PARTS_MOST, PartEntry, PartState, PartTable, ROOT_MAGIC, SLOTS, UNIT};
use crate::fs::Fs;
use crate::rings::PartId;
use crate::store::PartHere;

/// Why a partition is not taken: every text that [`Error::NotJoined`] has. A
/// program that cannot send a text sends its place here ([`reason`]).
pub const REASONS: [&str; 8] = [
    "the volume has as many partitions as it can have",
    "the partition is too small",
    "the partition was a part of this volume and may hold files of it",
    "the partition holds a volume, or what is left of one",
    "a block of the partition that every part needs does not read",
    "the partition takes no writes that last",
    "the volume has given out all its addresses",
    "the partition is a part of this volume already, or a copy of one",
];
const FULL: Error = Error::NotJoined(REASONS[0]);
const SMALL: Error = Error::NotJoined(REASONS[1]);
const WAS: Error = Error::NotJoined(REASONS[2]);
const HOLDS: Error = Error::NotJoined(REASONS[3]);
const UNREAD: Error = Error::NotJoined(REASONS[4]);
const NO_WRITES: Error = Error::NotJoined(REASONS[5]);
const NO_ADDRESSES: Error = Error::NotJoined(REASONS[6]);
const PART_ALREADY: Error = Error::NotJoined(REASONS[7]);

/// The place in [`REASONS`] of what `error` says, if that is why it was refused.
pub fn reason(error: &Error) -> Option<usize> {
    match error {
        Error::NotJoined(why) => REASONS.iter().position(|reason| reason == why),
        _ => None,
    }
}

/// Blocks of zeros written at once, and of a ring read at once.
const PIECE: u64 = 16;

impl<D: BlockDevice> Fs<D> {
    /// Makes the partition `dev` a part of the pool, and answers the part's
    /// identifier: `id`, which the caller has drawn, or the one that an earlier
    /// try gave it that was cut.
    ///
    /// **What the partition held is gone.** Whoever calls this has asked a
    /// person. Refused whatever was said, and left as it is: one that holds a
    /// volume or the remains of one, and one that was a part of this very pool
    /// and may hold files of it ([`Error::NotJoined`]).
    ///
    /// What programs have changed is made durable first, in a checkpoint of its
    /// own. Until the last one is on the medium the pool is what it was, and a
    /// failure to write to the partition before that is not the pool's.
    pub fn join(&mut self, mut dev: D, id: PartId) -> Result<PartId, Error> {
        self.writable()?;
        if self.parts().len() >= PARTS_MOST {
            return Err(FULL);
        }
        let info = dev.info();
        if info.read_only || (info.volatile_cache && !info.flush) {
            return Err(NO_WRITES);
        }
        if info.blocks < self.smallest_part {
            return Err(SMALL);
        }
        let first = self.next_first();
        let geo = Geometry { first, ..Geometry::new(info.blocks).ok_or(SMALL)? };
        if first.saturating_add(info.blocks) > ADDRESS_END - 2 * UNIT {
            return Err(NO_ADDRESSES);
        }
        let earlier = self.examine(&mut dev, &geo)?;
        let id = earlier.unwrap_or(id);
        if id == [0; 16] || self.parts().iter().any(|part| part.id == id) || self.aside().contains(&id) {
            return Err(Error::InvalidArgument);
        }
        let entry = PartEntry { id, first, blocks: geo.data_blocks(), held: 0, state: PartState::InUse };
        let table = PartTable::of(&[self.parts(), &[entry]].concat()).ok_or(FULL)?;

        // No change of a program is in the checkpoint that joins: no file
        // depends on a part that only ever got that one root.
        self.checkpoint()?;
        let label = Label { part: id, blocks: info.blocks, ..self.label };
        prepare(&mut dev, &geo, &label, earlier.is_some()).map_err(Error::Device)?;
        self.add_part(PartHere { dev, label, geo, seat: 0 }, table)?;
        Ok(id)
    }

    /// Whether the partition may be taken (format note, 14.1): the identifier
    /// in its label, if an earlier try that was cut gave it one.
    fn examine(&self, dev: &mut D, geo: &Geometry) -> Result<Option<PartId>, Error> {
        let failed = |error| if matches!(error, DeviceError::Medium(_)) { UNREAD } else { Error::Device(error) };
        let mut block = vec![0; BLOCK];
        let mut earlier = None;
        let mut torn = false;
        for at in geo.labels() {
            dev.read(at, &mut block).map_err(failed)?;
            match Label::decode(&block) {
                Ok(label) if label.pool != self.label.pool => return Err(HOLDS),
                Ok(label) => {
                    if self.parts().iter().any(|part| part.id == label.part) {
                        return Err(PART_ALREADY);
                    }
                    if label.blocks != geo.blocks || earlier.is_some_and(|id| id != label.part) {
                        return Err(WAS);
                    }
                    earlier = Some(label.part);
                }
                Err(Error::NotFormatted) => torn |= block.starts_with(&LABEL_MAGIC),
                // Another version, or one that says what this does not allow.
                Err(_) => return Err(HOLDS),
            }
        }
        // The slots that are not zero in both rings, a bit for each, and
        // whether one of them begins as something of ours.
        let (mut used, mut ours) = (0u64, false);
        let mut slots = vec![0; PIECE as usize * BLOCK];
        for ring in 0..2 {
            for from in (0..SLOTS).step_by(PIECE as usize) {
                dev.read(geo.slot(ring, from), &mut slots).map_err(failed)?;
                for (slot, block) in (from..).zip(slots.chunks_exact(BLOCK)) {
                    used |= u64::from(block.iter().any(|&byte| byte != 0)) << slot;
                    ours |= block.starts_with(&ROOT_MAGIC) || block.starts_with(&LABEL_MAGIC);
                }
            }
        }
        match earlier {
            // A second root is written to a part only when the first counts,
            // and then the pool's root names it.
            Some(_) if used.count_ones() > 1 => Err(WAS),
            Some(id) => Ok(Some(id)),
            // A label that was being written when the power went, over rings
            // that were zeroed before.
            None if torn && used == 0 => Ok(None),
            None if torn || ours => Err(HOLDS),
            None => Ok(None),
        }
    }
}

/// Steps 1 to 3 of the format note's 14.1. `labelled`: it has a good label of
/// this pool, which stays what it is.
fn prepare<D: BlockDevice>(dev: &mut D, geo: &Geometry, label: &Label, labelled: bool) -> Result<(), DeviceError> {
    // An earlier try may have written the same blocks and never flushed them.
    dev.flush()?;
    let zeros = vec![0; PIECE as usize * BLOCK];
    if !labelled {
        for at in geo.labels() {
            dev.write(at, &zeros[..BLOCK], false)?;
        }
        dev.flush()?;
    }
    for ring in 0..2 {
        for from in (0..SLOTS).step_by(PIECE as usize) {
            dev.write(geo.slot(ring, from), &zeros, false)?;
        }
    }
    dev.flush()?;
    let block = label.encode();
    for at in geo.labels() {
        dev.write(at, &block, false)?;
    }
    dev.flush()
}
