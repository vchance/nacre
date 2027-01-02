//! Joining: a partition becomes a part of an open pool
//! (`docs/filesystem-format.md` 14.1, `docs/design-strands.md` 4).

use alloc::vec;

use crate::Error;
use crate::device::{BLOCK, BlockDevice, DeviceError};
use crate::format::{ADDRESS_END, Geometry, Label, PARTS_MOST, PartEntry, PartState, PartTable, SLOTS, UNIT};
use crate::fs::Fs;
use crate::rings::PartId;
use crate::store::PartHere;

const FULL: Error = Error::NotJoined("the volume has as many partitions as it can have");
const SMALL: Error = Error::NotJoined("the partition is too small");
const WAS: Error = Error::NotJoined("the partition was a part of this volume and may hold files of it");

impl<D: BlockDevice> Fs<D> {
    /// Makes the partition `dev` a part of the pool, and answers the part's
    /// identifier: `id`, which the caller has drawn, or the one that an earlier
    /// try gave it that was cut.
    ///
    /// **What the partition held is gone.** Whoever calls this has asked a
    /// person. Only a partition that was a part of this very pool, and may hold
    /// files of it, is refused whatever was said.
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
            return Err(Error::NotJoined("the partition takes no writes that last"));
        }
        if info.blocks < self.smallest_part {
            return Err(SMALL);
        }
        let first = self.next_first();
        let geo = Geometry { first, ..Geometry::new(info.blocks).ok_or(SMALL)? };
        if first.saturating_add(info.blocks) > ADDRESS_END - 2 * UNIT {
            return Err(Error::NotJoined("the volume has given out all its addresses"));
        }
        let earlier = self.earlier_try(&mut dev, &geo)?;
        let id = earlier.unwrap_or(id);
        if id == [0; 16] || self.parts().iter().any(|part| part.id == id) {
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

    /// Whether the partition has a label of this pool, and the identifier in
    /// it. Refused if it was ever a part: then it has records of two roots at
    /// least, or a slot that does not read.
    fn earlier_try(&self, dev: &mut D, geo: &Geometry) -> Result<Option<PartId>, Error> {
        let mut block = vec![0; BLOCK];
        let mut label = None;
        for at in geo.labels() {
            match dev.read(at, &mut block) {
                Ok(()) => label = label.or(Label::decode(&block).ok().filter(|label| label.pool == self.label.pool)),
                Err(DeviceError::Medium(_)) => {}
                Err(error) => return Err(Error::Device(error)),
            }
        }
        let Some(label) = label else { return Ok(None) };
        if self.parts().iter().any(|part| part.id == label.part) {
            return Err(Error::NotJoined("the partition is a part of this volume already, or a copy of one"));
        }
        if label.blocks != geo.blocks {
            return Err(WAS);
        }
        let mut used = 0;
        for slot in 0..SLOTS {
            let mut zero = true;
            for ring in 0..2 {
                match dev.read(geo.slot(ring, slot), &mut block) {
                    Ok(()) => zero &= block.iter().all(|&byte| byte == 0),
                    Err(DeviceError::Medium(_)) => return Err(WAS),
                    Err(error) => return Err(Error::Device(error)),
                }
            }
            used += u32::from(!zero);
        }
        if used > 1 { Err(WAS) } else { Ok(Some(label.part)) }
    }
}

/// Steps 1 to 3 of the format note's 14.1. `labelled`: it has a good label of
/// this pool, which stays what it is.
fn prepare<D: BlockDevice>(dev: &mut D, geo: &Geometry, label: &Label, labelled: bool) -> Result<(), DeviceError> {
    // An earlier try may have written the same blocks and never flushed them.
    dev.flush()?;
    let zeros = vec![0; SLOTS as usize * BLOCK];
    if !labelled {
        for at in geo.labels() {
            dev.write(at, &zeros[..BLOCK], false)?;
        }
        dev.flush()?;
    }
    for ring in 0..2 {
        dev.write(geo.slot(ring, 0), &zeros, false)?;
    }
    dev.flush()?;
    let block = label.encode();
    for at in geo.labels() {
        dev.write(at, &block, false)?;
    }
    dev.flush()
}
