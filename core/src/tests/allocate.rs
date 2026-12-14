//! `ALLOCATE` in chunks (`docs/realtime.md`): what happens to one half way,
//! and that nothing is left of it, or charged for it, or readable unzeroed.

use super::harness::{OK, Outcome, Rig, failed};
use crate::cap::{ObjectId, rights};
use crate::scheduler::{BUDGET_SLOT, call, status};
use crate::space::USER_BASE;

const BUDGET: usize = 3000;
const SUB: u64 = 1000;
const B: u64 = BUDGET_SLOT as u64;
/// The most pages `ALLOCATE` gives.
const MOST: u64 = 512;

/// Two programs on one budget, and a budget split from it which the first
/// holds in `sub`.
struct World {
    rig: Rig,
    p: usize,
    q: usize,
    budget: ObjectId,
    sub: u64,
    sub_object: ObjectId,
}

fn world() -> World {
    let mut rig = Rig::new(8192);
    let budget = rig.budget(BUDGET);
    let p = rig.spawn(&[], budget);
    let q = rig.spawn(&[], budget);
    let sub = rig.ok(p, call::SPLIT, [B, SUB, 0, 0])[1];
    let sub_object = rig.object_in(p, sub).expect("a budget");
    World {
        rig,
        p,
        q,
        budget,
        sub,
        sub_object,
    }
}

impl World {
    /// Starts `p`'s `ALLOCATE` of the most pages from the budget in `slot`,
    /// stopped after the first chunk.
    fn start(&mut self, slot: u64) {
        self.rig.paused = true;
        let outcome = self.rig.call(self.p, call::ALLOCATE, [slot, MOST, 0, 0]);
        self.rig.paused = false;
        assert_eq!(outcome, Outcome::Blocked);
        let id = self.rig.scheduler.id(self.p);
        assert!(self.rig.scheduler.is_working(id));
        self.rig.check();
    }

    fn ahead(&self) -> usize {
        self.rig.scheduler.global().charged_ahead()
    }
}

#[test]
#[cfg_attr(miri, ignore = "needs more frames than the Miri rig has")]
fn the_most_pages_take_several_steps_and_are_all_zero() {
    let mut w = world();
    // Frames that have been used: write them, then give them back.
    let dirty = w.rig.ok(w.p, call::ALLOCATE, [w.sub, 8, 0, 0])[1];
    let at = USER_BASE as u64 + 0x10_0000;
    w.rig.ok(w.p, call::MAP, [dirty, at, 0, 0]);
    let object = w.rig.object_in(w.p, dirty).unwrap();
    let frames: Vec<usize> = {
        let global = w.rig.scheduler.global();
        let object = global.objects.get(object).unwrap();
        (0..8).map(|k| object.page_address(k)).collect()
    };
    for &frame in &frames {
        // SAFETY: the test's own memory, mapped by the fake machine.
        unsafe { (crate::fake::host(frame) as *mut u8).write_bytes(0xa5, 4096) };
    }
    w.rig.ok(w.p, call::DELETE, [dirty, 0, 0, 0]);

    let left = w.rig.left(w.sub_object);
    w.start(w.sub);
    let mut steps = 1;
    let slot = loop {
        // No object and no capability exist until the last step.
        assert!(w.ahead() > 0);
        assert_eq!(w.rig.left(w.sub_object), left - MOST as usize - 1);
        steps += 1;
        match w.rig.step(w.p) {
            Outcome::Blocked => w.rig.check(),
            Outcome::Reply([status::OK, slot, _]) => break slot,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(steps, 512 / 16);
    assert_eq!(w.ahead(), 0);
    let object = w.rig.object_in(w.p, slot).unwrap();
    let global = w.rig.scheduler.global();
    let memory = global.objects.get(object).unwrap();
    assert_eq!(memory.page_count(), MOST as usize);
    for k in 0..MOST as usize {
        let at = crate::fake::host(memory.page_address(k)) as *const u8;
        // SAFETY: as above.
        let page = unsafe { core::slice::from_raw_parts(at, 4096) };
        assert!(page.iter().all(|&b| b == 0), "page {k}");
    }
    drop(global);
    w.rig.check();
}

/// What is half made leaves no trace: nothing charged, and the frames free.
fn nothing_left(w: &World, frames: usize, left: usize, budget: ObjectId) {
    assert_eq!(w.ahead(), 0);
    assert_eq!(w.rig.left(budget), left);
    assert_eq!(w.rig.frames_used(), frames);
    w.rig.check();
}

#[test]
fn a_revocation_of_the_budget_capability_stops_it() {
    let mut w = world();
    // `q` lends `p` a capability to the budget, and takes it back half way.
    let theirs = w.rig.scheduler.give(w.rig.domain(w.p), w.sub, w.rig.domain(w.q), rights::ALL);
    let lent = w.rig.scheduler.give(w.rig.domain(w.q), theirs, w.rig.domain(w.p), rights::ALL);
    let (frames, left) = (w.rig.frames_used(), w.rig.left(w.sub_object));
    w.start(lent);
    assert_eq!(w.rig.ok(w.q, call::REVOKE, [theirs, 0, 0, 0])[1], 1);
    assert_eq!(w.rig.step(w.p), failed(status::GONE));
    assert!(!w.rig.scheduler.is_working(w.rig.scheduler.id(w.p)));
    nothing_left(&w, frames, left, w.sub_object);
}

#[test]
fn a_destroy_of_the_budget_takes_what_is_half_made() {
    // `q`, which the budget does not pay for, destroys it under `p`.
    let mut w = world();
    let theirs = w.rig.scheduler.give(w.rig.domain(w.p), w.sub, w.rig.domain(w.q), rights::ALL);
    let parent = w.rig.left(w.budget);
    w.start(w.sub);
    assert_eq!(w.rig.call(w.q, call::DESTROY, [theirs, 0, 0, 0]), Outcome::Reply(OK));
    assert!(!w.rig.exists(w.sub_object));
    assert_eq!(w.ahead(), 0);
    // Its pages, and the page of the chunk it sat in if that went.
    assert!(w.rig.left(w.budget) >= parent + SUB as usize);
    assert_eq!(w.rig.step(w.p), failed(status::GONE));
    w.rig.check();
}

#[test]
fn ending_the_domain_gives_back_what_is_half_made() {
    let mut w = world();
    // So that the budget outlives the domain that made it.
    w.rig.scheduler.give(w.rig.domain(w.p), w.sub, w.rig.domain(w.q), rights::ALL);
    let (frames, left) = (w.rig.frames_used(), w.rig.left(w.sub_object));
    w.start(w.sub);
    w.rig.scheduler.end(w.p, format_args!("ended by the test"));
    // Its core holds it: the next time it comes to the kernel, it is ended.
    assert_eq!(w.rig.step(w.p), Outcome::Ended);
    assert_eq!(w.ahead(), 0);
    assert_eq!(w.rig.left(w.sub_object), left);
    assert!(w.rig.frames_used() < frames, "the domain's own frames went too");
    w.rig.check();
}

#[test]
fn memory_that_runs_out_half_way_leaves_nothing() {
    let mut w = world();
    let (frames, left) = (w.rig.frames_used(), w.rig.left(w.sub_object));
    w.start(w.sub);
    let held: Vec<_> = {
        let allocator = <crate::fake::Fake as crate::arch::Arch>::frames();
        std::iter::from_fn(|| allocator.allocate::<crate::fake::Fake>()).collect()
    };
    assert_eq!(w.rig.step(w.p), failed(status::NO_MEMORY));
    for frame in held {
        <crate::fake::Fake as crate::arch::Arch>::frames().free(frame);
    }
    nothing_left(&w, frames, left, w.sub_object);
}

#[test]
fn a_budget_without_room_refuses_at_once() {
    let mut w = world();
    let small = w.rig.ok(w.p, call::SPLIT, [B, MOST, 0, 0])[1];
    let used = w.rig.frames_used();
    assert_eq!(
        w.rig.call(w.p, call::ALLOCATE, [small, MOST, 0, 0]),
        failed(status::NO_MEMORY)
    );
    assert_eq!(w.rig.frames_used(), used);
    w.rig.check();
}
