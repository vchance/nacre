//! Who could answer a fault, by domain (`docs/design-fault-search.md` section
//! 3): which domains can receive at an endpoint, and which holds a reply
//! object. Kept as capabilities come and go, so that a search for it need not
//! read the tables.
//!
//! Only capabilities that can be **used** count, as in `Objects::held`: one
//! that is being deleted does not. So both are told at the same places, when a
//! capability is put in a table (`Global::count_capability`) and when it can no
//! longer be used (`Global::uncount_capability`), and this also when one moves
//! from one table to another (`Global::pass_capability`).
//!
//! What an endpoint is received by in *any* state, which decides when it
//! closes, is another count: `Global::receivers`.
//!
//! # Locks
//!
//! All of it changes with the world lock held, and the table of the capability.
//! A call that holds the world lock shared changes only the entries of an
//! object that it has just made and nobody else can name (`CREATE`, see
//! `shared`): hence atomics, and hence `Relaxed`, as the lock orders the rest.

use super::*;
use core::sync::atomic::{AtomicU8, AtomicU64 as Mask};

const _: () = assert!(MAX_DOMAINS <= 64, "a mask has a bit for each domain");
const _: () = assert!(cap::SLOTS <= u8::MAX as usize, "a count has room for a whole table");
/// No domain holds the reply object.
const NOBODY: u8 = u8::MAX;
const _: () = assert!(MAX_DOMAINS <= NOBODY as usize);

pub(super) struct Answerers {
    /// For each endpoint: the domains with a capability to receive there.
    receive: [Mask; ENDPOINTS],
    /// How many each has, so that the loss of one need not look for others.
    counts: [[AtomicU8; MAX_DOMAINS]; ENDPOINTS],
    /// For each reply object: the domain with the capability to it. There is
    /// one capability at most, as it cannot be derived.
    holder: [AtomicU8; REPLIES],
}

impl Answerers {
    pub(super) const fn new() -> Self {
        Answerers {
            receive: [const { Mask::new(0) }; ENDPOINTS],
            counts: [const { [const { AtomicU8::new(0) }; MAX_DOMAINS] }; ENDPOINTS],
            holder: [const { AtomicU8::new(NOBODY) }; REPLIES],
        }
    }

    /// Domain `d` has `capability` to use from now on.
    pub(super) fn gains(&self, d: usize, capability: &Capability) {
        let slot = usize::from(capability.slot);
        match capability.kind {
            Kind::Endpoint if capability.rights & rights::RECEIVE != 0 => {
                if self.counts[slot][d].fetch_add(1, Relaxed) == 0 {
                    self.receive[slot].fetch_or(1 << d, Relaxed);
                }
            }
            Kind::Reply => {
                let before = self.holder[slot].swap(d as u8, Relaxed);
                assert_eq!(before, NOBODY, "two capabilities to reply object {slot}");
            }
            _ => {}
        }
    }

    /// Domain `d` can no longer use `capability`, which `gains` was told of.
    pub(super) fn loses(&self, d: usize, capability: &Capability) {
        let slot = usize::from(capability.slot);
        match capability.kind {
            Kind::Endpoint if capability.rights & rights::RECEIVE != 0 => {
                let before = self.counts[slot][d].fetch_sub(1, Relaxed);
                assert!(before > 0, "endpoint {slot}: domain {d} was counted");
                if before == 1 {
                    self.receive[slot].fetch_and(!(1 << d), Relaxed);
                }
            }
            Kind::Reply => {
                let before = self.holder[slot].swap(NOBODY, Relaxed);
                assert_eq!(before, d as u8, "who held reply object {slot}");
            }
            _ => {}
        }
    }

    /// The domains that can receive at the endpoint in `slot`, a bit each.
    pub(super) fn receivers(&self, slot: Slot) -> u64 {
        self.receive[usize::from(slot)].load(Relaxed)
    }

    /// The domain that holds the reply object in `slot`, as a mask: no bit if
    /// none does.
    pub(super) fn holder(&self, slot: Slot) -> u64 {
        match self.holder[usize::from(slot)].load(Relaxed) {
            NOBODY => 0,
            d => 1 << d,
        }
    }

    /// The slot of an IPC object goes back to its pool: nobody may be left who
    /// counts for the object that gets it next.
    pub(super) fn check_unused(&self, kind: Kind, slot: Slot) {
        let slot = usize::from(slot);
        match kind {
            Kind::Endpoint => debug_assert_eq!(self.receive[slot].load(Relaxed), 0, "endpoint {slot} is received from"),
            Kind::Reply => debug_assert_eq!(self.holder[slot].load(Relaxed), NOBODY, "reply object {slot} is held"),
            _ => {}
        }
    }

    /// Forgets everything: every table is emptied.
    pub(super) fn clear(&self) {
        for mask in &self.receive {
            mask.store(0, Relaxed);
        }
        for count in self.counts.iter().flatten() {
            count.store(0, Relaxed);
        }
        for holder in &self.holder {
            holder.store(NOBODY, Relaxed);
        }
    }
}

impl<H: Host> Locked<'_, '_, H> {
    /// Panics unless what is kept is what a sweep of every table finds. For
    /// tests, between calls.
    #[cfg(any(test, feature = "fake"))]
    pub(super) fn check_answerers(&self) {
        let kept = &self.g.answerers;
        let mut counts = vec![[0u8; MAX_DOMAINS]; ENDPOINTS];
        let mut holder = vec![NOBODY; REPLIES];
        for (d, table) in self.tables.iter().enumerate() {
            for (_, c) in table.iter() {
                let slot = usize::from(c.slot);
                match c.kind {
                    Kind::Endpoint if c.rights & rights::RECEIVE != 0 => counts[slot][d] += 1,
                    Kind::Reply => {
                        assert_eq!(holder[slot], NOBODY, "two capabilities to reply object {slot}");
                        holder[slot] = d as u8;
                    }
                    _ => {}
                }
            }
        }
        for (slot, swept) in counts.iter().enumerate() {
            let mut mask = 0;
            for (d, &count) in swept.iter().enumerate() {
                assert_eq!(kept.counts[slot][d].load(Relaxed), count, "endpoint {slot}, domain {d}");
                mask |= u64::from(count != 0) << d;
            }
            assert_eq!(kept.receive[slot].load(Relaxed), mask, "who receives at endpoint {slot}");
        }
        for (slot, &swept) in holder.iter().enumerate() {
            assert_eq!(kept.holder[slot].load(Relaxed), swept, "who holds reply object {slot}");
        }
    }
}
