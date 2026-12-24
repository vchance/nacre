//! The I/O commands the controller holds (`docs/design-s4-queue-depth.md` 4.2):
//! the only record of what the device may still touch.

/// Commands in flight, at most, and slots of the table.
pub(crate) const SLOTS: usize = 16;
/// A slot's number is the low bits of a command id, its generation the rest.
const SLOT_BITS: u32 = 4;
/// Generations run from 0 to one below the largest, so that no command has the
/// id `ffffh`, which the error log uses for "no command".
const GENERATIONS: u16 = 0xfff;

#[derive(Clone, Copy)]
struct Slot {
    busy: bool,
    generation: u16,
    extent: usize,
    deadline: u64,
}

/// Which slots hold a command, and whose.
pub(crate) struct InFlight {
    slots: [Slot; SLOTS],
}

/// The slot a command id names.
pub(crate) fn slot_of(cid: u16) -> usize {
    usize::from(cid) & (SLOTS - 1)
}

impl InFlight {
    pub fn new() -> InFlight {
        InFlight { slots: [Slot { busy: false, generation: 0, extent: 0, deadline: 0 }; SLOTS] }
    }

    /// Commands in flight.
    pub fn len(&self) -> usize {
        self.slots.iter().filter(|s| s.busy).count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Takes a free slot for a command of `extent`; its id. `None` if all are busy.
    pub fn take(&mut self, extent: usize, deadline: u64) -> Option<u16> {
        let at = self.slots.iter().position(|s| !s.busy)?;
        let slot = &mut self.slots[at];
        *slot = Slot { busy: true, extent, deadline, ..*slot };
        Some(slot.generation << SLOT_BITS | at as u16)
    }

    /// Frees the slot of the command `cid`; the extent it was for. `None`, and
    /// nothing changes, if no such command is in flight: its slot is free or
    /// holds a later one.
    pub fn free(&mut self, cid: u16) -> Option<usize> {
        let slot = &mut self.slots[slot_of(cid)];
        if !slot.busy || slot.generation != cid >> SLOT_BITS {
            return None;
        }
        slot.busy = false;
        slot.generation = (slot.generation + 1) % GENERATIONS;
        Some(slot.extent)
    }

    /// The earliest deadline of a command in flight.
    pub fn earliest(&self) -> Option<u64> {
        self.slots.iter().filter(|s| s.busy).map(|s| s.deadline).min()
    }

    /// The lowest extent with a command in flight.
    pub fn first_extent(&self) -> Option<usize> {
        self.slots.iter().filter(|s| s.busy).map(|s| s.extent).min()
    }

    /// Forgets every command: the controller was told to stop, and no
    /// completion is looked at again.
    pub fn clear(&mut self) {
        for slot in &mut self.slots {
            slot.busy = false;
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::fake::Random;
    use std::collections::BTreeMap;
    use std::vec::Vec;

    /// Any interleaving of posts and completions, honest, repeated, stale and
    /// made up: a slot is freed once per post, and nothing else is accepted.
    #[test]
    fn a_slot_is_freed_once_per_post_and_by_nothing_else() {
        for seed in 1..200 {
            let mut random = Random::new(seed);
            let (mut table, mut model) = (InFlight::new(), BTreeMap::new());
            let mut old: Vec<u16> = Vec::new();
            for step in 0..2000 {
                match random.below(4) {
                    0 | 1 => match table.take(step, step as u64) {
                        Some(cid) => {
                            assert_ne!(cid, 0xffff);
                            assert_eq!(model.insert(cid, step), None);
                        }
                        None => assert_eq!(model.len(), SLOTS),
                    },
                    2 if !model.is_empty() => {
                        let cid = *model.keys().nth(random.below(model.len())).unwrap();
                        assert_eq!(table.free(cid), model.remove(&cid));
                        old.push(cid);
                    }
                    _ => {
                        let cid = match old.len() {
                            0 => random.below(1 << 16) as u16,
                            n if random.below(2) == 0 => old[random.below(n)],
                            _ => random.below(1 << 16) as u16,
                        };
                        assert_eq!(table.free(cid), model.remove(&cid));
                    }
                }
                assert_eq!(table.len(), model.len());
                assert_eq!(table.first_extent(), model.values().min().copied());
                assert_eq!(table.earliest(), model.values().min().map(|&s| s as u64));
            }
        }
    }

    #[test]
    fn no_id_is_ffff_over_every_generation() {
        let mut table = InFlight::new();
        for _ in 0..2 * usize::from(u16::MAX) {
            let cids: [u16; SLOTS] = core::array::from_fn(|_| table.take(0, 0).unwrap());
            assert!(cids.iter().all(|&c| c != 0xffff));
            assert!(cids.iter().all(|&c| table.free(c).is_some()));
            if cids[0] >> SLOT_BITS == GENERATIONS - 1 {
                return;
            }
        }
        panic!("the last generation was never reached");
    }
}
