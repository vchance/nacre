//! Kernel objects, counted by the capabilities and mappings that refer to
//! them. An object is destroyed when the last one goes. Portable.
#![forbid(unsafe_code)]

use crate::arch::Arch;
use crate::cap::ObjectId;
use crate::frames::PageList;

pub const MAX_OBJECTS: usize = 64;

pub enum Object<A: Arch> {
    /// A meeting point: a sender waits for a receiver, or the other way round.
    Endpoint,
    /// Bits that holders with the signal right set and a holder with the wait
    /// right collects.
    Notification { bits: u64 },
    /// Pages that holders with the read right can map, and the budget they
    /// were charged to, if any.
    Memory {
        pages: PageList<A>,
        budget: Option<ObjectId>,
    },
    /// Pages of memory that holders with the spend right may have the kernel
    /// use for them: `left` of `total`. A budget split from a `parent` gives
    /// its total back to it when destroyed, by which time everything charged
    /// to it has been freed.
    Budget {
        left: usize,
        total: usize,
        parent: Option<ObjectId>,
    },
}

impl<A: Arch> Object<A> {
    pub fn notification() -> Self {
        Object::Notification { bits: 0 }
    }

    /// `count` zeroed pages, at most `PageList::<A>::MAX`; `None` if memory runs out.
    /// The caller charges `budget` for `memory_cost(count)` and acquires it.
    pub fn memory(count: usize, budget: Option<ObjectId>) -> Option<Self> {
        Some(Object::Memory {
            pages: PageList::<A>::allocate(count)?,
            budget,
        })
    }

    /// What a memory object of `count` pages costs: the pages and their list.
    pub fn memory_cost(count: usize) -> usize {
        count + 1
    }

    pub fn budget(pages: usize) -> Self {
        Object::Budget {
            left: pages,
            total: pages,
            parent: None,
        }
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

struct Entry<A: Arch> {
    object: Object<A>,
    references: usize,
}

pub struct Objects<A: Arch>([Option<Entry<A>>; MAX_OBJECTS]);

/// Why an object could not be created and paid for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChargeError {
    /// The budget lacks the pages, or the object could not get its own.
    NoMemory,
    /// There are too many objects.
    Full,
}

impl<A: Arch> Objects<A> {
    pub const fn new() -> Self {
        Objects([const { None }; MAX_OBJECTS])
    }

    /// Starts with no references. `None`, with `object` dropped, if full.
    pub fn create(&mut self, object: Object<A>) -> Option<ObjectId> {
        let slot = self.0.iter().position(Option::is_none)?;
        self.0[slot] = Some(Entry {
            object,
            references: 0,
        });
        Some(ObjectId(slot))
    }

    pub fn get(&self, id: ObjectId) -> Option<&Object<A>> {
        Some(&self.0.get(id.0)?.as_ref()?.object)
    }

    pub fn get_mut(&mut self, id: ObjectId) -> Option<&mut Object<A>> {
        Some(&mut self.0.get_mut(id.0)?.as_mut()?.object)
    }

    /// Destroys every object, references or not.
    pub fn clear(&mut self) {
        for entry in &mut self.0 {
            *entry = None;
        }
    }

    pub fn acquire(&mut self, id: ObjectId) {
        self.0[id.0].as_mut().expect("no such object").references += 1;
    }

    /// Returns true if that was the last reference and the object is gone.
    /// Destroying an object gives what it was charged back to its budget, and
    /// drops the budget's reference, which may destroy that in turn.
    pub fn release(&mut self, id: ObjectId) -> bool {
        let mut next = Some(id);
        let (mut gone, mut first) = (false, true);
        while let Some(id) = next.take() {
            let entry = self.0[id.0].as_mut().expect("no such object");
            entry.references -= 1;
            if entry.references > 0 {
                break;
            }
            gone |= first;
            first = false;
            let object = self.0[id.0].take().expect("no such object").object;
            let (budget, amount) = match &object {
                Object::Memory { pages, budget } => {
                    (*budget, Object::<A>::memory_cost(pages.len()))
                }
                Object::Budget {
                    left,
                    total,
                    parent,
                } => {
                    // Everything charged to it holds a reference, so has been
                    // freed and refunded by now.
                    assert_eq!(left, total, "budget destroyed with pages still charged");
                    (*parent, *total)
                }
                _ => (None, 0),
            };
            // Dropping it frees its pages.
            drop(object);
            if let Some(budget) = budget {
                self.refund(budget, amount);
                next = Some(budget);
            }
        }
        gone
    }

    /// Charges `budget` for `cost`, then creates the object `make` returns,
    /// which keeps a reference to the budget. Everything is undone on failure.
    pub fn create_charged(
        &mut self,
        budget: ObjectId,
        cost: usize,
        make: impl FnOnce(ObjectId) -> Option<Object<A>>,
    ) -> Result<ObjectId, ChargeError> {
        if !self.charge(budget, cost) {
            return Err(ChargeError::NoMemory);
        }
        let Some(object) = make(budget) else {
            self.refund(budget, cost);
            return Err(ChargeError::NoMemory);
        };
        let Some(id) = self.create(object) else {
            self.refund(budget, cost);
            return Err(ChargeError::Full);
        };
        self.acquire(budget);
        Ok(id)
    }

    /// Takes `pages` from a budget. False, taking nothing, if it lacks them.
    pub fn charge(&mut self, budget: ObjectId, pages: usize) -> bool {
        match self.get_mut(budget) {
            Some(Object::Budget { left, .. }) if *left >= pages => {
                *left -= pages;
                true
            }
            _ => false,
        }
    }

    pub fn refund(&mut self, budget: ObjectId, pages: usize) {
        if let Some(Object::Budget { left, .. }) = self.get_mut(budget) {
            *left += pages;
        }
    }

    /// What is left in a budget; 0 for anything else.
    pub fn left(&self, budget: ObjectId) -> usize {
        match self.get(budget) {
            Some(Object::Budget { left, .. }) => *left,
            _ => 0,
        }
    }
}
