//! Domain objects: the five calls, what each refuses, what a mapping made in
//! another domain goes with, and how a domain's end is seen.

use super::harness::{OK, Outcome, Rig, failed};
use crate::arch::Arch;
use crate::cap::{ObjectId, rights};
use crate::fake::{Decoded, Fake, decode};
use crate::mm::{PAGE, index};
use crate::object::Object;
use crate::scheduler::{
    BUDGET_SLOT, MAX_DOMAINS, NO_SLOT, NONE, State, Tie, call, domain, status,
};
use crate::space::{USER_BASE, USER_END};
use crate::timer::NEVER;

const BUDGET: usize = 600;
const B: u64 = BUDGET_SLOT as u64;
/// Where the parent's and the child's pages go.
const CODE: u64 = USER_BASE as u64;
const DATA: u64 = USER_BASE as u64 + 0x20_0000;
const STACK_TOP: u64 = USER_BASE as u64 + (1 << 30);
const RO: u64 = abi::access::READ_ONLY;
const RW: u64 = abi::access::READ_WRITE;
const RX: u64 = abi::access::READ_EXECUTE;

/// The parent `p`, with an endpoint (slot 0), a reply object (slot 1) and a
/// notification (slot 2).
struct Parent {
    rig: Rig,
    p: usize,
    budget: ObjectId,
}

fn parent() -> Parent {
    let mut rig = Rig::new(4096);
    let endpoint = rig.endpoint();
    let reply = rig.reply();
    let notification = rig.notification();
    let budget = rig.budget(BUDGET);
    let p = rig.spawn(
        &[
            (endpoint, rights::SEND | rights::RECEIVE | rights::GRANT),
            (reply, 0),
            (notification, rights::SIGNAL | rights::WAIT),
        ],
        budget,
    );
    Parent { rig, p, budget }
}

impl Parent {
    fn create(&mut self) -> u64 {
        self.rig.ok(self.p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1]
    }

    fn allocate(&mut self, pages: u64) -> u64 {
        self.rig.ok(self.p, call::ALLOCATE, [B, pages, 0, 0])[1]
    }

    fn give(&mut self, child: u64, here: u64, there: u64, keep: u64, badge: u64) -> Outcome {
        let args = [child, here, there, keep, badge, 0, 0, 0];
        self.rig.call8(self.p, call::DOMAIN_GIVE, args)
    }

    fn map_into(&mut self, child: u64, memory: u64, address: u64, access: u64) -> Outcome {
        self.rig
            .call(self.p, call::MAP_INTO, [child, memory, address, access])
    }

    /// Puts a capability to the domain in slot `target` of the parent in slot
    /// 0 of `to`, with `keep` of its rights.
    fn give_own(&mut self, target: u64, to: u64, there: u64, keep: u64) -> Outcome {
        self.give(to, target, there, keep, 0)
    }

    /// (state, threads, how) of the domain in slot `child`.
    fn info(&mut self, child: u64) -> (u64, u64, u64) {
        self.rig.ok(self.p, call::DOMAIN_INFO, [child, 0, 0, 0]);
        let [_, state, threads, how, ..] = self.rig.answer(self.p);
        (state, threads, how)
    }

    /// The domain slot the capability in `slot` names.
    fn domain(&self, slot: u64) -> usize {
        let object = self.rig.object_in(self.p, slot).expect("a capability");
        match self.rig.scheduler.global().objects.get(object) {
            Some(&Object::Domain { slot, .. }) => slot,
            _ => panic!("not a domain"),
        }
    }

    /// A thread of `child`, started and taken up by `core`: its slot and the
    /// slot of its capability.
    fn run(&mut self, child: u64, core: usize) -> (usize, u64) {
        let cap = self.rig.ok(self.p, call::THREAD_CREATE, [B, child, 0, 0])[1];
        self.rig
            .ok(self.p, call::THREAD_START, [cap, CODE, STACK_TOP, 5]);
        let object = self.rig.object_in(self.p, cap).unwrap();
        let t = match self.rig.scheduler.global().objects.get(object) {
            Some(&Object::Thread { slot, .. }) => slot,
            _ => panic!("not a thread"),
        };
        let run = self
            .rig
            .world
            .take_run(self.rig.scheduler.id(t))
            .expect("queued by the start");
        assert_eq!(run.domain, self.domain(child));
        assert_eq!(run.context.argument, 5);
        assert!(self.rig.scheduler.admit(run.id(), core).is_some());
        (t, cap)
    }

    /// The leaf entry at `address` in the domain in slot `e`.
    fn page(&self, e: usize, address: u64) -> Option<Decoded> {
        let mut table = self.rig.scheduler.inspect(e, |m| m.space.root())?;
        let mut entry = 0;
        for depth in 0..4 {
            // SAFETY: a page table of a live domain's space, in the fake
            // machine's kernel pool, read while the global lock is held.
            let entries = unsafe { &*(Fake::kernel_virt(table) as *const [u64; 512]) };
            entry = entries[index(address as usize, depth)];
            if entry == 0 {
                return None;
            }
            table = Fake::table_address(entry);
        }
        Some(decode(entry))
    }

    /// Writes `bytes` into the first page of the memory in slot `memory`, as
    /// the program would through a mapping of its own.
    fn write(&mut self, memory: u64, bytes: &[u8]) {
        let object = self.rig.object_in(self.p, memory).unwrap();
        let frame = self
            .rig
            .scheduler
            .global()
            .objects
            .get(object)
            .unwrap()
            .page_address(0);
        Fake::with_window(0, frame, |page| {
            // SAFETY: the window maps the whole frame, and `bytes` is shorter.
            unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), page, bytes.len()) }
        });
    }

    fn read(&self, e: usize, address: u64, out: &mut [u8]) -> bool {
        let read = self.rig.scheduler.inspect(e, |m| m.space.read(address as usize, out));
        read.unwrap_or(false)
    }
}

#[test]
fn a_new_domain_is_empty_and_paid_for() {
    let mut t = parent();
    let left = t.rig.left(t.budget);
    let child = t.create();
    assert_eq!(
        t.rig.rights_in(t.p, child),
        Some(rights::CONTROL | rights::READ)
    );
    let e = t.domain(child);
    assert_ne!(e, t.rig.domain(t.p));
    for slot in 0..crate::cap::SLOTS as u64 {
        assert!(t.rig.scheduler.capability_of(e, slot).is_none());
    }
    // Its root table; its object shares the chunk the parent's memory is in.
    assert_eq!(left - t.rig.left(t.budget), 1);
    assert_eq!(t.info(child), (domain::state::RUNNING, 0, domain::how::NONE));
    assert_eq!(t.rig.world.started().last(), Some(&e));
    t.rig.check();
}

#[test]
fn what_create_refuses() {
    let mut t = parent();
    let p = t.p;
    assert_eq!(
        t.rig.call(p, call::DOMAIN_CREATE, [20, 0, 0, 0]),
        failed(status::NO_CAPABILITY)
    );
    assert_eq!(
        t.rig.call(p, call::DOMAIN_CREATE, [0, 0, 0, 0]),
        failed(status::NO_CAPABILITY)
    );
    let spend = t.rig.ok(p, call::DERIVE, [B, 0, 0, 0])[1];
    assert_eq!(
        t.rig.call(p, call::DOMAIN_CREATE, [spend, 0, 0, 0]),
        failed(status::NOT_PERMITTED)
    );
    // A budget of one page pays for the root table and not for the object:
    // nothing is kept of either.
    let tiny = t.rig.ok(p, call::SPLIT, [B, 1, 0, 0])[1];
    let used = t.rig.frames_used();
    assert_eq!(
        t.rig.call(p, call::DOMAIN_CREATE, [tiny, 0, 0, 0]),
        failed(status::NO_MEMORY)
    );
    assert_eq!(t.rig.frames_used(), used);
    t.rig.check();
    // Every domain slot taken.
    let mut made = 0;
    let refused = loop {
        match t.rig.call(p, call::DOMAIN_CREATE, [B, 0, 0, 0]) {
            Outcome::Reply([status::OK, ..]) => made += 1,
            other => break other,
        }
    };
    assert_eq!(made, MAX_DOMAINS - 1);
    assert_eq!(refused, failed(status::NO_MEMORY));
    // A full table.
    while matches!(
        t.rig.call(p, call::DERIVE, [0, rights::ALL, 0, 0]),
        Outcome::Reply([status::OK, ..])
    ) {}
    assert_eq!(
        t.rig.call(p, call::DOMAIN_CREATE, [B, 0, 0, 0]),
        failed(status::OCCUPIED)
    );
    t.rig.check();
}

#[test]
fn every_call_on_a_domain_needs_a_domain_capability_with_its_right() {
    let mut t = parent();
    let p = t.p;
    let child = t.create();
    let memory = t.allocate(1);
    let read = t.rig.ok(p, call::DERIVE, [child, rights::READ, 0, 0])[1];
    let control = t.rig.ok(p, call::DERIVE, [child, rights::CONTROL, 0, 0])[1];
    for (slot, expected) in [
        (read, status::NOT_PERMITTED),
        (0, status::NO_CAPABILITY),
        (memory, status::NO_CAPABILITY),
        (20, status::NO_CAPABILITY),
        (u64::MAX, status::NO_CAPABILITY),
    ] {
        assert_eq!(t.give(slot, 0, 0, rights::SEND, 0), failed(expected));
        assert_eq!(t.map_into(slot, memory, DATA, RO), failed(expected));
        assert_eq!(
            t.rig.call(p, call::DOMAIN_END, [slot, 0, 0, 0]),
            failed(expected)
        );
        assert_eq!(
            t.rig.call(p, call::THREAD_CREATE, [B, slot, 0, 0]),
            failed(expected)
        );
    }
    assert_eq!(
        t.rig.call(p, call::DOMAIN_INFO, [control, 0, 0, 0]),
        failed(status::NOT_PERMITTED)
    );
    assert_eq!(
        t.rig.call(p, call::DOMAIN_INFO, [0, 0, 0, 0]),
        failed(status::NO_CAPABILITY)
    );
    assert_eq!(t.info(read).0, domain::state::RUNNING);
    assert_eq!(t.map_into(control, memory, DATA, RO), Outcome::Reply(OK));
    t.rig.check();
}

#[test]
fn what_give_gives_and_refuses() {
    let mut t = parent();
    let p = t.p;
    let child = t.create();
    let e = t.domain(child);
    // Never more rights than the source has, nor than asked.
    assert_eq!(t.give(child, 2, 5, rights::ALL, 0), Outcome::Reply(OK));
    let given = t.rig.scheduler.capability_of(e, 5).unwrap();
    assert_eq!(given.rights, rights::SIGNAL | rights::WAIT);
    assert_eq!(t.give(child, 0, 0, rights::SEND, 7), Outcome::Reply(OK));
    let endpoint = t.rig.scheduler.capability_of(e, 0).unwrap();
    assert_eq!((endpoint.rights, endpoint.badge), (rights::SEND, 7));
    // A badge is set once.
    let badged = t.rig.ok(p, call::DERIVE, [0, rights::SEND, 3, 0])[1];
    assert_eq!(
        t.give(child, badged, 1, rights::SEND, 4),
        failed(status::NOT_PERMITTED)
    );
    assert_eq!(t.give(child, badged, 1, rights::SEND, 0), Outcome::Reply(OK));
    assert_eq!(t.rig.scheduler.capability_of(e, 1).unwrap().badge, 3);
    // A reply object, an empty source, a slot that is taken or is none.
    assert_eq!(t.give(child, 1, 2, 0, 0), failed(status::NOT_PERMITTED));
    assert_eq!(t.give(child, 20, 2, 0, 0), failed(status::NO_CAPABILITY));
    assert_eq!(t.give(child, 0, 5, 0, 0), failed(status::OCCUPIED));
    assert_eq!(t.give(child, 0, abi::SLOTS as u64, 0, 0), failed(status::INVALID));
    assert_eq!(t.give(child, 0, NO_SLOT, 0, 0), failed(status::INVALID));
    assert_eq!(t.rig.scheduler.metrics().domain_setup(e), (0, 3));
    // What was given descends from the source: revoking takes it back.
    t.rig.ok(p, call::REVOKE, [2, 0, 0, 0]);
    assert!(t.rig.scheduler.capability_of(e, 5).is_none());
    assert!(t.rig.scheduler.capability_of(e, 0).is_some());
    t.rig.check();
}

#[test]
fn map_into_gives_the_access_asked_for_and_never_write_with_execute() {
    let mut t = parent();
    let child = t.create();
    let e = t.domain(child);
    let memory = t.allocate(2);
    t.write(memory, b"code");
    let synced = t.rig.world.synced().len();
    assert_eq!(t.map_into(child, memory, CODE, RX), Outcome::Reply(OK));
    assert_eq!(
        t.rig.world.synced().len(),
        synced + 2,
        "each executable page is synchronised"
    );
    assert_eq!(t.map_into(child, memory, DATA, RW), Outcome::Reply(OK));
    assert_eq!(
        t.map_into(child, memory, DATA + 0x10_0000, RO),
        Outcome::Reply(OK)
    );
    assert_eq!(t.rig.world.synced().len(), synced + 2);
    for (address, writable, executable) in [
        (CODE, false, true),
        (DATA, true, false),
        (DATA + 0x10_0000, false, false),
    ] {
        let page = t.page(e, address).expect("mapped");
        assert!(page.user);
        assert_eq!((page.writable, page.executable), (writable, executable));
    }
    let mut out = [0; 4];
    assert!(t.read(e, CODE, &mut out));
    assert_eq!(&out, b"code");
    // The parent's own space got nothing.
    assert!(!t.rig.can_read(t.p, DATA as usize));
    assert_eq!(t.rig.scheduler.metrics().domain_setup(e), (3, 0));
    t.rig.check();
}

#[test]
fn what_map_into_refuses() {
    let mut t = parent();
    let p = t.p;
    let child = t.create();
    let memory = t.allocate(2);
    for access in [
        0,
        rights::WRITE,
        rights::EXECUTE,
        rights::READ | rights::WRITE | rights::EXECUTE,
        rights::READ | rights::SEND,
        u64::MAX,
    ] {
        assert_eq!(
            t.map_into(child, memory, DATA, access),
            failed(status::INVALID),
            "{access:#x}"
        );
    }
    // No more than the capability has.
    let ro = t.rig.ok(p, call::DERIVE, [memory, rights::READ, 0, 0])[1];
    assert_eq!(t.map_into(child, ro, DATA, RW), failed(status::NOT_PERMITTED));
    assert_eq!(t.map_into(child, ro, DATA, RX), failed(status::NOT_PERMITTED));
    let none = t.rig.ok(p, call::DERIVE, [memory, rights::WRITE, 0, 0])[1];
    assert_eq!(t.map_into(child, none, DATA, RO), failed(status::NOT_PERMITTED));
    // Not memory.
    assert_eq!(t.map_into(child, 0, DATA, RO), failed(status::NO_CAPABILITY));
    for address in [
        0,
        DATA + 1,
        USER_BASE as u64 - PAGE as u64,
        USER_END as u64 - PAGE as u64,
        USER_END as u64,
        u64::MAX - 4095,
    ] {
        assert_eq!(
            t.map_into(child, memory, address, RO),
            failed(status::BAD_ADDRESS),
            "{address:#x}"
        );
    }
    assert_eq!(t.map_into(child, memory, DATA, RO), Outcome::Reply(OK));
    // Taken, partly: nothing of the refused mapping stays.
    assert_eq!(
        t.map_into(child, memory, DATA - PAGE as u64, RO),
        failed(status::BAD_ADDRESS)
    );
    let e = t.domain(child);
    assert!(t.page(e, DATA - PAGE as u64).is_none());
    // There is no most number of mappings: the child's budget pays for each
    // record, and that is the limit (`tests/mapping.rs`).
    for k in 1..100 {
        let at = DATA + k * 2 * PAGE as u64;
        assert_eq!(t.map_into(child, memory, at, RO), Outcome::Reply(OK), "{k}");
    }
    t.rig.check();
}

#[test]
fn page_tables_in_the_child_come_out_of_the_childs_budget() {
    let mut t = parent();
    let p = t.p;
    // The root table and the object's chunk, and one page to spare.
    let tiny = t.rig.ok(p, call::SPLIT, [B, 3, 0, 0])[1];
    let child = t.rig.ok(p, call::DOMAIN_CREATE, [tiny, 0, 0, 0])[1];
    let memory = t.allocate(1);
    let used = t.rig.frames_used();
    let left = t.rig.left(t.budget);
    assert_eq!(t.map_into(child, memory, DATA, RO), failed(status::NO_MEMORY));
    assert_eq!(t.rig.left(t.budget), left, "the mapper's budget is not drawn on");
    // The tables made on the way stay, and are charged.
    assert!(t.rig.frames_used() <= used + 1);
    t.rig.check();
}

#[test]
fn a_mapping_in_another_domain_outlives_delete_and_goes_with_revoke() {
    let mut t = parent();
    let p = t.p;
    let child = t.create();
    let e = t.domain(child);
    // Through a capability derived from one that is kept.
    let memory = t.allocate(1);
    let object = t.rig.object_in(p, memory).unwrap();
    t.write(memory, b"kept");
    let derived = t.rig.ok(p, call::DERIVE, [memory, rights::ALL, 0, 0])[1];
    assert_eq!(t.map_into(child, derived, DATA, RO), Outcome::Reply(OK));
    t.rig.ok(p, call::DELETE, [derived, 0, 0, 0]);
    let mut out = [0; 4];
    assert!(t.read(e, DATA, &mut out), "DELETE leaves the child's mapping");
    let tie = |t: &Parent| {
        t.rig.scheduler.mappings(e).first().map(|m| m.tie)
    };
    let id = t.rig.scheduler.capability_of(t.rig.domain(p), memory).unwrap().id;
    assert_eq!(tie(&t), Some(Tie::Derived(Some(id))));
    // Revoking an ancestor removes it, and no core keeps it.
    let unmapped = t.rig.world.unmapped().len();
    t.rig.ok(p, call::REVOKE, [memory, 0, 0, 0]);
    assert!(!t.read(e, DATA, &mut out));
    assert_eq!(t.rig.world.unmapped().len(), unmapped + 1);
    assert_eq!(t.rig.world.unmapped().last().unwrap().0, e);
    assert_eq!(tie(&t), None);
    // With its last capability gone, the mapping alone keeps the memory.
    assert_eq!(t.map_into(child, memory, DATA, RO), Outcome::Reply(OK));
    t.rig.ok(p, call::DELETE, [memory, 0, 0, 0]);
    assert!(t.rig.exists(object));
    assert!(t.read(e, DATA, &mut out));
    assert_eq!(&out, b"kept");
    t.rig.check();
    t.rig.ok(p, call::DOMAIN_END, [child, 0, 0, 0]);
    assert!(!t.rig.exists(object), "and it goes with the domain");
    t.rig.check();
}

#[test]
fn a_child_keeps_its_memory_when_its_parent_exits() {
    let mut t = parent();
    let p = t.p;
    let child = t.create();
    let e = t.domain(child);
    let memory = t.allocate(1);
    t.write(memory, b"stay");
    assert_eq!(t.map_into(child, memory, DATA, RO), Outcome::Reply(OK));
    assert_eq!(t.rig.call(p, call::EXIT, [0; 4]), Outcome::Ended);
    let mut out = [0; 4];
    assert!(t.read(e, DATA, &mut out));
    assert_eq!(&out, b"stay");
}

/// However many mappings a hold removes from a domain, it makes one
/// shootdown, and makes it before it frees what they mapped.
#[test]
fn a_hold_shoots_a_domain_down_once_and_before_it_frees() {
    let mut t = parent();
    let p = t.p;
    let memory = t.allocate(1);
    for n in 0..3 {
        t.rig.ok(p, call::MAP, [memory, DATA + n * 4096, 0, 0]);
    }
    let shots = t.rig.world.unmapped().len();
    let free = t.rig.world.free_count();
    // The only capability: the mappings go, and then the memory.
    t.rig.ok(p, call::DELETE, [memory, 0, 0, 0]);
    assert_eq!(t.rig.world.unmapped().len(), shots + 1);
    assert_eq!(t.rig.world.free_count(), free + 1);
    assert_eq!(t.rig.world.free_at_unmaps().last(), Some(&free), "freed before the shootdown");
    t.rig.check();
}

/// There is no unmap call: the loader copies through a derived capability and
/// deletes it, which must unmap and free the address.
#[test]
fn deleting_the_derived_capability_a_parent_mapped_through_unmaps_it() {
    let mut t = parent();
    let p = t.p;
    let memory = t.allocate(1);
    for round in 0..40 {
        let derived = t.rig.ok(p, call::DERIVE, [memory, rights::ALL, 0, 0])[1];
        t.rig.ok(p, call::MAP, [derived, DATA, 0, 0]);
        assert!(t.rig.can_read(p, DATA as usize), "round {round}");
        let unmapped = t.rig.world.unmapped().len();
        t.rig.ok(p, call::DELETE, [derived, 0, 0, 0]);
        assert!(!t.rig.can_read(p, DATA as usize));
        assert_eq!(t.rig.world.unmapped().len(), unmapped + 1);
    }
    // And the same through MAP_INTO of the caller's own domain.
    let child = t.create();
    t.rig.ok(p, call::MAP, [memory, DATA, 0, 0]);
    assert_eq!(t.map_into(child, memory, DATA, RW), Outcome::Reply(OK));
    t.rig.ok(p, call::DELETE, [memory, 0, 0, 0]);
    assert!(!t.rig.can_read(p, DATA as usize));
    assert!(t.page(t.domain(child), DATA).is_some());
    t.rig.check();
}

#[test]
fn a_parent_builds_a_child_that_calls_back() {
    let mut t = parent();
    let p = t.p;
    let child = t.create();
    let e = t.domain(child);
    // A segment of the image, written through a mapping that is then removed.
    let code = t.allocate(1);
    let window = t.rig.ok(p, call::DERIVE, [code, rights::ALL, 0, 0])[1];
    t.rig.ok(p, call::MAP, [window, DATA, 0, 0]);
    t.write(code, b"code");
    t.rig.ok(p, call::DELETE, [window, 0, 0, 0]);
    assert_eq!(t.map_into(child, code, CODE, RX), Outcome::Reply(OK));
    t.rig.ok(p, call::DELETE, [code, 0, 0, 0]);
    // A stack.
    let stack = t.allocate(4);
    let base = STACK_TOP - 4 * PAGE as u64;
    assert_eq!(t.map_into(child, stack, base, RW), Outcome::Reply(OK));
    t.rig.ok(p, call::DELETE, [stack, 0, 0, 0]);
    // What it starts with: a way to call, and a budget.
    assert_eq!(t.give(child, 0, 0, rights::SEND, 9), Outcome::Reply(OK));
    assert_eq!(t.give(child, B, B, rights::SPEND, 0), Outcome::Reply(OK));
    let (c, thread) = t.run(child, 1);
    assert_eq!(t.info(child), (domain::state::RUNNING, 1, domain::how::NONE));
    assert_eq!(t.rig.scheduler.domain_of(c), e);
    // It calls its parent, which answers.
    let receive = [1 << 16, 0, NONE, NEVER];
    assert_eq!(t.rig.call(p, call::RECEIVE, receive), Outcome::Blocked);
    let message = [0, 42, NONE, NEVER, 11, 0, 0, 0];
    assert_eq!(t.rig.call8(c, call::CALL, message), Outcome::Blocked);
    assert_eq!(t.rig.woken(p), Some([status::OK, 42 | 1 << 33, NONE]));
    let [_, _, _, badge, word, ..] = t.rig.answer(p);
    assert_eq!((badge, word), (9, 11));
    t.rig.ok(p, call::REPLY, [1, 43, NONE, 0]);
    assert_eq!(t.rig.woken(c), Some([status::OK, 43, NONE]));
    // It uses the budget it was given, and maps for itself.
    let memory = t.rig.ok(c, call::ALLOCATE, [B, 1, 0, 0])[1];
    t.rig.ok(c, call::MAP, [memory, DATA, 0, 0]);
    t.rig.check();
    // Its exit is seen by its parent, and everything goes back.
    assert_eq!(t.rig.call(c, call::EXIT, [0; 4]), Outcome::Ended);
    assert_eq!(t.info(child), (domain::state::ENDED, 0, domain::how::EXIT));
    assert_eq!(
        t.rig.call(p, call::THREAD_START, [thread, CODE, STACK_TOP, 0]),
        failed(status::GONE)
    );
    t.rig.ok(p, call::DELETE, [thread, 0, 0, 0]);
    t.rig.ok(p, call::DELETE, [child, 0, 0, 0]);
    // The budget has back all but the chunk that may still hold its budget
    // objects; nothing of the child's is left.
    assert!(t.rig.scheduler.global().domains[e].is_none());
    t.rig.check();
}

#[test]
fn ending_a_running_child_waits_for_its_core_and_refuses_changes_meanwhile() {
    let mut t = parent();
    let p = t.p;
    let child = t.create();
    let e = t.domain(child);
    let memory = t.allocate(1);
    let (c, thread) = t.run(child, 2);
    let stopped = t.rig.ok(p, call::THREAD_CREATE, [B, child, 0, 0])[1];
    t.rig.world.take_kicks();
    t.rig.ok(p, call::DOMAIN_END, [child, 0, 0, 0]);
    assert_eq!(t.rig.world.take_kicks(), [2]);
    assert!(t.rig.alive(c), "still held by its core");
    assert_eq!(t.info(child), (domain::state::ENDING, 1, domain::how::ENDED));
    assert_eq!(t.map_into(child, memory, DATA, RO), failed(status::GONE));
    assert_eq!(t.give(child, 0, 0, rights::SEND, 0), failed(status::GONE));
    for (number, args) in [
        (call::THREAD_CREATE, [B, child, 0, 0]),
        (call::DOMAIN_END, [child, 0, 0, 0]),
        (call::THREAD_START, [stopped, CODE, STACK_TOP, 0]),
        (call::THREAD_START, [thread, CODE, STACK_TOP, 0]),
    ] {
        let expected = if args[0] == thread {
            // It is not stopped: it was started, and has not ended yet.
            status::INVALID
        } else {
            status::GONE
        };
        assert_eq!(t.rig.call(p, number, args), failed(expected), "{number}");
    }
    // Its core takes the kick.
    assert!(!t.rig.scheduler.interrupted(t.rig.scheduler.id(c)));
    assert!(!t.rig.alive(c));
    assert!(t.rig.scheduler.global().domains[e].is_none());
    assert_eq!(t.info(child), (domain::state::ENDED, 0, domain::how::ENDED));
    assert!(t.rig.world.log().iter().any(|l| l == "child ended by another"));
    let metrics = t.rig.scheduler.metrics();
    assert_eq!(metrics.domains_ended(domain::how::ENDED), 1);
    assert_eq!(metrics.domains_created(), 2);
    t.rig.check();
}

#[test]
fn ending_a_blocked_child_frees_it_at_once() {
    let mut t = parent();
    let p = t.p;
    let child = t.create();
    let e = t.domain(child);
    assert_eq!(t.give(child, 2, 0, rights::WAIT, 0), Outcome::Reply(OK));
    let (c, _) = t.run(child, 1);
    assert_eq!(t.rig.call(c, call::WAIT, [0, 0, 0, NEVER]), Outcome::Blocked);
    assert!(matches!(t.rig.state(c), State::Waiting(_)));
    t.rig.ok(p, call::DOMAIN_END, [child, 0, 0, 0]);
    assert!(!t.rig.alive(c));
    assert!(t.rig.scheduler.global().domains[e].is_none());
    assert_eq!(t.info(child), (domain::state::ENDED, 0, domain::how::ENDED));
    // Nobody is left waiting.
    t.rig.ok(p, call::SIGNAL, [2, 0, 0, 0]);
    assert!(!t.rig.is_woken(p));
    t.rig.check();
}

#[test]
fn info_says_how_each_end_came() {
    let mut t = parent();
    let p = t.p;
    let exited = t.create();
    let (c, _) = t.run(exited, 1);
    assert_eq!(t.rig.call(c, call::EXIT, [0; 4]), Outcome::Ended);
    let faulted = t.create();
    let (c, _) = t.run(faulted, 1);
    assert_eq!(t.rig.fault(c), Outcome::Ended);
    let last = t.create();
    let (c, _) = t.run(last, 1);
    assert_eq!(t.rig.call(c, call::THREAD_EXIT, [0; 4]), Outcome::Ended);
    let ended = t.create();
    t.rig.ok(p, call::DOMAIN_END, [ended, 0, 0, 0]);
    for (child, how) in [
        (exited, domain::how::EXIT),
        (faulted, domain::how::FAULT),
        (last, domain::how::LAST_THREAD),
        (ended, domain::how::ENDED),
    ] {
        assert_eq!(t.info(child), (domain::state::ENDED, 0, how));
    }
    let metrics = t.rig.scheduler.metrics();
    for how in [
        domain::how::EXIT,
        domain::how::FAULT,
        domain::how::LAST_THREAD,
        domain::how::ENDED,
    ] {
        assert_eq!(metrics.domains_ended(how), 1);
    }
    t.rig.check();
}

#[test]
fn a_capability_to_an_ended_domain_does_not_name_the_next_one() {
    let mut t = parent();
    let p = t.p;
    let memory = t.allocate(1);
    let old = t.create();
    let e = t.domain(old);
    t.rig.ok(p, call::DOMAIN_END, [old, 0, 0, 0]);
    let new = t.create();
    assert_eq!(t.domain(new), e, "the slot is used again");
    assert_eq!(t.map_into(old, memory, DATA, RO), failed(status::GONE));
    assert_eq!(t.give(old, 0, 0, rights::SEND, 0), failed(status::GONE));
    assert_eq!(
        t.rig.call(p, call::THREAD_CREATE, [B, old, 0, 0]),
        failed(status::GONE)
    );
    assert_eq!(
        t.rig.call(p, call::DOMAIN_END, [old, 0, 0, 0]),
        failed(status::GONE)
    );
    assert_eq!(t.info(old), (domain::state::ENDED, 0, domain::how::ENDED));
    assert_eq!(t.info(new), (domain::state::RUNNING, 0, domain::how::NONE));
    assert!(t.page(e, DATA).is_none());
    t.rig.check();
}

#[test]
fn ending_your_own_domain_through_a_capability_is_exit() {
    let mut t = parent();
    let p = t.p;
    let child = t.create();
    let e = t.domain(child);
    // The child is given the capability to itself.
    assert_eq!(t.give(child, child, 0, rights::ALL, 0), Outcome::Reply(OK));
    let (c, _) = t.run(child, 1);
    let (other, _) = t.run(child, 2);
    t.rig.world.take_kicks();
    assert_eq!(t.rig.call(c, call::DOMAIN_END, [0, 0, 0, 0]), Outcome::Ended);
    assert!(!t.rig.alive(c));
    assert_eq!(t.rig.world.take_kicks(), [2]);
    assert_eq!(t.info(child), (domain::state::ENDING, 1, domain::how::EXIT));
    assert!(!t.rig.scheduler.interrupted(t.rig.scheduler.id(other)));
    assert!(t.rig.scheduler.global().domains[e].is_none());
    assert_eq!(t.info(child), (domain::state::ENDED, 0, domain::how::EXIT));
    assert_eq!(t.rig.call(p, call::DOMAIN_END, [child, 0, 0, 0]), failed(status::GONE));
    t.rig.check();
}

#[test]
fn domains_are_a_feature_of_the_abi() {
    assert_eq!(abi::feature::ALL & abi::feature::DOMAINS, abi::feature::DOMAINS);
    assert_eq!(
        [
            call::DOMAIN_CREATE,
            call::DOMAIN_GIVE,
            call::MAP_INTO,
            call::DOMAIN_END,
            call::DOMAIN_INFO
        ],
        [24, 25, 26, 27, 28]
    );
}

#[test]
fn a_domain_takes_the_name_it_is_given_if_it_is_plain() {
    let long = abi::pack_name("a_name-of-16byte");
    for (words, expected) in [
        (abi::pack_name("lodger"), "lodger"),
        (long, "a_name-of-16byte"),
        // Nothing, a space, bytes past the end, and words that are no text.
        ([0, 0], "child"),
        (abi::pack_name("echo exited"), "child"),
        (abi::pack_name("a\0b"), "child"),
        ([u64::MAX, 7], "child"),
    ] {
        let mut t = parent();
        let p = t.p;
        let child = t.rig.ok(p, call::DOMAIN_CREATE, [B, words[0], words[1], 0])[1];
        t.rig.ok(p, call::DOMAIN_END, [child, 0, 0, 0]);
        let line = format!("{expected} ended by another");
        assert!(t.rig.world.log().iter().any(|l| *l == line), "{words:x?}");
    }
}

/// What notification slot 2 of the parent has collected: its bits, or none.
fn collected(t: &mut Parent) -> u64 {
    let now = t.rig.world.now();
    match t.rig.call8(t.p, call::WAIT, [2, 0, 0, now, 0, 0, 0, 0]) {
        Outcome::Reply([_, bits, _]) => bits,
        other => {
            assert_eq!(other, failed(status::TIMED_OUT));
            0
        }
    }
}

#[test]
fn a_domains_end_signals_once_and_only_when_it_has_ended() {
    let mut t = parent();
    let p = t.p;
    let child = t.create();
    let (c, _) = t.run(child, 1);
    t.rig.ok(p, call::DOMAIN_NOTIFY, [child, 2, 0b101, 0]);
    // Ending it waits for its core: not ended yet, so not told.
    t.rig.ok(p, call::DOMAIN_END, [child, 0, 0, 0]);
    assert_eq!(t.info(child).0, domain::state::ENDING);
    assert_eq!(collected(&mut t), 0);
    // Its core takes the kick, the domain is freed, and the end is told.
    assert!(!t.rig.scheduler.interrupted(t.rig.scheduler.id(c)));
    assert_eq!(t.info(child).0, domain::state::ENDED);
    assert_eq!(collected(&mut t), 0b101);
    // Spent: nothing a second time.
    assert_eq!(collected(&mut t), 0);
    t.rig.check();
}

#[test]
fn an_end_is_told_to_one_who_asks_late_and_to_a_waiter() {
    let mut t = parent();
    let p = t.p;
    // Registered after the end, also when the slot has been used again.
    let old = t.create();
    t.rig.ok(p, call::DOMAIN_END, [old, 0, 0, 0]);
    let new = t.create();
    t.rig.ok(p, call::DOMAIN_NOTIFY, [old, 2, 0b10, 0]);
    assert_eq!(collected(&mut t), 0b10);
    // The domain that took the slot is no part of it.
    t.rig.ok(p, call::DOMAIN_END, [new, 0, 0, 0]);
    assert_eq!(collected(&mut t), 0);
    // A thread waiting on the notification wakes with the bits.
    let watched = t.create();
    t.rig.ok(p, call::DOMAIN_NOTIFY, [watched, 2, 1, 0]);
    let waiter = t.create();
    assert_eq!(t.give(waiter, 2, 0, rights::WAIT, 0), Outcome::Reply(OK));
    let (w, _) = t.run(waiter, 1);
    assert_eq!(t.rig.call(w, call::WAIT, [0, 0, 0, NEVER]), Outcome::Blocked);
    t.rig.ok(p, call::DOMAIN_END, [watched, 0, 0, 0]);
    assert!(t.rig.is_woken(w));
    // A notification destroyed first is told nothing, and harms nothing.
    let other = t.rig.ok(p, call::CREATE, [B, abi::kind::NOTIFICATION, 0, 0])[1];
    let doomed = t.create();
    t.rig.ok(p, call::DOMAIN_NOTIFY, [doomed, other, 1, 0]);
    t.rig.ok(p, call::DELETE, [other, 0, 0, 0]);
    t.rig.ok(p, call::DOMAIN_END, [doomed, 0, 0, 0]);
    t.rig.check();
}

#[test]
fn domain_notify_checks_its_rights_bits_and_kinds_and_can_be_taken_back() {
    let mut t = parent();
    let p = t.p;
    let child = t.create();
    let reader = t.rig.ok(p, call::DERIVE, [child, rights::READ, 0, 0])[1];
    let badged = t.rig.ok(p, call::DERIVE, [2, rights::SIGNAL, 2, 0])[1];
    let waiting = t.rig.ok(p, call::DERIVE, [2, rights::WAIT, 0, 0])[1];
    for (args, status) in [
        ([child, 2, 0, 0], status::INVALID),
        ([reader, 2, 1, 0], status::NOT_PERMITTED),
        ([child, badged, 1, 0], status::NOT_PERMITTED),
        ([child, waiting, 1, 0], status::NOT_PERMITTED),
        ([2, 2, 1, 0], status::NO_CAPABILITY),
        ([child, child, 1, 0], status::NO_CAPABILITY),
        ([child, 40, 1, 0], status::NO_CAPABILITY),
    ] {
        assert_eq!(t.rig.call(p, call::DOMAIN_NOTIFY, args), failed(status), "{args:?}");
    }
    t.rig.ok(p, call::DOMAIN_NOTIFY, [child, badged, 2, 0]);
    // One registration a domain: the next replaces it; NONE takes it back.
    t.rig.ok(p, call::DOMAIN_NOTIFY, [child, 2, 8, 0]);
    t.rig.ok(p, call::DOMAIN_NOTIFY, [child, 2, 4, 0]);
    t.rig.ok(p, call::DOMAIN_NOTIFY, [child, NONE, 0, 0]);
    t.rig.ok(p, call::DOMAIN_END, [child, 0, 0, 0]);
    assert_eq!(collected(&mut t), 0);
    t.rig.check();
}

#[test]
fn a_registration_lapses_with_the_domain_that_made_it() {
    let mut t = parent();
    let p = t.p;
    let target = t.create();
    let watcher = t.create();
    // The watcher gets a capability to the target (its slot 0) and to the
    // notification (its slot 1), and registers on the target.
    assert_eq!(t.give_own(target, watcher, 0, rights::CONTROL), Outcome::Reply(OK));
    assert_eq!(t.give(watcher, 2, 1, rights::SIGNAL, 0), Outcome::Reply(OK));
    let (c, _) = t.run(watcher, 1);
    t.rig.ok(c, call::DOMAIN_NOTIFY, [0, 1, 1, 0]);
    assert_eq!(t.rig.call(c, call::EXIT, [0; 4]), Outcome::Ended);
    t.rig.ok(p, call::DOMAIN_END, [target, 0, 0, 0]);
    assert_eq!(t.info(target).0, domain::state::ENDED);
    assert_eq!(collected(&mut t), 0);
    // And a notification that is gone is no matter: the slot is reused.
    let again = t.create();
    t.rig.ok(p, call::DOMAIN_NOTIFY, [again, 2, 1, 0]);
    t.rig.ok(p, call::DOMAIN_END, [again, 0, 0, 0]);
    assert_eq!(collected(&mut t), 1);
    t.rig.check();
}

#[test]
fn another_holder_cannot_replace_or_clear_a_registration_until_its_owner_ends() {
    let mut t = parent();
    let p = t.p;
    let target = t.create();
    let owner = t.create();
    assert_eq!(t.give_own(target, owner, 0, rights::CONTROL), Outcome::Reply(OK));
    assert_eq!(t.give(owner, 2, 1, rights::SIGNAL, 0), Outcome::Reply(OK));
    let (c, _) = t.run(owner, 1);
    t.rig.ok(c, call::DOMAIN_NOTIFY, [0, 1, 1, 0]);
    // The parent also holds CONTROL of the target, and is refused.
    for args in [[target, 2, 4, 0], [target, NONE, 0, 0]] {
        assert_eq!(t.rig.call(p, call::DOMAIN_NOTIFY, args), failed(status::NOT_PERMITTED));
    }
    // The owner replaces and clears its own, and sets it again.
    t.rig.ok(c, call::DOMAIN_NOTIFY, [0, 1, 2, 0]);
    t.rig.ok(c, call::DOMAIN_NOTIFY, [0, NONE, 0, 0]);
    t.rig.ok(c, call::DOMAIN_NOTIFY, [0, 1, 8, 0]);
    assert_eq!(
        t.rig.call(p, call::DOMAIN_NOTIFY, [target, 2, 4, 0]),
        failed(status::NOT_PERMITTED)
    );
    // Its owner ends: the slot is free for the parent, whose bits come.
    assert_eq!(t.rig.call(c, call::EXIT, [0; 4]), Outcome::Ended);
    t.rig.ok(p, call::DOMAIN_NOTIFY, [target, 2, 4, 0]);
    t.rig.ok(p, call::DOMAIN_END, [target, 0, 0, 0]);
    assert_eq!(collected(&mut t), 4);
    t.rig.check();
}

#[test]
fn a_registration_made_while_the_domain_is_ending_is_told_when_it_has_ended() {
    let mut t = parent();
    let p = t.p;
    let child = t.create();
    let (c, _) = t.run(child, 1);
    t.rig.ok(p, call::DOMAIN_END, [child, 0, 0, 0]);
    assert_eq!(t.info(child).0, domain::state::ENDING);
    t.rig.ok(p, call::DOMAIN_NOTIFY, [child, 2, 2, 0]);
    assert_eq!(collected(&mut t), 0);
    assert!(!t.rig.scheduler.interrupted(t.rig.scheduler.id(c)));
    assert_eq!(collected(&mut t), 2);
    assert_eq!(collected(&mut t), 0);
    t.rig.check();
}

#[test]
fn a_domain_freed_in_steps_is_told_at_the_last_step_and_a_budget_destroy_tells_too() {
    let mut t = parent();
    let p = t.p;
    t.rig.scheduler.global().table_step = (8, 2);
    // A child with many page tables: one page mapped a gigabyte apart.
    let child = t.create();
    let memory = t.allocate(1);
    for k in 0..12u64 {
        let at = USER_BASE as u64 + (k + 2) * (1 << 30);
        assert_eq!(t.map_into(child, memory, at, RO), Outcome::Reply(OK));
    }
    t.rig.ok(p, call::DOMAIN_NOTIFY, [child, 2, 1, 0]);
    t.rig.ok(p, call::DOMAIN_END, [child, 0, 0, 0]);
    assert_eq!(t.info(child).0, domain::state::ENDING);
    let u = t.rig.undertaker().expect("a thread to free it");
    let mut steps = 0;
    loop {
        assert_eq!(collected(&mut t), 0, "not told before the last step");
        steps += 1;
        match t.rig.step(u) {
            Outcome::Ended => break,
            outcome => assert_eq!(outcome, Outcome::Blocked),
        }
    }
    assert!(steps > 1, "{steps}");
    assert_eq!(t.info(child).0, domain::state::ENDED);
    assert_eq!(collected(&mut t), 1);
    assert_eq!(collected(&mut t), 0);
    // A domain whose budget is destroyed is told too.
    t.rig.scheduler.global().table_step = crate::scheduler::TABLE_STEP;
    let sub = t.rig.ok(p, call::SPLIT, [B, 100, 0, 0])[1];
    let doomed = t.rig.ok(p, call::DOMAIN_CREATE, [sub, 0, 0, 0])[1];
    let e = t.domain(doomed);
    t.rig.ok(p, call::DOMAIN_NOTIFY, [doomed, 2, 16, 0]);
    t.rig.ok(p, call::DESTROY, [sub, 0, 0, 0]);
    assert!(t.rig.scheduler.global().domains[e].is_none());
    assert_eq!(collected(&mut t), 16);
    t.rig.check();
}

/// The memory object the kernel's log is (`Object::memory_over`): held with
/// the read right only, and over pages that are never freed.
#[test]
fn memory_the_kernel_keeps_is_read_only_and_never_freed() {
    let mut rig = Rig::new(4096);
    let taken = Fake::kernel_frames().allocate::<Fake>().expect("a frame");
    let base = taken.address();
    core::mem::forget(taken);
    // The page and the frames that list it; the kernel's, and nobody's budget.
    rig.kernel_frames += Object::<Fake>::memory_cost(1);
    let log = rig.kept(Object::memory_over(base, 1).expect("memory"));
    let budget = rig.budget(BUDGET);
    let reply = rig.reply();
    let p = rig.spawn(&[(log, rights::READ), (reply, 0)], budget);
    let mut t = Parent { rig, p, budget };
    let d = t.rig.domain(p);

    t.rig.ok(p, call::MAP, [0, DATA, 0, 0]);
    let mapped = t.page(d, DATA).expect("mapped");
    assert_eq!((mapped.address, mapped.writable, mapped.executable), (base, false, false));

    // Deriving gives no right the capability lacks.
    let derived = t.rig.ok(p, call::DERIVE, [0, rights::ALL, 0, 0])[1];
    let held = t.rig.scheduler.capability_of(d, derived).expect("derived");
    assert_eq!(held.rights, rights::READ);
    let none = t.rig.ok(p, call::DERIVE, [0, rights::WRITE, 0, 0])[1];
    assert_eq!(t.rig.scheduler.capability_of(d, none).expect("derived").rights, 0);

    let child = t.create();
    let e = t.domain(child);
    for slot in [0, derived] {
        for access in [RW, RX] {
            assert_eq!(t.map_into(child, slot, DATA, access), failed(status::NOT_PERMITTED));
        }
    }
    assert_eq!(t.map_into(child, derived, DATA, RO), Outcome::Reply(OK));
    let mapped = t.page(e, DATA).expect("mapped");
    assert_eq!((mapped.address, mapped.writable, mapped.executable), (base, false, false));
    t.rig.check();

    let kept = |t: &Parent| {
        assert!(t.rig.exists(log));
        t.rig.check();
    };
    // The child's end, a revoke and the deletes.
    t.rig.ok(p, call::DOMAIN_END, [child, 0, 0, 0]);
    kept(&t);
    t.rig.ok(p, call::REVOKE, [0, 0, 0, 0]);
    // What was derived is gone; the mapping through the capability itself stays.
    assert!(t.page(d, DATA).is_some());
    assert!(!matches!(t.rig.call(p, call::MAP, [derived, DATA + PAGE as u64, 0, 0]), Outcome::Reply(OK)));
    kept(&t);
    t.rig.ok(p, call::DELETE, [0, 0, 0, 0]);
    assert!(t.page(d, DATA).is_none());
    kept(&t);
    assert_eq!(t.rig.call(p, call::EXIT, [0; 4]), Outcome::Ended);
    while let Some(u) = t.rig.undertaker() {
        t.rig.finish_work(u);
    }
    assert_eq!(t.rig.left(budget), BUDGET);
    kept(&t);
}

/// What a shared library would rest on (`docs/design-posix.md`, shared
/// libraries): one object executable in two domains at once, each at its own
/// address, and handed on without the write right so that nobody who got it
/// that way can have it writable, even when the capability it was written
/// through is gone.
#[test]
fn one_object_is_code_in_two_domains_and_need_stay_writable_nowhere() {
    let mut t = parent();
    let (first, second) = (t.create(), t.create());
    let memory = t.allocate(1);
    t.write(memory, b"code");
    let code = t.rig.ok(t.p, call::DERIVE, [memory, rights::READ | rights::EXECUTE, 0, 0])[1];
    t.rig.ok(t.p, call::DELETE, [memory, 0, 0, 0]);
    assert_eq!(t.map_into(first, code, CODE, RX), Outcome::Reply(OK));
    assert_eq!(t.map_into(second, code, CODE + 0x10_0000, RX), Outcome::Reply(OK));
    assert_eq!(t.map_into(first, code, DATA, RW), failed(status::NOT_PERMITTED));
    for (child, address) in [(first, CODE), (second, CODE + 0x10_0000)] {
        let e = t.domain(child);
        let page = t.page(e, address).expect("mapped");
        assert!(page.user && page.executable && !page.writable);
        let mut out = [0; 4];
        assert!(t.read(e, address, &mut out));
        assert_eq!(&out, b"code");
    }
    t.rig.check();
}
