//! Capabilities: a program's only way to name a kernel object. A program refers
//! to one by its slot number; the table itself lives in the kernel, so a program
//! cannot forge an entry or name an object it was not given. Portable.
//!
//! Every capability has a unique id. What it was derived from, which is what
//! revocation follows, is kept in the derivation tree (`tree`), not here.
#![forbid(unsafe_code)]

pub const SLOTS: usize = abi::SLOTS;

pub type Rights = u64;

/// Rights bits, from the `abi` crate that the `user` library shares.
pub use abi::rights;

/// A **weak** name for an object: its place and the generation of the object
/// that was put there. Copying one counts nothing and keeps nothing alive; an
/// id whose object is gone, even if another has taken its place since, finds
/// nothing (`Objects::get` and the rest check the generation). The count that
/// keeps an object alive is held by a capability, a mapping or a chunk, and
/// passes through a [`Handle`](crate::object::Handle) when it is made or given
/// back (`object.rs`, "References").
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ObjectId {
    index: u32,
    generation: u32,
}

impl ObjectId {
    /// The id of the object in place `index` made in `generation`.
    pub(crate) const fn new(index: usize, generation: u32) -> Self {
        assert!(index <= u32::MAX as usize);
        ObjectId { index: index as u32, generation }
    }

    /// Its place: the chunk number times `PER_CHUNK`, plus the place in the chunk.
    pub const fn index(self) -> usize {
        self.index as usize
    }

    /// The generation of the object it names, never 0.
    pub const fn generation(self) -> u32 {
        self.generation
    }
}

/// The object of a capability whose object was destroyed. No object ever has
/// this place (and none has generation 0), so a destroyed object's place can be
/// used again at once without any capability left naming the newcomer.
pub const DEAD: ObjectId = ObjectId::new(u32::MAX as usize, 0);

/// What a capability names, as far as the IPC path needs to know without
/// looking the object up: the one lock that protects an IPC object is found
/// from the capability alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Endpoint,
    Notification,
    Reply,
    /// A thread: its slot is the number of its record, which the scheduler
    /// compares with the generation the object remembers.
    Thread,
    /// A domain: its slot, which the scheduler compares with the generation
    /// the object remembers.
    Domain,
    /// Device registers: its slot is the kernel's claim on the range.
    DeviceMemory,
    /// An interrupt line: its slot is the line's lock and state.
    Interrupt,
    /// A range of I/O ports: its slot is the claim on the range.
    Ports,
    /// A service of the kernel's own (`object::Service`): its slot says which.
    Service,
    /// A DMA space (`crate::dma`): its slot is the space's.
    Dma,
    /// A PCI function: its slot is the kernel's claim on it.
    Function,
    /// Memory or a budget: nothing the IPC path locks.
    Other,
    /// The object was destroyed (`DESTROY`): the capability names nothing, its
    /// `object` is `DEAD`, and every use of it but `DELETE` and `REVOKE` answers
    /// `GONE`.
    Dead,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capability {
    pub object: ObjectId,
    pub rights: Rights,
    pub id: u64,
    /// Who this capability says its holder is: zero, or the word that the
    /// derivation which set it chose, and which no later one can change. A
    /// receiver sees the badge of the endpoint capability a message came
    /// through, and a signal sets the badge's bits (bit 0, if there is none).
    /// Everything derived from a badged capability has its badge.
    pub badge: u64,
    /// The kind of the object, and for an IPC object the number of its slot
    /// in the kernel's table of them. Fixed for the life of the object, which
    /// the capability keeps alive.
    pub kind: Kind,
    pub slot: u16,
}

impl Capability {
    /// A capability for the same object, with only those of its rights that are
    /// in `keep`. Whoever puts it in a table links it into the derivation tree
    /// as this one's child, so that revoking this revokes it.
    pub fn derive(&self, id: u64, keep: Rights) -> Capability {
        Capability {
            object: self.object,
            rights: self.rights & keep,
            id,
            badge: self.badge,
            kind: self.kind,
            slot: self.slot,
        }
    }

    /// As `derive`, and with `badge` if it is not zero. A badge is set once:
    /// from a capability that already has one, only zero, which keeps it, is
    /// allowed, and the answer is `None` for anything else.
    pub fn derive_badged(&self, id: u64, keep: Rights, badge: u64) -> Option<Capability> {
        if badge != 0 && self.badge != 0 {
            return None;
        }
        let mut child = self.derive(id, keep);
        if badge != 0 {
            child.badge = badge;
        }
        Some(child)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    NoCapability,
    /// The destination slot holds a capability.
    Occupied,
    /// The destination is not a slot of the table.
    OutOfRange,
    /// The capability is being deleted (`DELETE` in steps): every call but
    /// `DELETE`, which carries on, is refused.
    Deleting,
}

/// A table of `SLOTS` capabilities. The caller of every operation that makes
/// a capability names the slot (`insert_at`); the table never searches for a
/// free one, which is what keeps two creations in one table independent of each
/// other (`abi/CHANGELOG.md`, 2.0).
///
/// A capability can be **being deleted** (`docs/limits.md` 4.2): `DELETE`
/// removes what was mapped through it a bounded step at a time, and until the
/// last step the capability stays in its slot, with its place in the
/// derivation tree and its reference to its object, but is of no use: `get`
/// refuses it, `holds` and `iter` leave it out, and the slot is not free.
/// Only the calls that finish the deletion look at it (`peek`).
pub struct Table {
    slots: [Option<Capability>; SLOTS],
    /// A bit for each slot whose capability is being deleted.
    deleting: u64,
}

const _: () = assert!(SLOTS <= 64, "`deleting` has a bit per slot");

impl Table {
    pub const fn new() -> Self {
        Table {
            slots: [None; SLOTS],
            deleting: 0,
        }
    }

    /// The capability in `slot`, for use: `Deleting` if it is being deleted.
    pub fn get(&self, slot: u64) -> Result<Capability, Error> {
        crate::tally::places(1);
        let slot = usize::try_from(slot).map_err(|_| Error::NoCapability)?;
        let capability = self
            .slots
            .get(slot)
            .copied()
            .flatten()
            .ok_or(Error::NoCapability)?;
        if self.deleting & (1 << slot) != 0 {
            return Err(Error::Deleting);
        }
        Ok(capability)
    }

    /// What is in `slot`, being deleted or not: for the calls that delete.
    pub fn peek(&self, slot: usize) -> Option<Capability> {
        crate::tally::places(1);
        self.slots.get(slot).copied().flatten()
    }

    /// Whether the capability in `slot` is being deleted.
    pub fn is_deleting(&self, slot: usize) -> bool {
        slot < SLOTS && self.deleting & (1 << slot) != 0
    }

    /// Marks the capability in `slot`, which holds one, as being deleted. It
    /// is never unmarked: it stays so until it is removed.
    pub fn set_deleting(&mut self, slot: usize) {
        assert!(self.slots[slot].is_some(), "nothing to delete");
        self.deleting |= 1 << slot;
    }

    /// `destination` as a slot of the table that is free: `OutOfRange` if it is
    /// not a slot, `Occupied` if it holds a capability. Changes nothing, so a
    /// call can check its destination before it charges for anything.
    pub fn check_free(&self, destination: u64) -> Result<usize, Error> {
        let slot = usize::try_from(destination)
            .ok()
            .filter(|&slot| slot < SLOTS)
            .ok_or(Error::OutOfRange)?;
        if self.slots[slot].is_some() {
            return Err(Error::Occupied);
        }
        Ok(slot)
    }

    /// Puts `capability` in `slot`, which must be empty.
    pub fn insert_at(&mut self, slot: usize, capability: Capability) -> Result<(), Error> {
        let entry = self.slots.get_mut(slot).ok_or(Error::OutOfRange)?;
        if entry.is_some() {
            return Err(Error::Occupied);
        }
        *entry = Some(capability);
        Ok(())
    }

    /// Takes what is in `slot` out, being deleted or not.
    pub fn remove(&mut self, slot: usize) -> Option<Capability> {
        let capability = self.slots.get_mut(slot)?.take();
        self.deleting &= !(1 << slot);
        capability
    }

    /// Takes `rights` from what is in `slot`, which stays as it was in all
    /// else.
    pub fn narrow(&mut self, slot: usize, rights: Rights) {
        let entry = self.slots[slot].as_mut().expect("a capability to narrow");
        entry.rights &= !rights;
    }

    /// Puts `capability` where the one in `slot` was, which stays being
    /// deleted if it was: a capability whose object was destroyed is made
    /// dead in place.
    pub fn replace(&mut self, slot: usize, capability: Capability) {
        let entry = self.slots[slot].as_mut().expect("a capability to replace");
        *entry = capability;
    }

    /// Whether a capability that can be used names `object`.
    pub fn holds(&self, object: ObjectId) -> bool {
        self.iter().any(|(_, c)| c.object == object)
    }

    /// The capabilities that can be used: not those being deleted.
    pub fn iter(&self) -> impl Iterator<Item = (usize, Capability)> + '_ {
        self.iter_all().filter(|&(slot, _)| self.deleting & (1 << slot) == 0)
    }

    /// Every capability, those being deleted among them.
    pub fn iter_all(&self) -> impl Iterator<Item = (usize, Capability)> + '_ {
        self.slots
            .iter()
            .inspect(|_| crate::tally::places(1))
            .enumerate()
            .filter_map(|(slot, c)| Some((slot, (*c)?)))
    }
}
