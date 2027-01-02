//! The calls that hold the world lock only shared (`docs/locking.md`, stage 3):
//! `ALLOCATE` (`allocate`), `CREATE`, `SPLIT`, and the range calls.
//!
//! # What a shared call touches, and why that is safe
//!
//! Besides its caller's capability table, which it holds, and the caller's
//! thread record, which has a lock of its own:
//!
//! | Touched | Guarded by | Against what |
//! |---|---|---|
//! | the budget: `left`, `kernel_left`, its chunks and their places, `room` | the budget's lock, a leaf | other shared calls on the same budget (they serialize, a constant each); an exclusive `DESTROY`, which the world lock keeps out |
//! | an object's reference count | an atomic count | everyone |
//! | `dying` of the budget and its ancestors | read as atomics, under the budget's lock | set only exclusively, so a charge either ends before a `DESTROY` begins, or sees the flag |
//! | the new object's place in a chunk | the budget's lock; the place's bit is set after it is written | readers find only places whose bit is set, and an id reaches only the holder of a counted capability |
//! | a new chunk, a frame of the pool | claimed from the lock-free allocator; tagged after it is written | nobody has its number until it is tagged |
//! | the derivation tree: one new root node | an atomic bitmap claims the node; the location is the caller's table's | every other node and link is changed only exclusively (`&mut Tree`) |
//! | a new endpoint, notification or reply's slot, its count of receivers, and who receives there or holds it (`answerers`) | an atomic bitmap claims the slot; the slot is nobody's until the capability is in the table | the IPC path, which reaches a slot through a capability; exclusive `DELETE`s, which are kept out |
//! | the thread's `making` | its own lock | the thread's core, and exclusive cancellations |
//! | the thread's `work` and the `working` bit | the thread's lock; an atomic | read by the core of the thread |
//! | a domain's address space, regions, charge and its attachments' bindings (`REGION_MAP`, `REGION_UNMAP`, a region fault) | the domain's memory lock (`memory`) | other shared holders; exclusive ones take it too |
//! | the thread's wait for a pager, the list it is on, its `faulted` bit (a region fault) | the thread's, the list's (`waiters`) and the IPC objects' locks; an atomic | a retry on the IPC path, which takes the replier's table and never the world |
//! | capability ids | the core's own counter | nobody |
//!
//! None of these is read by the IPC path without capabilities, which holds
//! only a table and the locks of IPC objects, so a shared call does not wait for
//! it or it for the call, but for tables of one domain.
//!
//! What an exclusive holder sees is whole: it waits for every shared section to
//! end (`world`), so it never sees a half made object, a charge without its
//! chunk's page, or a place whose bit is set but not yet written.
//!
//! **Why no `settle`.** The calls here never remove a capability, thread or
//! object that something waits on, so they leave no fault without a handler;
//! the exclusive form of each, kept for tests (`set_shared_calls`), settles as
//! every exclusive call does.

use super::*;

use crate::world::Shared;

/// A call's hold: the world lock shared and the caller's table, or, in the
/// form tests compare it with, the world lock exclusively and every table.
pub(super) enum Hold<'a, H: Host> {
    Shared {
        /// First, so it is let go first.
        table: Guard<'a, cap::Table>,
        world: Shared<'a, Global<H>>,
        /// Last, so that the hold is counted to the moment the locks are let go.
        _timed: SharedTimed<'a, H>,
    },
    Exclusive(SlowLock<'a, H>),
}

/// A shared section being timed: counted when it is dropped.
pub(super) struct SharedTimed<'a, H: Host> {
    metrics: &'a Metrics,
    core: usize,
    kind: usize,
    waited: Option<u64>,
    since: u64,
    machine: PhantomData<fn() -> H>,
}

impl<H: Host> Drop for SharedTimed<'_, H> {
    fn drop(&mut self) {
        let held = H::now().saturating_sub(self.since);
        self.metrics.shared_lock(self.core, self.kind, self.waited, held);
    }
}

impl<'a, H: Host> Hold<'a, H> {
    /// What the budget locks taken in this hold are counted by; none in the
    /// exclusive form, where they cannot wait.
    pub(super) fn meter(&self) -> Option<Meter<'a>> {
        match self {
            Hold::Shared { _timed, .. } => Some(Meter {
                metrics: _timed.metrics,
                core: _timed.core,
                now: H::now,
            }),
            Hold::Exclusive(_) => None,
        }
    }

    /// The world's state, and domain `d`'s table, which the caller's thread
    /// belongs to.
    pub(super) fn parts(&mut self, d: usize) -> (&Global<H>, &mut cap::Table) {
        match self {
            Hold::Shared { table, world, .. } => (&**world, &mut **table),
            Hold::Exclusive(lock) => (&*lock.guard, &mut *lock.tables[d]),
        }
    }
}

impl<H: Host> Scheduler<H> {
    /// Turns the shared form of `ALLOCATE`, `CREATE`, `SPLIT`, the range
    /// calls, `REGION_MAP`, `REGION_UNMAP`, a region fault and a pager's
    /// retry off, so that they run under the world lock exclusively and every
    /// table, as they once did, or on again. For tests that run both and
    /// compare.
    pub fn set_shared_calls(&self, enabled: bool) {
        self.shared_calls.store(enabled, Relaxed);
    }

    /// The hold for a call of thread `t`, of domain `d`, counted as `kind`
    /// (`metrics::bucket` of the call, or a `LOCK_*`).
    pub(super) fn hold(&self, t: usize, d: usize, kind: usize) -> Hold<'_, H> {
        if !self.shared_calls.load(Relaxed) {
            return Hold::Exclusive(self.lock_slow_for(Some(t), kind));
        }
        let core = H::core();
        let (world, waited) = self.world.shared_timed(core, H::now);
        let timed = SharedTimed {
            metrics: &self.metrics,
            core,
            kind,
            waited,
            since: H::now(),
            machine: PhantomData,
        };
        let table = self.table(d);
        Hold::Shared {
            table,
            world,
            _timed: timed,
        }
    }

    /// What every call does last in the exclusive form: settles what it left
    /// of faults. True if that ended thread `id`, which then has no answer.
    /// Nothing in the shared form.
    pub(super) fn settled(&self, hold: &mut Hold<'_, H>, id: ThreadId) -> bool {
        if let Hold::Exclusive(lock) = hold {
            lock.view().settle();
            return !self.thread(id.slot).is(id);
        }
        false
    }

    /// A new capability to the object `object` is a handle to, which it takes
    /// the count of: the capability holds a reference.
    pub(super) fn new_capability(
        &self,
        g: &Global<H>,
        object: Handle,
        rights: Rights,
    ) -> Capability {
        let (kind, slot) = g.objects.get(object.id()).map_or((Kind::Other, 0), Object::ipc);
        let object = object.keep();
        Capability {
            object,
            rights,
            id: self.next_id(),
            badge: 0,
            kind,
            slot,
        }
    }

    /// Puts `capability`, to a new object, in `slot` of domain `d`'s `table`,
    /// linked to no parent. `slot` was checked free by the call, under the same
    /// hold of the table.
    pub(super) fn install_root(
        &self,
        g: &Global<H>,
        table: &mut cap::Table,
        d: usize,
        slot: usize,
        capability: Capability,
    ) -> Result<(), u64> {
        table.insert_at(slot, capability).map_err(status_of)?;
        g.count_capability(d, &capability);
        g.tree.insert_root(slot_place(d, slot));
        // The object is new, and this is the first capability to it: no other
        // core can reach its list of holders.
        debug_assert!(
            g.objects.holders(capability.object).is_none_or(|list| g.tree.first_holder(list).is_none()),
            "the first capability to a new object"
        );
        g.join_holders(slot_place(d, slot), capability.object);
        Ok(())
    }

    /// Lets go of the reference to `budget` that an allocation or an object's
    /// chunk held.
    pub(super) fn release_budget(&self, g: &Global<H>, meter: Option<Meter<'_>>, budget: ObjectId) {
        g.objects.release_counted(meter, g.objects.reclaim(budget));
    }

    /// Gives an IPC object the slot of its own, which it will be found by.
    /// False if there are no more. The slot is nobody's until its capability
    /// is made, so nothing else touches what it resets here.
    pub(super) fn assign_slot(&self, g: &Global<H>, object: &mut Object<H>) -> bool {
        match object {
            Object::Endpoint(slot) => {
                let Some(taken) = self.endpoint_slots.take() else {
                    return false;
                };
                let taken = taken as Slot;
                *slot = taken;
                g.receivers[usize::from(taken)].store(0, Relaxed);
                g.closed[usize::from(taken)].store(false, Relaxed);
                *self.endpoint(taken) = {
                    let mut endpoint = Endpoint::new();
                    endpoint.set_slot(taken);
                    endpoint
                };
            }
            Object::Notification(slot) => {
                let Some(taken) = self.notification_slots.take() else {
                    return false;
                };
                let taken = taken as Slot;
                *slot = taken;
                *self.notification(taken) = {
                    let mut notification = Notification::new();
                    notification.set_slot(taken);
                    notification
                };
            }
            Object::Reply(slot) => {
                let Some(taken) = self.reply_slots.take() else {
                    return false;
                };
                let taken = taken as Slot;
                *slot = taken;
                *self.reply_object(taken) = {
                    let mut reply = ReplyObject::new();
                    reply.set_slot(taken);
                    reply
                };
            }
            _ => {}
        }
        true
    }

    /// Takes the slot of an endpoint, notification or reply object that is
    /// gone, or never was, back.
    pub(super) fn free_ipc_slot(&self, g: &Global<H>, kind: Kind, slot: Slot) {
        g.answerers.check_unused(kind, slot);
        match kind {
            Kind::Endpoint => {
                let mut endpoint = self.endpoint(slot);
                assert!(endpoint.is_idle(), "an endpoint goes with someone waiting");
                *endpoint = Endpoint::new();
                drop(endpoint);
                self.endpoint_slots.give_back(usize::from(slot));
            }
            Kind::Notification => {
                let mut notification = self.notification(slot);
                assert!(notification.is_idle(), "a notification goes with someone waiting");
                *notification = Notification::new();
                drop(notification);
                self.notification_slots.give_back(usize::from(slot));
            }
            Kind::Reply => {
                let mut reply = self.reply_object(slot);
                assert_eq!(reply.state(), ReplyState::Idle, "a reply goes in use");
                *reply = ReplyObject::new();
                drop(reply);
                self.reply_slots.give_back(usize::from(slot));
            }
            _ => unreachable!("not a pool of IPC objects"),
        }
    }

    /// `CREATE` by thread `t`.
    pub(super) fn create_call(
        &self,
        t: usize,
        slot: u64,
        made: u64,
        destination: u64,
        donating: bool,
    ) -> Flow {
        let id = self.id(t);
        let d = self.domain_of(t);
        let mut hold = self.hold(t, d, metrics::bucket(call::CREATE));
        let meter = hold.meter();
        let (g, table) = hold.parts(d);
        let reply = self.create_object(g, table, meter, d, slot, made, destination, donating);
        if self.settled(&mut hold, id) {
            return Flow::Ended;
        }
        drop(hold);
        self.complete(t, reply)
    }

    /// `SPLIT` by thread `t`.
    pub(super) fn split_call(&self, t: usize, slot: u64, pages: u64, destination: u64) -> Flow {
        let id = self.id(t);
        let d = self.domain_of(t);
        let mut hold = self.hold(t, d, metrics::bucket(call::SPLIT));
        let meter = hold.meter();
        let (g, table) = hold.parts(d);
        let reply = self.split_budget(g, table, meter, d, slot, pages, destination);
        if self.settled(&mut hold, id) {
            return Flow::Ended;
        }
        drop(hold);
        // A budget the call made is the caller's to find in its table.
        self.complete(t, reply)
    }

    /// A new endpoint, notification, reply object or scheduling context, paid
    /// for by the budget in `slot`: it costs no pages of its own, only its share
    /// of a chunk. A reply object's capability has no rights: it is held, not
    /// derived.
    fn create_object(
        &self,
        g: &Global<H>,
        table: &mut cap::Table,
        meter: Option<Meter<'_>>,
        d: usize,
        slot: u64,
        made: u64,
        destination: u64,
        donating: bool,
    ) -> Reply {
        let budget = checked_capability(table, g, slot, rights::SPEND, is_budget::<H>)?.object;
        let (mut object, rights) = match made {
            kind::ENDPOINT => (
                Object::endpoint(),
                rights::SEND | rights::RECEIVE | rights::GRANT,
            ),
            kind::NOTIFICATION => (Object::notification(), rights::SIGNAL | rights::WAIT),
            kind::REPLY => (Object::reply(), 0),
            kind::CONTEXT => (Object::context(), rights::CONTROL),
            _ => return Err(status::INVALID),
        };
        let destination = table.check_free(destination).map_err(status_of)?;
        if !self.assign_slot(g, &mut object) {
            return Err(status::NO_MEMORY);
        }
        let ipc = object.ipc();
        if donating && ipc.0 == Kind::Endpoint {
            self.endpoint(ipc.1).set_donating();
        }
        let object = match g.objects.create_charged_with(meter, budget, 0, |_| Some(object)) {
            Ok(object) => object,
            Err(ChargeError::NoMemory) => {
                if matches!(ipc.0, Kind::Endpoint | Kind::Notification | Kind::Reply) {
                    self.free_ipc_slot(g, ipc.0, ipc.1);
                }
                return Err(status::NO_MEMORY);
            }
        };
        let capability = self.new_capability(g, object, rights);
        // The destination was free (checked above, and the table held since),
        // so the insertion cannot fail after the count is raised.
        g.note_received(&capability);
        self.install_root(g, table, d, destination, capability)?;
        DONE
    }

    /// Moves `pages` from the budget in `slot` to a new budget, given back when
    /// the new one is destroyed.
    fn split_budget(
        &self,
        g: &Global<H>,
        table: &mut cap::Table,
        meter: Option<Meter<'_>>,
        d: usize,
        slot: u64,
        pages: u64,
        destination: u64,
    ) -> Reply {
        let capability = checked_capability(table, g, slot, rights::SPEND, is_budget::<H>)?;
        let pages = usize::try_from(pages).map_err(|_| status::INVALID)?;
        let depth = match g.objects.get(capability.object) {
            Some(&Object::Budget { depth, .. }) => depth,
            _ => return Err(status::NO_CAPABILITY),
        };
        if u64::from(depth) >= abi::budget::MAX_DEPTH {
            return Err(status::FULL);
        }
        let destination = table.check_free(destination).map_err(status_of)?;
        // One hold of the budget's lock: the charge and the new budget.
        let object = g
            .objects
            .split(meter, capability.object, pages)
            .map_err(|ChargeError::NoMemory| status::NO_MEMORY)?;
        let rights = capability.rights | rights::DESTROY;
        let capability = self.new_capability(g, object, rights);
        self.install_root(g, table, d, destination, capability)?;
        DONE
    }

    /// `RANGE_CREATE` by thread `t`.
    pub(super) fn range_create_call(&self, t: usize, args: [u64; WORDS]) -> Flow {
        let id = self.id(t);
        let d = self.domain_of(t);
        let mut hold = self.hold(t, d, metrics::bucket(call::RANGE_CREATE));
        let meter = hold.meter();
        let (g, table) = hold.parts(d);
        let reply = self.make_range(g, table, meter, d, None, args);
        if self.settled(&mut hold, id) {
            return Flow::Ended;
        }
        drop(hold);
        self.complete(t, reply)
    }

    /// `RANGE_DERIVE` by thread `t`.
    pub(super) fn range_derive_call(&self, t: usize, args: [u64; WORDS]) -> Flow {
        let id = self.id(t);
        let d = self.domain_of(t);
        let mut hold = self.hold(t, d, metrics::bucket(call::RANGE_DERIVE));
        let meter = hold.meter();
        let (g, table) = hold.parts(d);
        let reply = self.make_range(g, table, meter, d, Some(args[0]), args);
        if self.settled(&mut hold, id) {
            return Flow::Ended;
        }
        drop(hold);
        self.complete(t, reply)
    }

    /// `RANGE_INFO` by thread `t`.
    pub(super) fn range_info_call(&self, t: usize, args: [u64; WORDS]) -> Flow {
        let id = self.id(t);
        let d = self.domain_of(t);
        let mut hold = self.hold(t, d, metrics::bucket(call::RANGE_INFO));
        let (g, table) = hold.parts(d);
        let reply = range_info(g, table, args[0]);
        if self.settled(&mut hold, id) {
            return Flow::Ended;
        }
        drop(hold);
        self.complete(t, reply)
    }

    /// Makes a root when `parent` is none, or a child inside that capability.
    fn make_range(
        &self,
        g: &Global<H>,
        table: &mut cap::Table,
        meter: Option<Meter<'_>>,
        d: usize,
        parent: Option<u64>,
        args: [u64; WORDS],
    ) -> Reply {
        let (start, blocks, write, destination) = (args[1], args[2], args[3], args[4]);
        let write = match write {
            0 => false,
            1 => true,
            _ => return Err(status::INVALID),
        };
        if !range_fits(start, blocks) {
            return Err(status::INVALID);
        }
        let (budget, origin) = match parent {
            None => {
                let budget = checked_capability(table, g, args[0], rights::SPEND, is_budget::<H>)?.object;
                (budget, 0)
            }
            Some(slot) => {
                let capability = checked_capability(table, g, slot, rights::READ, is_range::<H>)?;
                let id = capability.object;
                let (parent_start, parent_blocks, parent_write, parent_origin) = match g.objects.get(id) {
                    Some(&Object::Range { start, blocks, write, origin }) => (start, blocks, write, origin),
                    _ => return Err(status::NO_CAPABILITY),
                };
                if write && !parent_write {
                    return Err(status::NOT_PERMITTED);
                }
                if !range_covers(parent_start, parent_blocks, start, blocks) {
                    return Err(status::INVALID);
                }
                let budget = g.objects.owner(id).ok_or(status::NO_MEMORY)?;
                let origin = if parent_origin == 0 { pack_origin(id) } else { parent_origin };
                (budget, origin)
            }
        };
        let destination = table.check_free(destination).map_err(status_of)?;
        let object = Object::Range { start, blocks, write, origin };
        let object = g
            .objects
            .create_charged_with(meter, budget, 0, |_| Some(object))
            .map_err(|ChargeError::NoMemory| status::NO_MEMORY)?;
        let capability = self.new_capability(g, object, rights::READ);
        g.note_received(&capability);
        self.install_root(g, table, d, destination, capability)?;
        DONE
    }
}

fn is_range<H: Host>(object: &Object<H>) -> bool {
    matches!(object, Object::Range { .. })
}

/// `start + blocks` does not wrap, and `blocks` is not zero.
fn range_fits(start: u64, blocks: u64) -> bool {
    blocks != 0 && start.checked_add(blocks).is_some()
}

/// `start` and `blocks` name a non-empty range inside the parent.
fn range_covers(parent_start: u64, parent_blocks: u64, start: u64, blocks: u64) -> bool {
    let Some(end) = start.checked_add(blocks) else {
        return false;
    };
    let Some(parent_end) = parent_start.checked_add(parent_blocks) else {
        return false;
    };
    blocks != 0 && start >= parent_start && end <= parent_end
}

fn pack_origin(id: ObjectId) -> u64 {
    (u64::from(id.generation()) << 32) | id.index() as u64
}

fn range_info<H: Host>(g: &Global<H>, table: &cap::Table, slot: u64) -> Reply {
    let capability = checked_capability(table, g, slot, rights::READ, is_range::<H>)?;
    let id = capability.object;
    let Some(&Object::Range { start, blocks, write, origin }) = g.objects.get(id) else {
        return Err(status::NO_CAPABILITY);
    };
    let origin = if origin == 0 { pack_origin(id) } else { origin };
    Ok(Some([status::OK, start, blocks, u64::from(write), origin, 0, 0, 0]))
}
