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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
}

/// A table of `SLOTS` capabilities. The caller of every operation that makes
/// a capability names the slot (`insert_at`); the table never searches for a
/// free one, which is what keeps two creations in one table independent of each
/// other (`abi/CHANGELOG.md`, 2.0).
pub struct Table([Option<Capability>; SLOTS]);

impl Table {
    pub const fn new() -> Self {
        Table([None; SLOTS])
    }

    pub fn get(&self, slot: u64) -> Result<Capability, Error> {
        let slot = usize::try_from(slot).map_err(|_| Error::NoCapability)?;
        self.0
            .get(slot)
            .copied()
            .flatten()
            .ok_or(Error::NoCapability)
    }

    /// `destination` as a slot of the table that is free: `OutOfRange` if it is
    /// not a slot, `Occupied` if it holds a capability. Changes nothing, so a
    /// call can check its destination before it charges for anything.
    pub fn check_free(&self, destination: u64) -> Result<usize, Error> {
        let slot = usize::try_from(destination)
            .ok()
            .filter(|&slot| slot < SLOTS)
            .ok_or(Error::OutOfRange)?;
        if self.0[slot].is_some() {
            return Err(Error::Occupied);
        }
        Ok(slot)
    }

    /// Puts `capability` in `slot`, which must be empty.
    pub fn insert_at(&mut self, slot: usize, capability: Capability) -> Result<(), Error> {
        let entry = self.0.get_mut(slot).ok_or(Error::OutOfRange)?;
        if entry.is_some() {
            return Err(Error::Occupied);
        }
        *entry = Some(capability);
        Ok(())
    }

    pub fn remove(&mut self, slot: usize) -> Option<Capability> {
        self.0.get_mut(slot)?.take()
    }

    pub fn holds(&self, object: ObjectId) -> bool {
        self.iter().any(|(_, c)| c.object == object)
    }

    pub fn iter(&self) -> impl Iterator<Item = (usize, Capability)> + '_ {
        self.0
            .iter()
            .enumerate()
            .filter_map(|(slot, c)| Some((slot, (*c)?)))
    }
}
