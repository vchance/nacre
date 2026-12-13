//! Kernel objects, counted by the capabilities and mappings that refer to
//! them. An object is destroyed when the last one goes. Portable.
#![forbid(unsafe_code)]

use crate::cap::ObjectId;
use crate::frames::PageList;

pub const MAX_OBJECTS: usize = 64;

pub enum Object {
    /// A meeting point: a sender waits for a receiver, or the other way round.
    Endpoint,
    /// Bits that holders with the signal right set and a holder with the wait
    /// right collects.
    Notification { bits: u64 },
    /// Pages that holders with the read right can map. `owner` is the serial
    /// number of the process charged for them; 0 for the kernel.
    Memory { pages: PageList, owner: u64 },
}

impl Object {
    pub fn notification() -> Self {
        Object::Notification { bits: 0 }
    }

    /// `count` zeroed pages, at most `PageList::MAX`; `None` if memory runs out.
    pub fn memory(count: usize, owner: u64) -> Option<Self> {
        Some(Object::Memory {
            pages: PageList::allocate(count)?,
            owner,
        })
    }

    /// How many pages a memory object has; 0 for anything else.
    pub fn page_count(&self) -> usize {
        match self {
            Object::Memory { pages, .. } => pages.len(),
            _ => 0,
        }
    }

    /// The physical address of page `index` of a memory object.
    pub fn page_address(&self, index: usize) -> usize {
        match self {
            Object::Memory { pages, .. } => pages.address(index),
            _ => panic!("not a memory object"),
        }
    }
}

struct Entry {
    object: Object,
    references: usize,
}

pub struct Objects([Option<Entry>; MAX_OBJECTS]);

impl Objects {
    pub const fn new() -> Self {
        Objects([const { None }; MAX_OBJECTS])
    }

    /// Starts with no references. `None`, with `object` dropped, if full.
    pub fn create(&mut self, object: Object) -> Option<ObjectId> {
        let slot = self.0.iter().position(Option::is_none)?;
        self.0[slot] = Some(Entry {
            object,
            references: 0,
        });
        Some(ObjectId(slot))
    }

    pub fn get(&self, id: ObjectId) -> Option<&Object> {
        Some(&self.0.get(id.0)?.as_ref()?.object)
    }

    pub fn get_mut(&mut self, id: ObjectId) -> Option<&mut Object> {
        Some(&mut self.0.get_mut(id.0)?.as_mut()?.object)
    }

    /// Destroys every object, references or not.
    pub fn clear(&mut self) {
        for entry in &mut self.0 {
            *entry = None;
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &Object> {
        self.0.iter().flatten().map(|entry| &entry.object)
    }

    pub fn acquire(&mut self, id: ObjectId) {
        self.0[id.0].as_mut().expect("no such object").references += 1;
    }

    /// Returns true if that was the last reference and the object is gone.
    pub fn release(&mut self, id: ObjectId) -> bool {
        let entry = self.0[id.0].as_mut().expect("no such object");
        entry.references -= 1;
        if entry.references > 0 {
            return false;
        }
        // Dropping it frees its pages.
        self.0[id.0] = None;
        true
    }
}
