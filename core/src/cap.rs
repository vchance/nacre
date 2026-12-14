//! Capabilities: a program's only way to name a kernel object. A program refers
//! to one by its slot number; the table itself lives in the kernel, so a program
//! cannot forge an entry or name an object it was not given. Portable.
//!
//! Every capability has a unique id and remembers the one it was derived from,
//! which is what revocation follows.
#![forbid(unsafe_code)]

pub const SLOTS: usize = abi::SLOTS;

pub type Rights = u64;

/// Rights bits, from the `abi` crate that the `user` library shares.
pub use abi::rights;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectId(pub usize);

/// The object of a capability whose object was destroyed. No object ever has
/// this number, so a destroyed object's number can be used again at once without
/// any capability left naming the newcomer.
pub const DEAD: ObjectId = ObjectId(usize::MAX);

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
    /// The capability this one was derived from, if it still exists.
    pub parent: Option<u64>,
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
    /// in `keep`, and with this one as its parent: revoking this revokes it.
    pub fn derive(&self, id: u64, keep: Rights) -> Capability {
        Capability {
            object: self.object,
            rights: self.rights & keep,
            id,
            parent: Some(self.id),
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

/// Whether a capability whose parent is `parent` descends, directly or not,
/// from the one with id `root`. `all` lists every capability there is.
///
/// Deleting a capability moves its children to its parent, so every parent
/// still exists and ancestry is a walk upwards.
pub fn descends_from<I: Iterator<Item = Capability>>(
    all: impl Fn() -> I,
    mut parent: Option<u64>,
    root: u64,
) -> bool {
    while let Some(id) = parent {
        if id == root {
            return true;
        }
        parent = all().find(|c| c.id == id).and_then(|c| c.parent);
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    NoCapability,
    Full,
}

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

    /// Puts `capability` in the lowest free slot and returns that slot.
    pub fn insert(&mut self, capability: Capability) -> Result<usize, Error> {
        let slot = self.0.iter().position(Option::is_none).ok_or(Error::Full)?;
        self.0[slot] = Some(capability);
        Ok(slot)
    }

    /// Puts `capability` in `slot`, which must be empty.
    pub fn insert_at(&mut self, slot: usize, capability: Capability) -> Result<(), Error> {
        let entry = self.0.get_mut(slot).ok_or(Error::NoCapability)?;
        if entry.is_some() {
            return Err(Error::Full);
        }
        *entry = Some(capability);
        Ok(())
    }

    pub fn remove(&mut self, slot: usize) -> Option<Capability> {
        self.0.get_mut(slot)?.take()
    }

    pub fn is_full(&self) -> bool {
        self.0.iter().all(Option::is_some)
    }

    /// How many capabilities can still be inserted.
    pub fn free_slots(&self) -> usize {
        self.0.iter().filter(|c| c.is_none()).count()
    }

    pub fn holds(&self, object: ObjectId) -> bool {
        self.iter().any(|(_, c)| c.object == object)
    }

    /// Children of `from` become children of `to`.
    pub fn reparent(&mut self, from: u64, to: Option<u64>) {
        for capability in self.0.iter_mut().flatten() {
            if capability.parent == Some(from) {
                capability.parent = to;
            }
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (usize, Capability)> + '_ {
        self.0
            .iter()
            .enumerate()
            .filter_map(|(slot, c)| Some((slot, (*c)?)))
    }
}
