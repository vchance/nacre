//! Kernel objects, counted by the capabilities and mappings that refer to
//! them. An object is destroyed when the last one goes. Portable.
#![forbid(unsafe_code)]

use crate::cap::ObjectId;
use crate::frames::{self, Frame};

pub const MAX_OBJECTS: usize = 16;
pub const MAX_PAGES: usize = 4;

pub enum Object {
    /// A meeting point: a sender waits for a receiver, or the other way round.
    Endpoint,
    /// Bits that holders with the signal right set and a holder with the wait
    /// right collects.
    Notification { bits: u64 },
    /// Pages that holders with the read right can map.
    Memory { pages: [Option<Frame>; MAX_PAGES] },
}

impl Object {
    pub fn notification() -> Self {
        Object::Notification { bits: 0 }
    }

    /// `count` zeroed pages; `None` if memory runs out.
    pub fn memory(count: usize) -> Option<Self> {
        assert!(count <= MAX_PAGES);
        let mut pages = [const { None }; MAX_PAGES];
        for page in pages.iter_mut().take(count) {
            match frames::allocate() {
                Some(frame) => *page = Some(frame),
                None => {
                    free(Object::Memory { pages });
                    return None;
                }
            }
        }
        Some(Object::Memory { pages })
    }

    /// The physical address of each page, for a memory object.
    pub fn page_addresses(&self) -> impl Iterator<Item = usize> + '_ {
        let pages = match self {
            Object::Memory { pages } => &pages[..],
            _ => &[],
        };
        pages.iter().flatten().map(Frame::address)
    }
}

fn free(object: Object) {
    if let Object::Memory { pages } = object {
        pages.into_iter().flatten().for_each(frames::free);
    }
}

struct Entry {
    object: Object,
    references: usize,
}

pub struct Objects([Option<Entry>; MAX_OBJECTS]);

impl Objects {
    pub fn new() -> Self {
        Objects([const { None }; MAX_OBJECTS])
    }

    /// Starts with no references. `None`, with `object` destroyed, if full.
    pub fn create(&mut self, object: Object) -> Option<ObjectId> {
        let Some(slot) = self.0.iter().position(Option::is_none) else {
            free(object);
            return None;
        };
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
        free(self.0[id.0].take().expect("no such object").object);
        true
    }
}

impl Drop for Objects {
    fn drop(&mut self) {
        for entry in self.0.iter_mut().filter_map(Option::take) {
            free(entry.object);
        }
    }
}
