//! Pager operations through the syscall dispatcher, from outside the mapped domain.
use super::harness::{OK, Outcome, Rig, failed};
use crate::fake::{Decoded, decode};
use crate::mm::PAGE;
use crate::object::Object;
use crate::space::USER_BASE;
use abi::access::{READ_ONLY, READ_WRITE};
use abi::{BUDGET_SLOT, NEVER, call, rights, status};

const B: u64 = BUDGET_SLOT as u64;
const BASE: u64 = USER_BASE as u64 + (1 << 24);
const EP: u64 = 0;

struct Client {
    rig: Rig,
    p: usize,
    child: u64,
    domain: usize,
    budget: crate::cap::ObjectId,
    region: u64,
    a: u64,
    b: u64,
}

impl Client {
    /// On a machine of 4096 frames (2048 under Miri, where `Rig::new` would
    /// leave a budget of 2048 pages more than the machine can give).
    fn new() -> Self {
        let mut rig = Rig::large(4096);
        let endpoint = rig.endpoint();
        let budget = rig.budget(2048);
        let p = rig.spawn(&[(endpoint, rights::SEND | rights::RECEIVE)], budget);
        let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
        let object = rig.object_in(p, child).unwrap();
        let domain = match rig.scheduler.global().objects.get(object) {
            Some(&Object::Domain { slot, .. }) => slot,
            _ => panic!("not a domain"),
        };
        let a = rig.ok(p, call::ALLOCATE, [B, 2, 0, 0])[1];
        let b = rig.ok(p, call::ALLOCATE, [B, 2, 0, 0])[1];
        let args = [child, BASE, 1024, READ_WRITE, NEVER, 0, 0, 0];
        let made = rig.call8(p, call::REGION_CREATE, args);
        let Outcome::Reply([status::OK, region, _]) = made else {
            panic!("create: {made:?}")
        };
        Self {
            rig,
            p,
            child,
            domain,
            budget,
            region,
            a,
            b,
        }
    }

    fn attach(&mut self) {
        let args = [self.region, self.a, self.b, EP, 123, 0, 0, 0];
        assert_eq!(
            self.rig.call8(self.p, call::REGION_ATTACH, args),
            Outcome::Reply(OK)
        );
    }

    fn attach_region(&mut self, region: u64) {
        self.region = region;
        self.attach();
    }

    fn map(&mut self, page: u64, source: u64, access: u64) -> Outcome {
        let args = [self.region, page, source, 1, 1, access, 0, 0];
        self.rig.call8(self.p, call::REGION_MAP, args)
    }

    fn page(&self, page: usize) -> Option<Decoded> {
        let at = BASE as usize + page * PAGE;
        self.rig.scheduler.inspect(self.domain, |m| m.space.entry(at).map(decode))?
    }

    fn mapped(&self, address: u64) -> bool {
        let found = self.rig.scheduler.inspect(self.domain, |m| m.space.entry(address as usize).is_some());
        found.expect("alive")
    }

    fn create(&mut self, address: u64, pages: u64) -> Outcome {
        let args = [self.child, address, pages, READ_WRITE, NEVER, 0, 0, 0];
        self.rig.call8(self.p, call::REGION_CREATE, args)
    }

    fn tables(&self) -> usize {
        let tables = self.rig.scheduler.inspect(self.domain, |m| m.space.table_count());
        tables.expect("alive")
    }

    fn delete(&mut self, slot: u64) {
        self.rig.ok(self.p, call::DELETE, [slot, 0, 0, 0]);
        self.rig.check();
    }
}

#[test]
fn pager_replace_shoots_down_and_unmap_preserves_the_reservation() {
    let mut c = Client::new();
    c.attach();
    let shots = c.rig.world.unmapped().len();
    assert_eq!(c.map(7, 0, READ_WRITE), Outcome::Reply(OK));
    let first = c.page(7).unwrap();
    assert!(first.writable);
    assert_eq!(c.rig.world.unmapped().len(), shots);
    assert_eq!(c.map(7, 1, READ_ONLY), Outcome::Reply(OK));
    let second = c.page(7).unwrap();
    assert_ne!(first.address, second.address);
    assert!(!second.writable);
    assert_eq!(c.rig.world.unmapped().len(), shots + 1);
    assert_eq!(c.map(7, 1, READ_WRITE), failed(status::INVALID));
    assert!(!c.page(7).unwrap().writable);
    assert_eq!(c.map(1024, 0, READ_ONLY), failed(status::INVALID));
    let done = c.rig.ok(c.p, call::REGION_UNMAP, [c.region, 7, 1, 0]);
    assert_eq!(done[1], 1);
    assert!(c.page(7).is_none());
    assert_eq!(c.rig.world.unmapped().len(), shots + 2);
    let into = [c.child, c.a, BASE, READ_ONLY];
    assert_eq!(
        c.rig.call(c.p, call::MAP_INTO, into),
        failed(status::BAD_ADDRESS)
    );
    c.delete(c.region);
    c.rig.ok(c.p, call::MAP_INTO, into);
    c.rig.check();
}

#[test]
fn pager_losing_either_source_unmaps_both_and_detaches_the_survivor() {
    for first in [true, false] {
        let mut c = Client::new();
        c.attach();
        assert_eq!(c.map(0, 0, READ_WRITE), Outcome::Reply(OK));
        assert_eq!(c.map(1023, 1, READ_ONLY), Outcome::Reply(OK));
        c.rig.check();
        c.delete(if first { c.a } else { c.b });
        assert!(c.page(0).is_none() && c.page(1023).is_none());
        assert_eq!(c.map(0, u64::from(first), READ_ONLY), failed(status::GONE));
        c.delete(if first { c.b } else { c.a });
        c.delete(c.region);
    }
}

#[test]
fn pager_endpoint_revocation_drops_the_child_but_keeps_present_pages() {
    let mut c = Client::new();
    let endpoint = c.rig.object_in(c.p, EP).unwrap();
    let refs = c.rig.scheduler.global().objects.references(endpoint);
    c.attach();
    assert_eq!(
        c.rig.scheduler.global().objects.references(endpoint),
        refs + 1
    );
    assert_eq!(c.map(0, 0, READ_ONLY), Outcome::Reply(OK));
    c.rig.ok(c.p, call::REVOKE, [EP, 0, 0, 0]);
    assert_eq!(c.rig.scheduler.global().objects.references(endpoint), refs);
    assert!(c.page(0).is_some());
    c.attach();
    c.delete(c.region);
    assert!(c.page(0).is_none());
    assert_eq!(c.rig.scheduler.global().objects.references(endpoint), refs);
}

#[test]
fn pager_unmap_needs_two_steps_for_two_full_leaf_tables() {
    let mut c = Client::new();
    c.a = c.rig.ok(c.p, call::ALLOCATE, [B, 512, 0, 0])[1];
    c.attach();
    for start in [0, 512] {
        let args = [c.region, start, 0, 0, 512, READ_ONLY, 0, 0];
        assert_eq!(c.rig.call8(c.p, call::REGION_MAP, args), Outcome::Reply(OK));
    }
    let args = [c.region, 0, 1024, 0];
    assert_eq!(c.rig.ok(c.p, call::REGION_UNMAP, args)[1], 0);
    assert!(c.page(511).is_none());
    assert!(c.page(512).is_some());
    assert_eq!(c.map(0, 0, READ_ONLY), failed(status::OCCUPIED));
    assert_eq!(c.rig.ok(c.p, call::REGION_UNMAP, args)[1], 1);
    assert!(c.page(1023).is_none());
    c.rig.check();
}

#[test]
fn pager_deleting_a_page_only_child_keeps_the_reservation() {
    let mut c = Client::new();
    let owner = c.region;
    c.region = c.rig.ok(c.p, call::DERIVE, [owner, rights::PAGE, 0, 0])[1];
    c.attach();
    assert_eq!(c.map(0, 0, READ_ONLY), Outcome::Reply(OK));
    c.delete(c.region);
    assert!(c.page(0).is_some());
    c.region = c.rig.ok(c.p, call::DERIVE, [owner, 0, 0, 0])[1];
    assert_eq!(c.map(1, 1, READ_ONLY), failed(status::NOT_PERMITTED));
    assert!(c.page(1).is_none());
    c.delete(owner);
    assert!(c.page(0).is_none());
}

#[test]
fn pager_read_only_source_cannot_supply_writable_pages() {
    let mut c = Client::new();
    c.a = c.rig.ok(c.p, call::DERIVE, [c.a, rights::READ, 0, 0])[1];
    c.attach();
    assert_eq!(c.map(1, 0, READ_WRITE), failed(status::NOT_PERMITTED));
    assert!(c.page(1).is_none());
    assert_eq!(c.map(1, 0, READ_ONLY), Outcome::Reply(OK));
    assert!(!c.page(1).unwrap().writable);
    c.rig.check();
}

#[test]
fn pager_source_loss_respects_remaining_delete_allowance() {
    let mut c = Client::new();
    c.attach();
    assert_eq!(c.map(0, 0, READ_ONLY), Outcome::Reply(OK));
    assert_eq!(c.map(1, 1, READ_ONLY), Outcome::Reply(OK));
    c.rig.scheduler.global().unmap_step = (4, 1);
    c.rig.paused = true;
    assert_eq!(
        c.rig.call(c.p, call::DELETE, [c.a, 0, 0, 0]),
        Outcome::Blocked
    );
    assert!(c.page(0).is_none());
    assert!(c.page(1).is_some());
    c.rig.check();
    c.rig.paused = false;
    assert_eq!(c.rig.step(c.p), Outcome::Reply(OK));
    assert!(c.page(1).is_none());
    assert_eq!(c.map(1, 1, READ_ONLY), failed(status::GONE));
    c.rig.check();
}

#[test]
fn pager_reattach_is_atomic_and_moves_both_source_links() {
    let mut c = Client::new();
    c.attach();
    assert_eq!(c.map(0, 0, READ_ONLY), Outcome::Reply(OK));
    let replacement = c.rig.ok(c.p, call::ALLOCATE, [B, 2, 0, 0])[1];
    let args = [c.region, replacement, abi::NO_SLOT, EP, 987, 0, 0, 0];
    assert_eq!(
        c.rig.call8(c.p, call::REGION_ATTACH, args),
        failed(status::OCCUPIED)
    );
    assert!(c.page(0).is_some());
    assert_eq!(c.rig.ok(c.p, call::REGION_UNMAP, [c.region, 0, 1, 0])[1], 1);
    assert_eq!(
        c.rig.call8(c.p, call::REGION_ATTACH, args),
        Outcome::Reply(OK)
    );
    assert_eq!(c.map(0, 0, READ_ONLY), Outcome::Reply(OK));
    c.delete(c.a);
    c.delete(c.b);
    assert!(c.page(0).is_some());
    c.rig.ok(c.p, call::REVOKE, [replacement, 0, 0, 0]);
    assert!(c.page(0).is_none());
    c.rig.check();
}

#[test]
fn pager_source_budget_destruction_detaches_both_sources() {
    let mut c = Client::new();
    let budget = c.rig.ok(c.p, call::SPLIT, [B, 64, 0, 0])[1];
    c.b = c.rig.ok(c.p, call::ALLOCATE, [budget, 2, 0, 0])[1];
    c.attach();
    assert_eq!(c.map(0, 0, READ_ONLY), Outcome::Reply(OK));
    assert_eq!(c.map(1, 1, READ_ONLY), Outcome::Reply(OK));
    c.rig.ok(c.p, call::DESTROY, [budget, 0, 0, 0]);
    assert!(c.page(0).is_none() && c.page(1).is_none());
    assert_eq!(c.map(1, 0, READ_ONLY), failed(status::GONE));
    c.rig.check();
}

/// Creates, attaches and fills one page in every leaf span of a region of
/// `pages` pages, then returns its slot.
fn filled(c: &mut Client, address: u64, pages: u64) -> u64 {
    let Outcome::Reply([status::OK, region, _]) = c.create(address, pages) else {
        panic!("create of {pages} pages");
    };
    c.region = region;
    c.attach();
    for page in (0..pages).step_by(512).chain([pages - 1]) {
        assert_eq!(c.map(page, 0, READ_ONLY), Outcome::Reply(OK));
    }
    region
}

#[test]
fn pager_a_used_range_can_be_reserved_again_and_gives_its_tables_back() {
    for pages in [513, 4096] {
        let mut c = Client::new();
        let address = USER_BASE as u64 + (1 << 28);
        // By `REGION_UNMAP` and then by deleting with the pages still there.
        for unmap in [true, false] {
            let region = filled(&mut c, address, pages);
            if unmap {
                while c.rig.ok(c.p, call::REGION_UNMAP, [region, 0, pages, 0])[1] == 0 {}
                // Only the tables above the last level stay.
                assert_eq!(c.tables(), 3, "{pages}");
                c.rig.check();
            }
            c.delete(region);
            assert_eq!(c.tables(), 3, "{pages}");
        }
        assert!(matches!(
            c.create(address, pages),
            Outcome::Reply([status::OK, ..])
        ));
        c.rig.check();
    }
}

/// Leaves `count` empty leaf tables, 2 MiB apart from `address`, in the
/// child, by ordinary mappings that are then removed.
fn empty_tables(c: &mut Client, address: u64, count: u64) {
    for n in 0..count {
        let memory = c.rig.ok(c.p, call::ALLOCATE, [B, 1, 0, 0])[1];
        let at = address + n * (512 * PAGE) as u64;
        c.rig.ok(c.p, call::MAP_INTO, [c.child, memory, at, READ_WRITE]);
        c.rig.ok(c.p, call::REVOKE, [memory, 0, 0, 0]);
        c.delete(memory);
    }
}

#[test]
fn pager_empty_tables_from_ordinary_mappings_do_not_refuse_a_region() {
    let address = USER_BASE as u64 + (1 << 30);
    let mut c = Client::new();
    empty_tables(&mut c, address, 12);
    let before = c.tables();
    let left = c.rig.left(c.budget);
    let shots = c.rig.world.unmapped().len();
    let args = [c.child, address, 12 * 512, READ_WRITE, NEVER, 0, 0, 0];
    // It takes more than one hold, and frees tables between them.
    c.rig.paused = true;
    assert_eq!(c.rig.call8(c.p, call::REGION_CREATE, args), Outcome::Blocked);
    let freed = before - c.tables();
    assert!((1..=4).contains(&freed), "{freed}");
    assert_eq!(c.rig.world.unmapped().len(), shots + 1);
    c.rig.check();
    c.rig.paused = false;
    let made = c.rig.finish_work(c.p);
    assert!(matches!(made, Outcome::Reply([status::OK, ..])), "{made:?}");
    assert!(c.tables() < before - freed);
    assert!(c.rig.left(c.budget) > left, "the tables are refunded");
    c.rig.check();
}

#[test]
fn pager_only_the_last_control_capability_takes_the_region() {
    let mut c = Client::new();
    c.attach();
    assert_eq!(c.map(0, 0, READ_ONLY), Outcome::Reply(OK));
    let owner = c.region;
    let both = rights::PAGE | rights::CONTROL;
    let copy = c.rig.ok(c.p, call::DERIVE, [owner, both, 0, 0])[1];
    c.delete(copy);
    assert!(c.page(0).is_some());
    let copy = c.rig.ok(c.p, call::DERIVE, [owner, both, 0, 0])[1];
    c.delete(owner);
    assert!(c.page(0).is_some());
    c.region = copy;
    assert_eq!(c.map(1, 1, READ_ONLY), Outcome::Reply(OK));
    // A capability without `CONTROL` does not keep it.
    let page_only = c.rig.ok(c.p, call::DERIVE, [copy, rights::PAGE, 0, 0])[1];
    c.delete(copy);
    assert!(c.page(0).is_none() && c.page(1).is_none());
    c.region = page_only;
    assert_eq!(c.map(0, 0, READ_ONLY), failed(status::GONE));
}

#[test]
fn pager_one_call_maps_across_more_tables_than_one_hold_links() {
    // A fresh domain and a run over a 1 GiB boundary: five tables.
    let across = USER_BASE as u64 + (1 << 30) - PAGE as u64;
    let mut c = Client::new();
    let Outcome::Reply([status::OK, region, _]) = c.create(across, 2) else {
        panic!("create");
    };
    c.region = region;
    c.attach();
    let args = [region, 0, 0, 0, 2, READ_ONLY, 0, 0];
    let before = c.tables();
    c.rig.paused = true;
    assert_eq!(c.rig.call8(c.p, call::REGION_MAP, args), Outcome::Blocked);
    assert_eq!(c.tables(), before + 3, "one hold links three");
    assert!(!c.mapped(across));
    c.rig.check();
    c.rig.paused = false;
    assert_eq!(c.rig.step(c.p), Outcome::Reply(OK));
    assert!(c.mapped(across) && c.mapped(across + PAGE as u64));
    c.rig.check();
}

#[test]
fn pager_a_run_the_budget_cannot_pay_for_leaves_nothing() {
    let across = USER_BASE as u64 + (1 << 30) - PAGE as u64;
    let mut c = Client::new();
    let Outcome::Reply([status::OK, region, _]) = c.create(across, 2) else {
        panic!("create");
    };
    c.attach_region(region);
    while c.rig.left(c.budget) > 4 {
        let pages = (c.rig.left(c.budget) - 4).div_ceil(2).min(512) as u64;
        c.rig.ok(c.p, call::ALLOCATE, [B, pages, 0, 0]);
    }
    let before = c.tables();
    let args = [region, 0, 0, 0, 2, READ_ONLY, 0, 0];
    assert_eq!(
        c.rig.call8(c.p, call::REGION_MAP, args),
        failed(status::NO_MEMORY)
    );
    assert_eq!(c.tables(), before);
    c.rig.check();
}

#[test]
fn pager_a_domain_has_as_many_regions_as_its_budget_pays_for() {
    let mut c = Client::new();
    let at = |n: usize| USER_BASE + (1 << 30) + n * 2 * PAGE;
    let mut made = Vec::new();
    // More than a leaf of the index holds (`pager::index::LEAF`, 100), so that
    // the insertion that is refused splits one. A call costs the more the more
    // regions there are, under Miri seconds a call at a hundred: so no more
    // than that needs.
    let first = if cfg!(miri) { 120 } else { 400 };
    for n in 0..first {
        let kind = crate::mm::Kind::Data;
        let region = c.rig.scheduler.create_region(c.domain, at(n), 1, kind, NEVER);
        made.push(region.unwrap().object);
    }
    c.rig.check();
    // With nothing left, the insertion that needs a frame says so and changes
    // nothing.
    while c.rig.left(c.budget) > 8 {
        let pages = (c.rig.left(c.budget) - 8).div_ceil(2).min(512) as u64;
        c.rig.ok(c.p, call::ALLOCATE, [B, pages, 0, 0]);
    }
    let refused = (first..1000).find_map(|n| {
        let kind = crate::mm::Kind::Data;
        match c.rig.scheduler.create_region(c.domain, at(n), 1, kind, NEVER) {
            Ok(region) => {
                made.push(region.object);
                None
            }
            Err(refusal) => Some(refusal),
        }
    });
    assert_eq!(refused, Some(crate::pager::Refusal::NoMemory));
    c.rig.check();
    for region in made {
        assert!(c.rig.scheduler.remove_region(region));
    }
    c.rig.check();
}

/// `n` more regions, each attached to the endpoint in `slot`.
fn attached(c: &mut Client, slot: u64, n: u64) -> Vec<u64> {
    (0..n)
        .map(|k| {
            let at = BASE + (1 << 30) + k * PAGE as u64;
            let Outcome::Reply([status::OK, region, _]) = c.create(at, 1) else {
                panic!("create {k}");
            };
            let args = [region, c.a, abi::NO_SLOT, slot, k, 0, 0, 0];
            assert_eq!(
                c.rig.call8(c.p, call::REGION_ATTACH, args),
                Outcome::Reply(OK)
            );
            region
        })
        .collect()
}

#[test]
fn pager_deleting_the_last_receive_closes_the_pagers_a_batch_a_hold() {
    let mut c = Client::new();
    let endpoint = c.rig.object_in(c.p, EP).unwrap();
    let refs = c.rig.scheduler.global().objects.references(endpoint);
    let pagers = crate::scheduler::HANDLER_BATCH as u64 + 4;
    let regions = attached(&mut c, EP, pagers);
    c.rig.paused = true;
    assert_eq!(c.rig.call(c.p, call::DELETE, [EP, 0, 0, 0]), Outcome::Blocked);
    c.rig.check();
    assert_eq!(
        c.rig.scheduler.global().objects.references(endpoint),
        refs + 4,
        "one hold closes a batch"
    );
    // Closed already: nothing is attached to it meanwhile.
    c.rig.paused = false;
    assert_eq!(c.rig.step(c.p), Outcome::Reply(OK));
    c.rig.check();
    for region in regions {
        c.delete(region);
    }
}

/// The last capability that receives from an endpoint is deleted in several
/// holds, and the thread that deletes it is stopped after the first. A program
/// that sends there, or a thread of the domain itself that receives, was told
/// in that hold: nobody need ever take the next.
fn stopped_in_a_delete(in_the_way: fn(&mut Client, u64, usize), receives: bool) {
    let mut c = Client::new();
    let endpoint = c.rig.ok(c.p, call::CREATE, [B, abi::kind::ENDPOINT, 0, 0])[1];
    let other = c.rig.budget(300);
    let q = c.rig.spawn(&[], other);
    let (mine, theirs) = (c.rig.domain(c.p), c.rig.domain(q));
    let way = c.rig.scheduler.give(mine, endpoint, theirs, rights::SEND);
    in_the_way(&mut c, endpoint, theirs);
    let deleter = c.rig.second_thread(c.p);
    let (_, receiver) = c.rig.second_thread(c.p);
    let none = crate::scheduler::NONE;
    let send = [way, 0, none, NEVER];
    let waiter = if receives { receiver } else { q };
    let reply = c.rig.ok(c.p, call::CREATE, [B, abi::kind::REPLY, 0, 0])[1];
    let waits = if receives {
        c.rig.core = 1;
        c.rig.call(receiver, call::RECEIVE, [endpoint | reply << 16, 0, none, NEVER])
    } else {
        c.rig.call(q, call::SEND, send)
    };
    assert_eq!(waits, Outcome::Blocked);
    c.rig.core = 0;
    c.rig.delete_and_stop(c.p, deleter, endpoint, |rig| {
        assert_eq!(rig.woken(waiter), Some([status::GONE, 0, 0]), "told in the first hold");
    });
    assert_eq!(c.rig.call(q, call::SEND, send), failed(status::GONE));
    c.rig.check();
    // Whoever does finishes it.
    c.rig.ok(c.p, call::DELETE, [endpoint, 0, 0, 0]);
    assert!(c.rig.object_in(c.p, endpoint).is_none());
    c.rig.check();
}

/// More derived from it than one hold hands up.
fn derived(c: &mut Client, endpoint: u64, theirs: usize) {
    c.rig.scheduler.global().drop_step = (16, 4);
    let mine = c.rig.domain(c.p);
    for _ in 0..10 {
        c.rig.scheduler.give(mine, endpoint, theirs, rights::SEND);
    }
}

/// More pagers that name the endpoint than one hold closes.
fn paged(c: &mut Client, endpoint: u64, _: usize) {
    attached(c, endpoint, crate::scheduler::HANDLER_BATCH as u64 + 4);
}

/// The first hold of a `DELETE` lets go of a region's source, memory that
/// nobody else holds and that takes steps to free, and children are left to
/// hand up: the call answers only when the pages are free.
#[test]
fn a_delete_in_steps_answers_when_the_source_of_its_region_is_free() {
    let mut c = Client::new();
    let source = c.rig.ok(c.p, call::ALLOCATE, [B, 600, 0, 0])[1];
    let object = c.rig.object_in(c.p, source).unwrap();
    let args = [c.region, source, abi::NO_SLOT, EP, 0, 0, 0, 0];
    assert_eq!(c.rig.call8(c.p, call::REGION_ATTACH, args), Outcome::Reply(OK));
    c.delete(source);
    assert!(c.rig.exists(object), "the region keeps it");
    let other = c.rig.budget(300);
    let q = c.rig.spawn(&[], other);
    let (mine, theirs) = (c.rig.domain(c.p), c.rig.domain(q));
    c.rig.scheduler.global().drop_step = (16, 4);
    for _ in 0..10 {
        c.rig.scheduler.give(mine, c.region, theirs, rights::READ);
    }
    c.rig.paused = true;
    assert_eq!(c.rig.call(c.p, call::DELETE, [c.region, 0, 0, 0]), Outcome::Blocked);
    assert!(!c.rig.exists(object), "gone in the first hold");
    assert_ne!(c.rig.scheduler.freeing_frames(Some(c.budget)), 0);
    c.rig.check();
    let mut outcome = Outcome::Blocked;
    for _ in 0..1000 {
        if outcome != Outcome::Blocked {
            break;
        }
        outcome = c.rig.step(c.p);
        c.rig.check();
    }
    assert_eq!(outcome, Outcome::Reply(OK));
    assert_eq!(c.rig.scheduler.freeing_frames(Some(c.budget)), 0, "all free when it answers");
}

#[test]
fn a_sender_is_told_though_a_delete_that_hands_up_is_never_finished() {
    stopped_in_a_delete(derived, false);
}

#[test]
fn a_receiver_is_told_though_a_delete_that_hands_up_is_never_finished() {
    stopped_in_a_delete(derived, true);
}

#[test]
fn a_sender_is_told_though_a_delete_that_closes_pagers_is_never_finished() {
    stopped_in_a_delete(paged, false);
}

#[test]
fn a_receiver_is_told_though_a_delete_that_closes_pagers_is_never_finished() {
    stopped_in_a_delete(paged, true);
}

#[test]
fn pager_destroying_an_endpoint_takes_a_step_for_each_batch_of_pagers() {
    let mut c = Client::new();
    c.rig.whole_pass();
    let budget = c.rig.ok(c.p, call::SPLIT, [B, 8, 0, 0])[1];
    let endpoint = c
        .rig
        .ok(c.p, call::CREATE, [budget, abi::kind::ENDPOINT, 0, 0])[1];
    let object = c.rig.object_in(c.p, endpoint).unwrap();
    let batch = crate::scheduler::HANDLER_BATCH as u64;
    let regions = attached(&mut c, endpoint, batch + 4);
    c.rig.paused = true;
    assert_eq!(
        c.rig.call(c.p, call::DESTROY, [budget, 0, 0, 0]),
        Outcome::Blocked
    );
    c.rig.check();
    assert!(c.rig.exists(object), "pagers are left for the next step");
    for _ in 0..8 {
        if c.rig.step(c.p) != Outcome::Blocked {
            break;
        }
        c.rig.check();
    }
    c.rig.paused = false;
    assert!(!c.rig.exists(object));
    c.rig.check();
    for region in regions {
        c.delete(region);
    }
}

/// Between two steps of the `DESTROY` that closes an endpoint, another domain
/// that can receive from it copies its capability, and deletes one of the two.
#[test]
fn pager_an_endpoint_closed_in_steps_can_be_derived_between_them() {
    let mut c = Client::new();
    c.rig.whole_pass();
    let budget = c.rig.ok(c.p, call::SPLIT, [B, 8, 0, 0])[1];
    let endpoint = c
        .rig
        .ok(c.p, call::CREATE, [budget, abi::kind::ENDPOINT, 0, 0])[1];
    let object = c.rig.object_in(c.p, endpoint).unwrap();
    let other = c.rig.budget(300);
    let q = c.rig.spawn(&[], other);
    let held = c
        .rig
        .scheduler
        .give(c.rig.domain(c.p), endpoint, c.rig.domain(q), rights::ALL);
    let batch = crate::scheduler::HANDLER_BATCH as u64;
    let regions = attached(&mut c, endpoint, batch + 4);
    c.rig.paused = true;
    assert_eq!(
        c.rig.call(c.p, call::DESTROY, [budget, 0, 0, 0]),
        Outcome::Blocked
    );
    assert!(c.rig.exists(object), "pagers are left for the next step");
    let copy = c.rig.ok(q, call::DERIVE, [held, rights::ALL, 0, 0])[1];
    c.rig.check();
    c.rig.ok(q, call::DELETE, [held, 0, 0, 0]);
    c.rig.check();
    // It is closed all the same: nothing is sent, and nobody waits for it.
    let sent = [copy, 0, crate::scheduler::NONE, NEVER];
    assert_eq!(c.rig.call(q, call::SEND, sent), failed(status::GONE));
    let reply = c.rig.ok(q, call::CREATE, [B, abi::kind::REPLY, 0, 0])[1];
    let receive = [copy | reply << 16, 0, crate::scheduler::NONE, NEVER];
    assert_eq!(c.rig.call(q, call::RECEIVE, receive), failed(status::GONE));
    assert_eq!(c.rig.call(q, call::REPLY_RECEIVE, receive), failed(status::GONE));
    c.rig.check();
    for _ in 0..8 {
        if c.rig.step(c.p) != Outcome::Blocked {
            break;
        }
        c.rig.check();
    }
    c.rig.paused = false;
    assert!(!c.rig.exists(object));
    assert_eq!(c.rig.call(q, call::SEND, sent), failed(status::GONE));
    assert_eq!(c.rig.call(q, call::RECEIVE, receive), failed(status::GONE));
    c.rig.check();
    for region in regions {
        c.delete(region);
    }
}

/// The program that destroys the endpoint ends between two steps, and nobody
/// carries on. Whoever else may receive from it was told in the first step,
/// does not wait on it again, can answer the caller it has, and can let go.
#[test]
fn pager_an_endpoint_whose_destroy_was_abandoned_keeps_nobody_waiting() {
    let mut c = Client::new();
    c.rig.whole_pass();
    let top = c.rig.budget(300);
    let boss = c.rig.spawn(&[], top);
    let budget = c.rig.ok(boss, call::SPLIT, [B, 8, 0, 0])[1];
    let made = c.rig.ok(boss, call::CREATE, [budget, abi::kind::ENDPOINT, 0, 0])[1];
    let object = c.rig.object_in(boss, made).unwrap();
    let mine = (c.rig.domain(boss), made);
    let endpoint = c.rig.scheduler.give(mine.0, mine.1, c.rig.domain(c.p), rights::ALL);
    let (one, two) = (c.rig.budget(300), c.rig.budget(300));
    let (q, client) = (c.rig.spawn(&[], one), c.rig.spawn(&[], two));
    let held = c.rig.scheduler.give(mine.0, mine.1, c.rig.domain(q), rights::ALL);
    let way = c.rig.scheduler.give(mine.0, mine.1, c.rig.domain(client), rights::SEND);
    let batch = crate::scheduler::HANDLER_BATCH as u64;
    attached(&mut c, endpoint, batch + 4);
    // `q` has a call to answer, and waits for the next.
    let none = crate::scheduler::NONE;
    let busy = c.rig.ok(q, call::CREATE, [B, abi::kind::REPLY, 0, 0])[1];
    let free = c.rig.ok(q, call::CREATE, [B, abi::kind::REPLY, 0, 0])[1];
    assert_eq!(c.rig.call(client, call::CALL, [way, 1, none, NEVER]), Outcome::Blocked);
    let first = c.rig.call(q, call::RECEIVE, [held | busy << 16, 0, none, NEVER]);
    assert!(matches!(first, Outcome::Reply([status::OK, ..])), "{first:?}");
    let receive = [held | free << 16, 0, none, NEVER];
    assert_eq!(c.rig.call(q, call::RECEIVE, receive), Outcome::Blocked);
    c.rig.paused = true;
    assert_eq!(c.rig.call(boss, call::DESTROY, [budget, 0, 0, 0]), Outcome::Blocked);
    assert_eq!(c.rig.woken(q), Some([status::GONE, 0, 0]));
    // Its domain is ended in the middle of it.
    c.rig.scheduler.end(boss, format_args!("ended by the test"));
    c.rig.scheduler.interrupted(c.rig.scheduler.id(boss));
    assert!(c.rig.exists(object), "nobody carries on");
    c.rig.check();
    assert_eq!(c.rig.call(q, call::RECEIVE, receive), failed(status::GONE));
    // Nothing is done of a call that is refused: the caller is still there.
    let both = [held | busy << 16, 5, none, NEVER];
    assert_eq!(c.rig.call(q, call::REPLY_RECEIVE, both), failed(status::GONE));
    assert!(!c.rig.is_woken(client));
    assert_eq!(c.rig.call(q, call::REPLY, [busy, 5, none, 0]), Outcome::Reply(OK));
    assert!(matches!(c.rig.woken(client), Some([status::OK, 5, _])));
    c.rig.check();
    c.rig.ok(q, call::DELETE, [held, 0, 0, 0]);
    c.rig.check();
}

#[derive(Clone, Copy, Debug)]
enum Step {
    Attach(usize, usize),
    Handle(Option<usize>),
    DeleteReceive(usize),
    Destroy(usize),
    Recreate(usize),
}

fn steps() -> impl proptest::strategy::Strategy<Value = Vec<Step>> {
    use proptest::prelude::*;
    let step = prop_oneof![
        (0..3usize, 0..2usize).prop_map(|(r, e)| Step::Attach(r, e)),
        prop::option::of(0..2usize).prop_map(Step::Handle),
        (0..2usize).prop_map(Step::DeleteReceive),
        (0..2usize).prop_map(Step::Destroy),
        (0..3usize).prop_map(Step::Recreate),
    ];
    prop::collection::vec(step, 1..24)
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(
        if cfg!(miri) { 2 } else { 48 }
    ))]

    /// Handlers set, pagers attached and reattached, endpoints closed both
    /// ways and regions replaced, against a model of who names what; the
    /// kernel's counts, lists and rings are checked after every step.
    #[test]
    fn pager_handlers_and_pagers_agree_with_a_model(steps in steps()) {
        let mut c = Client::new();
        // Per endpoint: its budget, its slot and its object, while it is there.
        let fresh = |c: &mut Client| {
            let budget = c.rig.ok(c.p, call::SPLIT, [B, 8, 0, 0])[1];
            let slot = c.rig.ok(c.p, call::CREATE, [budget, abi::kind::ENDPOINT, 0, 0])[1];
            let object = c.rig.object_in(c.p, slot).unwrap();
            (budget, slot, object)
        };
        let mut endpoints = [fresh(&mut c), fresh(&mut c)];
        let region = |c: &mut Client, r: usize| {
            let at = BASE + (1 << 30) + r as u64 * PAGE as u64;
            let Outcome::Reply([status::OK, region, _]) = c.create(at, 1) else {
                panic!("create");
            };
            region
        };
        let mut regions = [region(&mut c, 0), region(&mut c, 1), region(&mut c, 2)];
        let mut pagers = [None::<usize>; 3];
        let mut handler = None::<usize>;
        for step in steps {
            let mut replace = None;
            match step {
                Step::Attach(r, e) => {
                    let args = [regions[r], c.a, abi::NO_SLOT, endpoints[e].1, 5, 0, 0, 0];
                    let done = c.rig.call8(c.p, call::REGION_ATTACH, args);
                    proptest::prop_assert_eq!(done, Outcome::Reply(OK));
                    pagers[r] = Some(e);
                }
                Step::Handle(e) => {
                    let slot = e.map_or(abi::NO_SLOT, |e| endpoints[e].1);
                    c.rig.ok(c.p, call::FAULT_HANDLER, [c.child, slot, 0, 0]);
                    handler = e;
                }
                // The capability is the only one that receives: pagers go,
                // the handler stays, naming a closed endpoint.
                Step::DeleteReceive(e) => {
                    c.delete(endpoints[e].1);
                    let kept = usize::from(handler == Some(e));
                    let left = c.rig.scheduler.global().objects.references(endpoints[e].2);
                    proptest::prop_assert_eq!(left, kept);
                    c.rig.ok(c.p, call::DESTROY, [endpoints[e].0, 0, 0, 0]);
                    replace = Some(e);
                }
                Step::Destroy(e) => {
                    c.rig.ok(c.p, call::DESTROY, [endpoints[e].0, 0, 0, 0]);
                    proptest::prop_assert!(!c.rig.exists(endpoints[e].2));
                    c.delete(endpoints[e].1);
                    replace = Some(e);
                }
                Step::Recreate(r) => {
                    c.delete(regions[r]);
                    regions[r] = region(&mut c, r);
                    pagers[r] = None;
                }
            }
            if let Some(e) = replace {
                c.delete(endpoints[e].0);
                endpoints[e] = fresh(&mut c);
                pagers.iter_mut().for_each(|p| *p = p.filter(|&p| p != e));
                handler = handler.filter(|&h| h != e);
            }
            for (e, &(_, _, object)) in endpoints.iter().enumerate() {
                let named = pagers.iter().filter(|&&p| p == Some(e)).count()
                    + usize::from(handler == Some(e));
                let references = c.rig.scheduler.global().objects.references(object);
                proptest::prop_assert_eq!(references, 1 + named, "endpoint {}", e);
            }
            c.rig.check();
        }
        c.rig.ok(c.p, call::DOMAIN_END, [c.child, 0, 0, 0]);
        c.rig.check();
        for (_, _, object) in endpoints {
            let references = c.rig.scheduler.global().objects.references(object);
            proptest::prop_assert_eq!(references, 1);
        }
    }
}

/// A region and a process that holds its capability.
type Held = (usize, u64);

/// `count` regions of one page each in `child`, whose capabilities are in the
/// tables of as many processes as it takes: a table has few slots. Each
/// holder has the endpoint in slot `EP` and the two sources after the domain.
fn holders(c: &mut Client, sources: [u64; 2], count: usize) -> Vec<Held> {
    let named = |c: &Client, slot| {
        let object = c.rig.object_in(c.p, slot).unwrap();
        (object, c.rig.rights_in(c.p, slot).unwrap())
    };
    let given = [EP, c.child, sources[0], sources[1]].map(|slot| named(c, slot));
    let mut made = Vec::new();
    let mut holder = None;
    for i in 0..count {
        if i % 24 == 0 {
            let budget = c.rig.budget(64);
            holder = Some(c.rig.spawn(&given, budget));
        }
        let p = holder.unwrap();
        let at = BASE + (1 << 30) + (i * PAGE) as u64;
        let args = [1, at, 1, READ_WRITE, NEVER, 0, 0, 0];
        match c.rig.call8(p, call::REGION_CREATE, args) {
            Outcome::Reply([status::OK, region, _]) => made.push((p, region)),
            other => panic!("create: {other:?}"),
        }
    }
    made
}

fn attach_from(c: &mut Client, (p, region): Held, source: u64) -> Outcome {
    let args = [region, source, abi::NO_SLOT, EP, 1, 0, 0, 0];
    c.rig.call8(p, call::REGION_ATTACH, args)
}

#[test]
#[cfg_attr(miri, ignore = "attaches hundreds of regions")]
fn pager_attached_regions_have_a_ceiling_a_domain() {
    const MAX: usize = abi::region::MAX_ATTACHED;
    // The slots of the two sources in a holder's table.
    const A: u64 = 2;
    const OTHER: u64 = 3;
    let mut c = Client::new();
    // A source whose memory can be ended under every holder of it.
    let paid = c.rig.ok(c.p, call::SPLIT, [B, 8, 0, 0])[1];
    let a = c.rig.ok(c.p, call::ALLOCATE, [paid, 2, 0, 0])[1];
    let b = c.b;
    let regions = holders(&mut c, [a, b], MAX + 1);
    // Another domain, with a budget of its own.
    let budget = c.rig.ok(c.p, call::SPLIT, [B, 64, 0, 0])[1];
    let other = c.rig.ok(c.p, call::DOMAIN_CREATE, [budget, 0, 0, 0])[1];
    let args = [other, BASE, 1, READ_WRITE, NEVER, 0, 0, 0];
    let theirs = match c.rig.call8(c.p, call::REGION_CREATE, args) {
        Outcome::Reply([status::OK, region, _]) => (c.p, region),
        made => panic!("create: {made:?}"),
    };

    // A failed attach takes no place: no memory for it, then a bad endpoint.
    // All that is left of the budget, split off.
    let id = c.rig.object_in(c.p, budget).unwrap();
    let left = c.rig.scheduler.global().objects.left(id) as u64;
    let rest = c.rig.ok(c.p, call::SPLIT, [budget, left, 0, 0])[1];
    assert_eq!(c.rig.scheduler.global().objects.left(id), 0);
    assert_eq!(attach_from(&mut c, theirs, b), failed(status::NO_MEMORY));
    c.rig.check();
    c.rig.ok(c.p, call::DESTROY, [rest, 0, 0, 0]);
    for &region in &regions[..MAX - 1] {
        assert_eq!(attach_from(&mut c, region, A), Outcome::Reply(OK));
    }
    let (p, last) = regions[MAX - 1];
    let args = [last, A, abi::NO_SLOT, A, 1, 0, 0, 0];
    let refused = c.rig.call8(p, call::REGION_ATTACH, args);
    assert!(matches!(refused, Outcome::Reply([s, ..]) if s != status::OK));
    assert_eq!(attach_from(&mut c, regions[MAX - 1], A), Outcome::Reply(OK));
    c.rig.check();

    // At the ceiling. One already attached may still be attached again, and
    // another domain has its own count.
    assert_eq!(attach_from(&mut c, regions[MAX], A), failed(status::FULL));
    assert_eq!(attach_from(&mut c, regions[0], A), Outcome::Reply(OK));
    assert_eq!(attach_from(&mut c, theirs, b), Outcome::Reply(OK));
    c.rig.check();

    // The end of a region gives its place back, to one and no more.
    let (p, first) = regions[0];
    c.rig.ok(p, call::DELETE, [first, 0, 0, 0]);
    assert_eq!(attach_from(&mut c, regions[MAX], A), Outcome::Reply(OK));
    c.rig.check();

    // So does the end of the source, which detaches all that use it.
    c.rig.ok(c.p, call::DESTROY, [paid, 0, 0, 0]);
    c.rig.check();
    for &region in &regions[1..] {
        assert_eq!(attach_from(&mut c, region, OTHER), Outcome::Reply(OK));
    }
    c.rig.check();

    // And the end of the domain.
    c.rig.ok(c.p, call::DOMAIN_END, [c.child, 0, 0, 0]);
    c.rig.check();
}

#[derive(Clone, Copy, Debug)]
enum Change {
    Map(u64, u64, u64, u64),
    Unmap(u64, u64),
    DeleteSource(bool),
    Reattach,
}

fn changes() -> impl proptest::strategy::Strategy<Value = Vec<Change>> {
    use proptest::prelude::*;
    // Pages at both ends of the region and of its leaf tables.
    let page = prop_oneof![0..4u64, 510..514u64, 1020..1025u64];
    let count = prop_oneof![0..4u64, 511..514u64, Just(1024u64)];
    let change = prop_oneof![
        6 => (page.clone(), 0..3u64, count.clone(), prop_oneof![Just(READ_ONLY), Just(READ_WRITE), Just(99u64)])
            .prop_map(|(p, s, n, m)| Change::Map(p, s, n, m)),
        4 => (page, count).prop_map(|(p, n)| Change::Unmap(p, n)),
        1 => any::<bool>().prop_map(Change::DeleteSource),
        2 => Just(Change::Reattach),
    ];
    prop::collection::vec(change, 1..16)
}

/// What the region calls in `changes` answered and left, with their shared form
/// or their exclusive one.
fn changed(changes: &[Change], shared: bool) -> (Vec<Outcome>, Vec<usize>, Vec<Option<Decoded>>) {
    let mut c = Client::new();
    c.rig.scheduler.set_shared_calls(shared);
    c.a = c.rig.ok(c.p, call::ALLOCATE, [B, 512, 0, 0])[1];
    c.attach();
    let mut answers = Vec::new();
    let mut counts = Vec::new();
    let mut pages = Vec::new();
    for change in changes {
        let (number, args) = match *change {
            Change::Map(page, source, count, mode) => (
                call::REGION_MAP,
                [c.region, page, source, 0, count, mode, 0, 0],
            ),
            Change::Unmap(page, count) => {
                (call::REGION_UNMAP, [c.region, page, count, 0, 0, 0, 0, 0])
            }
            Change::DeleteSource(first) => (
                call::DELETE,
                [if first { c.a } else { c.b }, 0, 0, 0, 0, 0, 0, 0],
            ),
            Change::Reattach => (call::REGION_ATTACH, [c.region, c.a, c.b, EP, 1, 0, 0, 0]),
        };
        let mut outcome = c.rig.call8(c.p, number, args);
        while outcome == Outcome::Blocked {
            outcome = c.rig.step(c.p);
        }
        answers.push(outcome);
        c.rig.check();
        counts.extend([
            c.tables(),
            c.rig.left(c.budget),
            c.rig.frames_used(),
            c.rig.pool_used(),
        ]);
        pages.extend([0, 1, 511, 512, 513, 1023].map(|page| c.page(page)));
    }
    (answers, counts, pages)
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(
        if cfg!(miri) { 2 } else { 64 }
    ))]

    /// `REGION_MAP` and `REGION_UNMAP` with the world shared do what they do
    /// with it exclusive.
    #[test]
    fn pager_shared_region_calls_do_what_exclusive_ones_do(changes in changes()) {
        proptest::prop_assert_eq!(changed(&changes, true), changed(&changes, false));
    }
}

/// Memory that backs a region, destroyed by who made it while the region's
/// manager attaches it again between any two steps.
#[test]
fn a_manager_of_a_region_cannot_keep_a_destroy_going_with_its_memory() {
    let mut c = Client::new();
    let top = c.rig.budget(300);
    let boss = c.rig.spawn(&[], top);
    let sub = c.rig.ok(boss, call::SPLIT, [B, 40, 0, 0])[1];
    let memory = c.rig.ok(boss, call::ALLOCATE, [sub, 2, 0, 0])[1];
    let object = c.rig.object_in(boss, memory).unwrap();
    let theirs = c.rig.scheduler.give(c.rig.domain(boss), memory, c.rig.domain(c.p), rights::ALL);
    let attach = [c.region, theirs, abi::NO_SLOT, EP, 1, 0, 0, 0];
    assert_eq!(c.rig.call8(c.p, call::REGION_ATTACH, attach), Outcome::Reply(OK));
    assert_eq!(c.map(0, 0, READ_ONLY), Outcome::Reply(OK));
    c.rig.paused = true;
    let mut outcome = c.rig.call(boss, call::DESTROY, [sub, 0, 0, 0]);
    let mut steps = 0;
    while outcome == Outcome::Blocked {
        assert!(steps < 60, "the DESTROY does not end");
        let again = c.rig.call8(c.p, call::REGION_ATTACH, attach);
        assert!(matches!(again, Outcome::Reply([status::OK | status::GONE | status::OCCUPIED, ..])), "{again:?}");
        let _ = c.map(0, 0, READ_ONLY);
        outcome = c.rig.step(boss);
        steps += 1;
    }
    assert_eq!(outcome, Outcome::Reply(OK));
    assert!(!c.rig.exists(object));
    c.rig.check();
}

/// Neither memory nor an endpoint that a `REVOKE` has reached is attached to a
/// region, and what was attached before stays.
#[test]
fn a_region_is_not_attached_to_what_a_revoke_has_reached() {
    for memory in [true, false] {
        let mut c = Client::new();
        c.attach();
        let budget = c.rig.budget(300);
        let boss = c.rig.spawn(&[], budget);
        let given = if memory {
            c.rig.ok(boss, call::ALLOCATE, [B, 2, 0, 0])[1]
        } else {
            c.rig.ok(boss, call::CREATE, [B, crate::scheduler::kind::ENDPOINT, 0, 0])[1]
        };
        let lent = super::revoke::reached(&mut c.rig, boss, given, c.p);
        let args = if memory {
            [c.region, lent, c.b, EP, 1, 0, 0, 0]
        } else {
            [c.region, c.a, c.b, lent, 1, 0, 0, 0]
        };
        assert_eq!(c.rig.call8(c.p, call::REGION_ATTACH, args), failed(status::GONE));
        // The one before is whole. Its page goes again, as a region with one
        // keeps its sources.
        assert_eq!(c.map(0, 0, READ_ONLY), Outcome::Reply(OK));
        assert!(matches!(c.rig.call(c.p, call::REGION_UNMAP, [c.region, 0, 1, 0]), Outcome::Reply([status::OK, ..])));
        super::revoke::refused_until_broken_off(&mut c.rig, boss, c.p, &[(call::REGION_ATTACH, args)]);
    }
}
