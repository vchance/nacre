//! Unmap notices and recoverable faults (`docs/ipc.md` 4.15, step 9): what a
//! service that maps memory a client pays for is told when the memory goes,
//! and what becomes of its thread if it was reading it at that moment.

use abi::fault::{access, kind};

use super::harness::{OK, Outcome, Rig, failed};
use crate::cap::{ObjectId, rights};
use crate::fake::FakeContext;
use crate::scheduler::{After, BUDGET_SLOT, Event, NONE, Recovery, UNMAP_PAGES, call, status};
use crate::space::{USER_BASE, USER_END};

const B: u64 = BUDGET_SLOT as u64;
const PAGE: u64 = crate::mm::PAGE as u64;
const AT: u64 = USER_BASE as u64 + 0x40_0000;
/// The guarded routine of the tests, and where it resumes.
const START: u64 = USER_BASE as u64 + 0x100;
const END: u64 = USER_BASE as u64 + 0x140;
const RESUME: u64 = USER_BASE as u64 + 0x180;
const STACK: u64 = USER_BASE as u64 + 0x10_0000;
const BITS: u64 = 0b100;

/// A program on a budget of `pages`, with a notification in the slot given
/// back.
fn service(pages: usize) -> (Rig, usize, u64) {
    let mut rig = Rig::large(8192);
    let budget = rig.budget(pages);
    let p = rig.spawn(&[], budget);
    let notification = rig.ok(p, call::CREATE, [B, 1, 0, 0])[1];
    (rig, p, notification)
}

/// The bits pending in the notification in `slot` of `p`, taken; 0 if none.
fn taken(rig: &mut Rig, p: usize, slot: u64) -> u64 {
    match rig.call(p, call::WAIT, [slot, 0, 0, 0]) {
        Outcome::Reply([status::OK, bits, _]) => bits,
        other => {
            assert_eq!(other, failed(status::TIMED_OUT));
            0
        }
    }
}

fn mapped(rig: &Rig, p: usize, address: u64) -> bool {
    rig.scheduler.mappings(rig.domain(p)).iter().any(|m| m.address as u64 == address)
}

/// A fault of `p` doing `what` at instruction `ip` on `address`: the
/// registers it runs on with, if it does.
fn fault(rig: &mut Rig, p: usize, what: &'static str, ip: u64, address: u64) -> Option<FakeContext> {
    let context = FakeContext {
        entry: ip as usize,
        stack: STACK as usize,
        argument: address as usize,
        result: None,
    };
    let id = rig.scheduler.id(p);
    match rig.scheduler.finish(id, context, Event::Fault(what), rig.core) {
        After::Continue(context) => Some(context),
        After::Stop => {
            assert!(rig.scheduler.park(id).is_none());
            None
        }
        _ => panic!("a fault neither went on nor stopped"),
    }
}

/// A `REVOKE` by whoever the memory came from removes the mapping, and the
/// mapper is told: the bits it asked for, once.
#[test]
fn a_revoked_mapping_signals_its_notice() {
    let (mut rig, p, n) = service(900);
    let memory = rig.ok(p, call::ALLOCATE, [B, 1, 0, 0])[1];
    let through = rig.ok(p, call::DERIVE, [memory, rights::ALL, 0, 0])[1];
    rig.ok(p, call::MAP, [through, AT, n, BITS]);
    assert_eq!(taken(&mut rig, p, n), 0, "nothing before it goes");
    rig.ok(p, call::REVOKE, [memory, 0, 0, 0]);
    assert!(!mapped(&rig, p, AT));
    assert_eq!(taken(&mut rig, p, n), BITS);
    assert_eq!(taken(&mut rig, p, n), 0, "once");
    rig.check();
}

/// The mapper's own `DELETE` is told like any other removal (owner,
/// `docs/review-2026-12-15.md` 12u): a service takes the bit of a session
/// it closed itself and thinks nothing of it.
#[test]
fn the_mappers_own_delete_signals_too() {
    let (mut rig, p, n) = service(900);
    let memory = rig.ok(p, call::ALLOCATE, [B, 1, 0, 0])[1];
    rig.ok(p, call::MAP, [memory, AT, n, BITS]);
    rig.ok(p, call::DELETE, [memory, 0, 0, 0]);
    assert!(!mapped(&rig, p, AT));
    assert_eq!(taken(&mut rig, p, n), BITS);
    rig.check();
}

/// A second thread of `p`'s domain, which the core holds: its slot.
fn second_thread(rig: &mut Rig, p: usize) -> usize {
    let slot = rig.ok(p, call::THREAD_CREATE, [B, crate::scheduler::NO_SLOT, 0, 0])[1];
    rig.ok(p, call::THREAD_START, [slot, START, STACK, 0]);
    let object = rig.object_in(p, slot).unwrap();
    let t = match rig.scheduler.global().objects.get(object) {
        Some(&crate::object::Object::Thread { slot, .. }) => slot,
        _ => panic!("not a thread"),
    };
    let run = rig.world.take_run(rig.scheduler.id(t)).expect("queued by the start");
    assert!(rig.scheduler.admit(run.id(), rig.core).is_some());
    t
}

/// Steps `t`'s call to its end.
fn finish(rig: &mut Rig, t: usize, mut outcome: Outcome) -> Outcome {
    while outcome == Outcome::Blocked {
        outcome = rig.step(t);
    }
    outcome
}

/// Finding R-1 of `docs/review-recover-3-6.md`: a `REVOKE` takes the upper
/// pages of a session's mapping out and is preempted; a worker thread of
/// the service, which has seen its copy fail, deletes the capability and
/// so takes the last page out itself. The thread that waits for notices
/// must still be told.
#[test]
fn a_removal_a_revoke_began_and_the_mappers_delete_finished_is_told() {
    let (mut rig, p, n) = service(4000);
    let pages = 2 * UNMAP_PAGES as u64 + 3;
    let memory = rig.ok(p, call::ALLOCATE, [B, pages, 0, 0])[1];
    let through = rig.ok(p, call::DERIVE, [memory, rights::ALL, 0, 0])[1];
    rig.ok(p, call::MAP, [through, AT, n, BITS]);
    let notification = rig.object_in(p, n).unwrap();
    let worker = second_thread(&mut rig, p);
    rig.paused = true;
    assert_eq!(rig.call(p, call::REVOKE, [memory, 0, 0, 0]), Outcome::Blocked);
    assert!(mapped(&rig, p, AT), "a part of it is left");
    assert!(!rig.can_read(p, (AT + (pages - 1) * PAGE) as usize), "and its end is out");
    assert_eq!(rig.scheduler.notification_bits(notification), 0);
    let deleted = rig.call(worker, call::DELETE, [through, 0, 0, 0]);
    assert_eq!(finish(&mut rig, worker, deleted), Outcome::Reply(OK));
    assert!(!mapped(&rig, p, AT));
    assert_eq!(rig.scheduler.notification_bits(notification), BITS, "told, though its own delete ended it");
    let revoked = rig.step(p);
    assert!(matches!(finish(&mut rig, p, revoked), Outcome::Reply([status::OK, ..])));
    rig.paused = false;
    assert_eq!(taken(&mut rig, p, n), BITS);
    assert_eq!(taken(&mut rig, p, n), 0, "once");
    rig.check();
}

/// The same with the client's budget destroyed under the mapping.
#[test]
fn a_removal_a_destroy_began_and_the_mappers_delete_finished_is_told() {
    let (mut rig, p, n) = service(6000);
    let pages = 2 * UNMAP_PAGES as u64 + 3;
    let client = rig.ok(p, call::SPLIT, [B, 2 * pages, 0, 0])[1];
    let memory = rig.ok(p, call::ALLOCATE, [client, pages, 0, 0])[1];
    rig.ok(p, call::MAP, [memory, AT, n, BITS]);
    let notification = rig.object_in(p, n).unwrap();
    let worker = second_thread(&mut rig, p);
    rig.paused = true;
    assert_eq!(rig.call(p, call::DESTROY, [client, 0, 0, 0]), Outcome::Blocked);
    // Up to the hold that takes pages out of the mapping, and no further.
    while rig.can_read(p, (AT + (pages - 1) * PAGE) as usize) {
        assert_eq!(rig.step(p), Outcome::Blocked);
    }
    assert!(mapped(&rig, p, AT), "a part of it is left");
    assert_eq!(rig.scheduler.notification_bits(notification), 0);
    let deleted = rig.call(worker, call::DELETE, [memory, 0, 0, 0]);
    assert_eq!(finish(&mut rig, worker, deleted), Outcome::Reply(OK));
    assert!(!mapped(&rig, p, AT));
    assert_eq!(rig.scheduler.notification_bits(notification), BITS);
    let destroyed = rig.step(p);
    assert_eq!(finish(&mut rig, p, destroyed), Outcome::Reply(OK));
    rig.paused = false;
    assert_eq!(taken(&mut rig, p, n), BITS);
    rig.check();
}

/// The memory was paid for by a budget split off for a client: destroying
/// that budget takes the mapping from under the service, which is told. A
/// thread that waits for the notice is woken with the bits.
#[test]
fn destroying_the_budget_that_paid_signals_the_notice_and_wakes_a_waiter() {
    let mut rig = Rig::new(8192);
    let budget = rig.budget(900);
    let shared = rig.notification();
    let p = rig.spawn(&[(shared, rights::SIGNAL)], budget);
    let other = rig.budget(100);
    let waiter = rig.spawn(&[(shared, rights::WAIT)], other);
    let sub = rig.ok(p, call::SPLIT, [B, 100, 0, 0])[1];
    let memory = rig.ok(p, call::ALLOCATE, [sub, 2, 0, 0])[1];
    rig.ok(p, call::MAP, [memory, AT, 0, BITS]);
    assert_eq!(rig.call(waiter, call::WAIT, [0, 0, 0, crate::timer::NEVER]), Outcome::Blocked);
    assert_eq!(rig.call(p, call::DESTROY, [sub, 0, 0, 0]), Outcome::Reply(OK));
    assert!(!mapped(&rig, p, AT));
    assert_eq!(rig.woken(waiter), Some([status::OK, BITS, 0]));
    // Its capability is dead; deleting it now has nothing to signal.
    rig.ok(p, call::DELETE, [memory, 0, 0, 0]);
    assert_eq!(rig.call(waiter, call::WAIT, [0, 0, 0, 0]), failed(status::TIMED_OUT));
    rig.check();
}

/// A mapping of many pages is removed over several holds; the notice comes
/// with the last, when the addresses are free, and not before.
#[test]
fn a_mapping_removed_in_steps_signals_when_the_last_page_is_out() {
    let (mut rig, p, n) = service(4000);
    let pages = 2 * UNMAP_PAGES as u64 + 3;
    let memory = rig.ok(p, call::ALLOCATE, [B, pages, 0, 0])[1];
    let through = rig.ok(p, call::DERIVE, [memory, rights::ALL, 0, 0])[1];
    rig.ok(p, call::MAP, [through, AT, n, BITS]);
    rig.paused = true;
    assert_eq!(rig.call(p, call::REVOKE, [memory, 0, 0, 0]), Outcome::Blocked);
    let mut steps = 1;
    loop {
        let there = mapped(&rig, p, AT);
        // The revoker is the only thread here, so the notification is read
        // without a call of its own.
        let pending = {
            let object = rig.object_in(p, n).unwrap();
            rig.scheduler.notification_bits(object)
        };
        assert_eq!(pending != 0, !there, "the notice and the record go together");
        let outcome = rig.step(p);
        steps += 1;
        if outcome != Outcome::Blocked {
            assert_eq!(outcome, Outcome::Reply([status::OK, 1, 0]));
            break;
        }
    }
    assert!(steps >= 3, "more than one hold");
    rig.paused = false;
    assert_eq!(taken(&mut rig, p, n), BITS);
    rig.check();
}

/// A domain maps with a notice and ends: whoever else holds the
/// notification sees the bits, as a supervisor would.
#[test]
fn the_end_of_the_mapping_domain_signals_the_notice() {
    let mut rig = Rig::new(8192);
    let shared = rig.notification();
    let budgets = [rig.budget(300), rig.budget(300)];
    let watcher = rig.spawn(&[(shared, rights::WAIT)], budgets[0]);
    let p = rig.spawn(&[(shared, rights::SIGNAL)], budgets[1]);
    let memory = rig.ok(p, call::ALLOCATE, [B, 1, 0, 0])[1];
    rig.ok(p, call::MAP, [memory, AT, 0, BITS]);
    assert_eq!(rig.call(p, call::EXIT, [0; 4]), Outcome::Ended);
    assert_eq!(taken(&mut rig, watcher, 0), BITS);
    rig.check();
}

/// What `MAP` asks of the notification, and that a program which passes no
/// bits, as every one before 3.6 does, is not asked anything.
#[test]
fn map_checks_the_notification_only_when_bits_are_given() {
    let (mut rig, p, n) = service(900);
    let memory = rig.ok(p, call::ALLOCATE, [B, 1, 0, 0])[1];
    // No bits: the third word is not read, whatever it is, and the
    // mapping's end says nothing.
    for junk in [0, n, memory, 20, NONE, abi::access::READ_WRITE] {
        rig.ok(p, call::MAP, [memory, AT, junk, 0]);
        rig.ok(p, call::DELETE, [memory, 0, 0, 0]);
        let again = rig.ok(p, call::ALLOCATE, [B, 1, 0, 0])[1];
        assert_eq!(again, memory);
    }
    assert_eq!(taken(&mut rig, p, n), 0);
    // Bits: a notification, with the right to signal, and those bits.
    assert_eq!(rig.call(p, call::MAP, [memory, AT, memory, BITS]), failed(status::NO_CAPABILITY));
    assert_eq!(rig.call(p, call::MAP, [memory, AT, 20, BITS]), failed(status::NO_CAPABILITY));
    assert_eq!(rig.call(p, call::MAP, [memory, AT, NONE, BITS]), failed(status::NO_CAPABILITY));
    let waits = rig.ok(p, call::DERIVE, [n, rights::WAIT, 0, 0])[1];
    assert_eq!(rig.call(p, call::MAP, [memory, AT, waits, BITS]), failed(status::NOT_PERMITTED));
    let badged = rig.ok(p, call::DERIVE, [n, rights::SIGNAL, 0b011, 0])[1];
    assert_eq!(rig.call(p, call::MAP, [memory, AT, badged, BITS]), failed(status::NOT_PERMITTED));
    assert!(!mapped(&rig, p, AT), "a refused call maps nothing");
    rig.ok(p, call::MAP, [memory, AT, badged, 0b010]);
    // A second mapping of the same memory has its own notice.
    let through = rig.ok(p, call::DERIVE, [memory, rights::READ, 0, 0])[1];
    rig.ok(p, call::MAP, [through, AT + PAGE, n, 1 << 63]);
    rig.ok(p, call::REVOKE, [memory, 0, 0, 0]);
    assert_eq!(taken(&mut rig, p, n), 1 << 63, "the revoked capability's own mapping stays");
    assert!(mapped(&rig, p, AT));
    rig.check();
}

/// The kernel holds no reference to the notification: it may go first, and
/// then the mapping goes without a word, also to whatever is made next.
#[test]
fn a_notification_that_went_first_is_not_signalled() {
    let (mut rig, p, n) = service(900);
    let object = rig.object_in(p, n).unwrap();
    let memory = rig.ok(p, call::ALLOCATE, [B, 1, 0, 0])[1];
    let through = rig.ok(p, call::DERIVE, [memory, rights::ALL, 0, 0])[1];
    rig.ok(p, call::MAP, [through, AT, n, BITS]);
    rig.ok(p, call::DELETE, [n, 0, 0, 0]);
    assert!(!rig.exists(object), "the mapping did not keep it");
    let next = rig.ok(p, call::CREATE, [B, 1, 0, 0])[1];
    rig.ok(p, call::REVOKE, [memory, 0, 0, 0]);
    assert!(!mapped(&rig, p, AT));
    assert_eq!(taken(&mut rig, p, next), 0);
    rig.check();
}

/// A `MAP` that is refused half way unmaps what it mapped and answers the
/// error: that is all the telling there is.
#[test]
fn a_map_that_fails_gives_no_notice() {
    let (mut rig, p, n) = service(900);
    let two = rig.ok(p, call::ALLOCATE, [B, 2, 0, 0])[1];
    let one = rig.ok(p, call::ALLOCATE, [B, 1, 0, 0])[1];
    rig.ok(p, call::MAP, [one, AT + PAGE, 0, 0]);
    // Its second page is taken.
    assert_eq!(rig.call(p, call::MAP, [two, AT, n, BITS]), failed(status::BAD_ADDRESS));
    assert_eq!(taken(&mut rig, p, n), 0);
    rig.check();
}

/// `RECOVER` takes a range of program memory and an address in it to go on
/// at, replaces what was set, and is removed by three zeroes.
#[test]
fn recover_checks_its_range() {
    let (mut rig, p, _) = service(300);
    let range = |rig: &Rig| rig.scheduler.global().domains[rig.domain(p)].as_ref().unwrap().recovery;
    let (base, end) = (USER_BASE as u64, USER_END as u64);
    for (args, status) in [
        ([START, START, RESUME], status::INVALID),
        ([END, START, RESUME], status::INVALID),
        ([0, 0, RESUME], status::INVALID),
        ([base - 1, END, RESUME], status::BAD_ADDRESS),
        ([START, end + 1, RESUME], status::BAD_ADDRESS),
        ([START, END, 0], status::BAD_ADDRESS),
        ([START, END, end], status::BAD_ADDRESS),
        ([0, END, RESUME], status::BAD_ADDRESS),
    ] {
        let [a, b, c] = args;
        assert_eq!(rig.call(p, call::RECOVER, [a, b, c, 0]), failed(status), "{args:x?}");
        assert_eq!(range(&rig), None);
    }
    rig.ok(p, call::RECOVER, [START, END, RESUME, 0]);
    assert_eq!(range(&rig), Some(Recovery { start: START, end: END, resume: RESUME }));
    // A refused call leaves what was set.
    assert_eq!(rig.call(p, call::RECOVER, [END, START, RESUME, 0]), failed(status::INVALID));
    assert!(range(&rig).is_some());
    rig.ok(p, call::RECOVER, [base, end, START, 0]);
    assert_eq!(range(&rig), Some(Recovery { start: base, end, resume: START }));
    rig.ok(p, call::RECOVER, [0, 0, 0, 0]);
    assert_eq!(range(&rig), None);
}

/// A data fault at an instruction in the range: the thread runs on at the
/// resume address with the address it could not reach, and nothing else
/// about it is changed. One instruction outside the range, it dies as ever.
#[test]
fn a_data_fault_in_the_range_resumes_with_the_address() {
    let (mut rig, p, _) = service(300);
    rig.ok(p, call::RECOVER, [START, END, RESUME, 0]);
    for (what, ip) in [("read", START), ("write", START + 8), ("read", END - 1)] {
        let context = fault(&mut rig, p, what, ip, AT + 0x123).expect("it runs on");
        assert_eq!((context.entry as u64, context.argument as u64), (RESUME, AT + 0x123));
        assert_eq!(context.stack as u64, STACK);
        assert!(context.result.is_none(), "no call was answered: its registers are its own");
        assert!(rig.scheduler.alive(p));
    }
    // Recovered faults are not faults for a handler: none was delivered,
    // resumed, ended or left unhandled. They are counted on their own.
    let d = rig.domain(p);
    assert_eq!(rig.scheduler.metrics().domain_faults(d), [0; 4]);
    assert_eq!(rig.scheduler.metrics().domain_faults_recovered(d), 3);
    assert!(fault(&mut rig, p, "read", END, AT).is_none(), "the end is not in the range");
    assert!(!rig.scheduler.alive(p));
    rig.check();
}

/// Only reading and writing recover: a fault fetching an instruction, an
/// illegal instruction and a breakpoint in the range are a program's bugs.
#[test]
fn only_data_faults_recover() {
    for what in ["execute", "illegal", "breakpoint", "other"] {
        let (mut rig, p, _) = service(300);
        rig.ok(p, call::RECOVER, [START, END, RESUME, 0]);
        assert!(fault(&mut rig, p, what, START, AT).is_none(), "{what}");
        assert!(!rig.scheduler.alive(p), "{what}");
    }
    // And with the range removed, a data fault too.
    let (mut rig, p, _) = service(300);
    rig.ok(p, call::RECOVER, [START, END, RESUME, 0]);
    rig.ok(p, call::RECOVER, [0, 0, 0, 0]);
    assert!(fault(&mut rig, p, "read", START, AT).is_none());
    assert!(!rig.scheduler.alive(p));
}

/// The range is the domain's own: another domain's faults at the same
/// addresses are its own affair, and a new domain in the slot starts with
/// none.
#[test]
fn the_range_belongs_to_one_domain() {
    let mut rig = Rig::new(8192);
    let budgets: [ObjectId; 2] = [rig.budget(300), rig.budget(300)];
    let p = rig.spawn(&[], budgets[0]);
    let q = rig.spawn(&[], budgets[1]);
    rig.ok(p, call::RECOVER, [START, END, RESUME, 0]);
    assert!(fault(&mut rig, q, "read", START, AT).is_none());
    assert!(!rig.scheduler.alive(q));
    assert!(fault(&mut rig, p, "read", START, AT).is_some());
    let d = rig.domain(p);
    assert_eq!(rig.scheduler.metrics().domain_faults_recovered(d), 1);
    assert_eq!(rig.call(p, call::EXIT, [0; 4]), Outcome::Ended);
    assert!(
        rig.world.log().iter().any(|line| line.ends_with(", 1 faults recovered")),
        "the exit line says how many: {:?}",
        rig.world.log()
    );
    let budget = rig.budget(300);
    let next = rig.spawn(&[], budget);
    if rig.domain(next) == d {
        assert_eq!(rig.scheduler.global().domains[d].as_ref().unwrap().recovery, None);
        assert_eq!(rig.scheduler.metrics().domain_faults_recovered(d), 0, "a new domain counts anew");
    }
    assert!(fault(&mut rig, next, "read", START, AT).is_none());
}

/// The whole of what step 9 is for: a service copies from memory a client's
/// budget paid for when the budget is destroyed. Its next read faults in
/// its copy routine, it goes on at the routine's error exit, and the notice
/// is waiting for it.
#[test]
fn a_service_reading_a_dead_clients_memory_gets_an_error_and_the_notice() {
    let (mut rig, p, n) = service(900);
    rig.ok(p, call::RECOVER, [START, END, RESUME, 0]);
    let client = rig.ok(p, call::SPLIT, [B, 100, 0, 0])[1];
    let memory = rig.ok(p, call::ALLOCATE, [client, 4, 0, 0])[1];
    rig.ok(p, call::MAP, [memory, AT, n, BITS]);
    assert!(rig.can_read(p, AT as usize + 3 * PAGE as usize));
    rig.ok(p, call::DESTROY, [client, 0, 0, 0]);
    assert!(!rig.can_read(p, AT as usize));
    let context = fault(&mut rig, p, "read", START + 4, AT + 8).expect("the service lives");
    assert_eq!((context.entry as u64, context.argument as u64), (RESUME, AT + 8));
    assert_eq!(taken(&mut rig, p, n), BITS);
    assert_eq!(rig.call(p, call::MAP, [memory, AT, n, BITS]), failed(status::GONE));
    rig.check();
}

/// The words of a fault report the recovery reads are the ones a handler
/// would be told.
#[test]
fn the_kinds_the_fake_reports() {
    use crate::scheduler::Host;
    let context = FakeContext { entry: 1, stack: 2, argument: 3, result: None };
    let report = crate::fake::Fake::report_fault(&"read", &context);
    assert_eq!((report.kind, report.access, report.address, report.ip), (kind::MEMORY, access::READ, 3, 1));
}
