//! Device memory, interrupts and ports (`docs/devices.md`), on the fake
//! machine's devices and interrupt controller.

use super::admission::{context, set};
use super::harness::{OK, Outcome, Rig, batches, failed};
use crate::cap::{ObjectId, rights};
use crate::fake::{COM_PORTS, CONSOLE_LINE, DEVICE_BASE, DEVICE_PAGES, decode};
use crate::mm::PAGE;
use crate::scheduler::{BUDGET_SLOT, NONE, call, status};
use crate::space::USER_BASE;
use crate::timer::NEVER;

const BUDGET: usize = 600;
const B: u64 = BUDGET_SLOT as u64;
const DEVICE: u64 = DEVICE_BASE as u64;
const AT: u64 = USER_BASE as u64 + 0x40_0000;
const LINE: u64 = 33;

/// The slots every program of these tests starts with.
const CONTROL: u64 = 0;
const NOTIFY: u64 = 1;
const ENDPOINT: u64 = 2;

struct World {
    rig: Rig,
    p: usize,
    control: ObjectId,
    notification: ObjectId,
    endpoint: ObjectId,
    budget: ObjectId,
}

fn world() -> World {
    let mut rig = Rig::new(2048);
    let control = rig.control();
    let notification = rig.notification();
    let endpoint = rig.endpoint();
    let reply = rig.reply();
    // The last slot, 4: a print capability.
    let print = rig.service(crate::object::Service::Print);
    let budget = rig.budget(BUDGET);
    let p = rig.spawn(
        &[
            (control, rights::CONTROL),
            (notification, rights::SIGNAL | rights::WAIT),
            (endpoint, rights::SEND | rights::RECEIVE | rights::GRANT),
            (reply, 0),
            (print, rights::WRITE),
        ],
        budget,
    );
    World {
        rig,
        p,
        control,
        notification,
        endpoint,
        budget,
    }
}

impl World {
    fn ok(&mut self, number: u64, args: [u64; 4]) -> u64 {
        self.rig.ok(self.p, number, args)[1]
    }

    fn memory(&mut self, base: u64, pages: u64) -> u64 {
        self.ok(call::DEVICE_MEMORY, [CONTROL, base, pages, 0])
    }

    fn line(&mut self, line: u64) -> u64 {
        self.ok(call::INTERRUPT_CREATE, [CONTROL, line, 0, 0])
    }

    fn ports(&mut self, first: u16, count: u16) -> u64 {
        self.ok(call::PORTS_CREATE, [CONTROL, u64::from(first), u64::from(count), 0])
    }

    fn refused(&mut self, number: u64, args: [u64; 4], status: u64) {
        assert_eq!(
            self.rig.call(self.p, number, args),
            failed(status),
            "call {number} {args:x?}"
        );
    }

    /// Another program, with a notification of its own in slot 1 and no
    /// device control, and the interrupt or other capability in `slot` of
    /// `p`, derived with `keep`, after those.
    fn other(&mut self, slots: &[(u64, u64)]) -> (usize, Vec<u64>) {
        let notification = self.rig.notification();
        let budget = self.rig.budget(BUDGET);
        let q = self.rig.spawn(
            &[
                (self.control, 0),
                (notification, rights::SIGNAL | rights::WAIT),
            ],
            budget,
        );
        let given = slots
            .iter()
            .map(|&(slot, keep)| {
                self.rig.scheduler.give(self.rig.domain(self.p), slot, self.rig.domain(q), keep)
            })
            .collect();
        (q, given)
    }

    fn fire(&mut self, line: u64) {
        // As the machine does it: only an unmasked line interrupts, and the
        // handler masks it before the scheduler hears of it.
        assert!(self.rig.world.unmasked(line as u32), "a masked line cannot fire");
        self.rig.scheduler.interrupt(line as u32);
        self.rig.collect();
    }

    fn entry(&self, p: usize, address: u64) -> Option<crate::fake::Decoded> {
        let d = self.rig.domain(p);
        let entry = self.rig.scheduler.inspect(d, |m| m.space.entry(address as usize).map(decode));
        entry.expect("alive")
    }
}

#[test]
fn device_memory_is_mapped_uncached_never_executable_and_never_charged_as_ram() {
    let mut w = world();
    let used = w.rig.frames_used();
    let left = w.rig.left(w.budget);
    let memory = w.memory(DEVICE, 2);
    // No frames for the object but its share of a kernel chunk; no charge.
    assert!(w.rig.frames_used() <= used + 1);
    assert_eq!(w.rig.left(w.budget), left);
    assert_eq!(w.rig.rights_in(w.p, memory), Some(rights::READ | rights::WRITE));
    let maps = w.rig.world.window_maps();
    let synced = w.rig.world.synced().len();
    w.ok(call::MAP, [memory, AT, 0, 0]);
    // Neither zeroed nor touched in any way.
    assert_eq!(w.rig.world.window_maps(), maps);
    assert_eq!(w.rig.world.synced().len(), synced);
    for k in 0..2 {
        let entry = w.entry(w.p, AT + k * PAGE as u64).expect("mapped");
        assert_eq!(entry.address, DEVICE_BASE + k as usize * PAGE);
        assert!(entry.device && entry.writable && entry.user && !entry.executable);
    }
    // A read-only derivation maps read-only, still as a device.
    let read_only = w.ok(call::DERIVE, [memory, rights::READ, 0, 0]);
    w.ok(call::MAP, [read_only, AT + 0x1_0000, 0, 0]);
    let entry = w.entry(w.p, AT + 0x1_0000).expect("mapped");
    assert!(entry.device && !entry.writable && !entry.executable);
    // The kernel does not read device registers for a program.
    w.refused(call::PRINT, [4, AT, 8, 0], status::BAD_ADDRESS);
    // Not executable: the capability has no such right.
    let child = w.ok(call::DOMAIN_CREATE, [B, 0, 0, 0]);
    w.refused(
        call::MAP_INTO,
        [child, memory, AT, abi::access::READ_EXECUTE],
        status::NOT_PERMITTED,
    );
    w.ok(call::MAP_INTO, [child, memory, AT, abi::access::READ_WRITE]);
    w.rig.check();
}

#[test]
fn the_calls_that_make_devices_refuse_what_they_should() {
    let mut w = world();
    // A capability that is not the device control, an empty slot, and one
    // without the right.
    w.refused(call::DEVICE_MEMORY, [B, DEVICE, 1, 0], status::NO_CAPABILITY);
    w.refused(call::DEVICE_MEMORY, [20, DEVICE, 1, 0], status::NO_CAPABILITY);
    w.refused(call::INTERRUPT_CREATE, [NOTIFY, LINE, 0, 0], status::NO_CAPABILITY);
    w.refused(call::PORTS_CREATE, [ENDPOINT, 0x3f8, 8, 0], status::NO_CAPABILITY);
    let (q, _) = w.other(&[]);
    assert_eq!(
        w.rig.call(q, call::INTERRUPT_CREATE, [CONTROL, LINE, 0, 0]),
        failed(status::NOT_PERMITTED)
    );
    // Memory: arguments, then RAM, the kernel's own devices and everything
    // else that is not on the machine's list.
    for (base, pages) in [
        (DEVICE + 1, 1),
        (DEVICE, 0),
        (DEVICE, abi::device::MAX_PAGES + 1),
        (u64::MAX - 0xfff, 2),
        (1 << 48, 1),
    ] {
        w.refused(call::DEVICE_MEMORY, [CONTROL, base, pages, 0], status::INVALID);
    }
    for (base, pages) in [
        (0, 1),
        (0x4000_0000, 16),
        (0x0800_0000, 1),
        (DEVICE - PAGE as u64, 2),
        (DEVICE, DEVICE_PAGES as u64 + 1),
    ] {
        w.refused(call::DEVICE_MEMORY, [CONTROL, base, pages, 0], status::NOT_PERMITTED);
    }
    // Lines: the timer's, another that is not a device's, and huge numbers.
    for line in [0, 27, 64, u64::from(u32::MAX), u64::MAX] {
        w.refused(call::INTERRUPT_CREATE, [CONTROL, line, 0, 0], status::NOT_PERMITTED);
    }
    // Ports.
    for (first, count) in [(0x3f8, 0), (0x1_0000, 1), (0xffff, 2), (0x3f8, u64::MAX)] {
        w.refused(call::PORTS_CREATE, [CONTROL, first, count, 0], status::INVALID);
    }
    for (first, count) in [(0x20, 2), (0x40, 4), (0x3f8, 9), (0xcf8, 8)] {
        w.refused(call::PORTS_CREATE, [CONTROL, first, count, 0], status::NOT_PERMITTED);
    }
    // One holder of each: a second request that overlaps is refused.
    w.memory(DEVICE + PAGE as u64, 2);
    w.line(LINE);
    w.ports(0x3f8, 8);
    for (number, args) in [
        (call::DEVICE_MEMORY, [CONTROL, DEVICE, 2, 0]),
        (call::DEVICE_MEMORY, [CONTROL, DEVICE + 2 * PAGE as u64, 1, 0]),
        (call::INTERRUPT_CREATE, [CONTROL, LINE, 0, 0]),
        (call::PORTS_CREATE, [CONTROL, 0x3ff, 1, 0]),
    ] {
        w.refused(number, args, status::FULL);
    }
    // Next to each other is not overlapping.
    w.memory(DEVICE, 1);
    w.ports(0x2f8, 8);
    w.line(LINE + 1);
    w.rig.check();
}

#[test]
fn a_machine_without_ports_says_so() {
    let mut w = world();
    w.rig.world.without_ports();
    w.refused(call::PORTS_CREATE, [CONTROL, 0x3f8, 8, 0], status::INVALID);
}

#[test]
fn a_full_table_and_a_full_kernel_refuse_and_take_nothing() {
    let mut w = world();
    while matches!(
        w.rig.call(w.p, call::DERIVE, [NOTIFY, rights::ALL, 0, 0]),
        Outcome::Reply([status::OK, ..])
    ) {}
    w.refused(call::INTERRUPT_CREATE, [CONTROL, LINE, 0, 0], status::OCCUPIED);
    // Once there is room, the line is still free.
    w.ok(call::DELETE, [20, 0, 0, 0]);
    w.line(LINE);
    // Every device slot taken, by two programs with the control, since one
    // table holds fewer than there are slots.
    drop(w);
    let mut w = world();
    let (q, given) = w.other(&[(CONTROL, rights::CONTROL)]);
    for k in 0..16 {
        w.memory(DEVICE + k * PAGE as u64, 1);
    }
    for k in 0..8 {
        w.rig.ok(q, call::INTERRUPT_CREATE, [given[0], 32 + k, 0, 0]);
        w.rig.ok(q, call::PORTS_CREATE, [given[0], 0x3f8 + k, 1, 0]);
    }
    w.refused(call::INTERRUPT_CREATE, [CONTROL, 52, 0, 0], status::NO_MEMORY);
    // One given up makes room (slot 4 is the print capability: the first of the rest is 5).
    w.ok(call::DELETE, [5, 0, 0, 0]);
    w.line(52);
}

#[test]
fn an_interrupt_signals_is_masked_and_is_unmasked_by_ack() {
    let mut w = world();
    let line = w.line(LINE);
    // Masked until something is bound.
    assert!(!w.rig.world.unmasked(LINE as u32));
    w.refused(call::INTERRUPT_ACK, [line, 0, 0, 0], status::INVALID);
    w.rig.core = 2;
    w.ok(call::INTERRUPT_BIND, [line, NOTIFY, 0b100, 0]);
    assert!(w.rig.world.unmasked(LINE as u32));
    assert_eq!(w.rig.world.route(LINE as u32), Some(2), "the binder's core");
    // Fired before anyone waits: the bits are there to collect.
    w.fire(LINE);
    assert!(!w.rig.world.unmasked(LINE as u32));
    assert_eq!(w.ok(call::WAIT, [NOTIFY, 0, 0, NEVER]), 0b100);
    w.ok(call::INTERRUPT_ACK, [line, 0, 0, 0]);
    assert!(w.rig.world.unmasked(LINE as u32));
    // Fired while the driver waits: it wakes.
    assert_eq!(
        w.rig.call(w.p, call::WAIT, [NOTIFY, 0, 0, NEVER]),
        Outcome::Blocked
    );
    // It is not stuck: the line may still fire.
    assert!(!w.rig.scheduler.end_if_stuck(|| true, format_args!("stuck")));
    w.fire(LINE);
    assert_eq!(w.rig.woken(w.p), Some([status::OK, 0b100, 0]));
    assert_eq!(w.rig.scheduler.interrupt_count(LINE as u32), 2);
    // A second ACK of a line that is not masked changes nothing.
    w.ok(call::INTERRUPT_ACK, [line, 0, 0, 0]);
    w.ok(call::INTERRUPT_ACK, [line, 0, 0, 0]);
    // A spurious delivery for a line nobody holds masks it and no more.
    w.rig.scheduler.interrupt(63);
    w.rig.check();
}

#[test]
fn a_bind_is_refused_for_the_wrong_capabilities_and_bits() {
    let mut w = world();
    let line = w.line(LINE);
    w.refused(call::INTERRUPT_BIND, [NOTIFY, NOTIFY, 1, 0], status::NO_CAPABILITY);
    w.refused(call::INTERRUPT_BIND, [line, ENDPOINT, 1, 0], status::NO_CAPABILITY);
    w.refused(call::INTERRUPT_BIND, [line, NOTIFY, 0, 0], status::INVALID);
    let deaf = w.ok(call::DERIVE, [NOTIFY, rights::WAIT, 0, 0]);
    w.refused(call::INTERRUPT_BIND, [line, deaf, 1, 0], status::NOT_PERMITTED);
    let badged = w.ok(call::DERIVE, [NOTIFY, rights::SIGNAL, 0b10, 0]);
    w.refused(call::INTERRUPT_BIND, [line, badged, 0b11, 0], status::NOT_PERMITTED);
    w.ok(call::INTERRUPT_BIND, [line, badged, 0b10, 0]);
    let weak = w.ok(call::DERIVE, [line, 0, 0, 0]);
    w.refused(call::INTERRUPT_BIND, [weak, NOTIFY, 1, 0], status::NOT_PERMITTED);
    w.refused(call::INTERRUPT_ACK, [weak, 0, 0, 0], status::NOT_PERMITTED);
    w.refused(call::INTERRUPT_ACK, [NOTIFY, 0, 0, 0], status::NO_CAPABILITY);
    w.refused(call::INTERRUPT_ACK, [NONE, 0, 0, 0], status::NO_CAPABILITY);
    w.rig.check();
}

#[test]
fn revoking_an_interrupt_masks_the_line_and_ends_the_binding() {
    let mut w = world();
    let line = w.line(LINE);
    let (q, given) = w.other(&[(line, rights::CONTROL)]);
    w.rig.ok(q, call::INTERRUPT_BIND, [given[0], 1, 1, 0]);
    assert!(w.rig.world.unmasked(LINE as u32));
    w.ok(call::REVOKE, [line, 0, 0, 0]);
    assert!(!w.rig.world.unmasked(LINE as u32));
    w.rig.scheduler.interrupt(LINE as u32);
    w.rig.collect();
    assert_eq!(
        w.rig.call(q, call::WAIT, [1, 0, 0, 0]),
        failed(status::TIMED_OUT),
        "a revoked driver hears nothing more"
    );
    assert_eq!(
        w.rig.call(q, call::INTERRUPT_ACK, [given[0], 0, 0, 0]),
        failed(status::NO_CAPABILITY)
    );
    // The holder can still use it, and another line's claim is untouched.
    w.ok(call::INTERRUPT_BIND, [line, NOTIFY, 1, 0]);
    assert!(w.rig.world.unmasked(LINE as u32));
    // Deleting the capability it was bound through masks it too.
    w.ok(call::DELETE, [line, 0, 0, 0]);
    assert!(!w.rig.world.unmasked(LINE as u32));
    // It was the last: the line can be asked for again.
    w.line(LINE);
    w.rig.check();
}

#[test]
fn a_driver_that_ends_leaves_the_line_masked_and_its_mappings_gone() {
    let mut w = world();
    let line = w.line(LINE);
    let memory = w.memory(DEVICE, 1);
    let ports = w.ports(0x3f8, 8);
    let (q, given) = w.other(&[
        (line, rights::CONTROL),
        (memory, rights::READ | rights::WRITE),
        (ports, rights::READ | rights::WRITE),
    ]);
    w.rig.ok(q, call::INTERRUPT_BIND, [given[0], 1, 1, 0]);
    w.rig.ok(q, call::MAP, [given[1], AT, 0, 0]);
    let d = w.rig.domain(q);
    assert_eq!(w.rig.world.ports(d), vec![COM_PORTS[0]]);
    w.rig.scheduler.interrupt(LINE as u32);
    w.rig.collect();
    assert_eq!(w.rig.call(q, call::EXIT, [0; 4]), Outcome::Ended);
    assert!(!w.rig.world.unmasked(LINE as u32));
    assert_eq!(w.rig.world.ports(d), vec![]);
    w.rig.scheduler.interrupt(LINE as u32);
    // The holder that gave it still has everything.
    w.ok(call::INTERRUPT_BIND, [line, NOTIFY, 1, 0]);
    w.ok(call::MAP, [memory, AT, 0, 0]);
    w.rig.check();
}

#[test]
fn deleting_the_last_capability_to_device_memory_unmaps_it_everywhere() {
    let mut w = world();
    let memory = w.memory(DEVICE, 2);
    let child = w.ok(call::DOMAIN_CREATE, [B, 0, 0, 0]);
    w.ok(call::MAP_INTO, [child, memory, AT, abi::access::READ_WRITE]);
    w.ok(call::MAP, [memory, AT, 0, 0]);
    let spare = w.ok(call::DERIVE, [memory, rights::ALL, 0, 0]);
    // Not the last: what was mapped through this one goes, `MAP_INTO` stays.
    w.ok(call::DELETE, [memory, 0, 0, 0]);
    assert!(w.entry(w.p, AT).is_none());
    let before = w.rig.world.unmapped().len();
    let used = |w: &World| {
        let s = &w.rig.scheduler;
        let all: Vec<_> = (0..crate::scheduler::MAX_DOMAINS).flat_map(|d| s.mappings(d)).collect();
        let global = s.global();
        all.iter()
            // Not what the programs themselves were loaded into.
            .filter(|m| matches!(global.objects.get(m.object), Some(crate::object::Object::DeviceMemory { .. })))
            .count()
    };
    assert_eq!(used(&w), 1);
    w.ok(call::DELETE, [spare, 0, 0, 0]);
    assert_eq!(used(&w), 0, "the last capability takes the mapping in the child");
    assert!(w.rig.world.unmapped().len() > before, "with a shootdown");
    // And the range is free again.
    w.memory(DEVICE, 2);
    w.rig.check();
}

/// The same with many mappings, which one hold does not remove: the last
/// capability is being deleted while the mappings of the device, in whatever
/// domain, go a bounded number a hold (`docs/realtime.md` section 7).
#[test]
fn the_last_capability_to_device_memory_with_many_mappings_goes_in_steps() {
    use crate::scheduler::UNMAP_BATCH;
    let mut w = world();
    let memory = w.memory(DEVICE, 1);
    let child = w.ok(call::DOMAIN_CREATE, [B, 0, 0, 0]);
    let n = batches(3) * UNMAP_BATCH + 2;
    for k in 0..n as u64 {
        let at = AT + k * PAGE as u64;
        w.ok(call::MAP_INTO, [child, memory, at, abi::access::READ_WRITE]);
    }
    let used = |w: &World| {
        let s = &w.rig.scheduler;
        let all: Vec<_> = (0..crate::scheduler::MAX_DOMAINS).flat_map(|d| s.mappings(d)).collect();
        let global = s.global();
        all.iter()
            .filter(|m| matches!(global.objects.get(m.object), Some(crate::object::Object::DeviceMemory { .. })))
            .count()
    };
    assert_eq!(used(&w), n);
    w.rig.paused = true;
    assert_eq!(w.rig.call(w.p, call::DELETE, [memory, 0, 0, 0]), Outcome::Blocked);
    let mut holds = 1;
    loop {
        let (left, shot) = (used(&w), w.rig.world.unmapped().len());
        assert!(left < n, "a hold removes some");
        // The device is still claimed while its last capability is going.
        w.rig.check();
        let outcome = w.rig.step(w.p);
        holds += 1;
        let gone = left - used(&w);
        assert!(gone <= UNMAP_BATCH, "a hold removed {gone} mappings");
        assert_eq!(w.rig.world.unmapped().len() - shot, usize::from(gone != 0));
        if outcome != Outcome::Blocked {
            assert_eq!(outcome, Outcome::Reply(OK));
            break;
        }
    }
    assert_eq!(holds, n.div_ceil(UNMAP_BATCH));
    assert_eq!(used(&w), 0);
    w.rig.paused = false;
    // The range is free again.
    w.memory(DEVICE, 1);
    w.rig.check();
}

#[test]
fn revoking_device_memory_unmaps_what_was_derived() {
    let mut w = world();
    let memory = w.memory(DEVICE, 1);
    let (q, given) = w.other(&[(memory, rights::READ | rights::WRITE)]);
    w.rig.ok(q, call::MAP, [given[0], AT, 0, 0]);
    assert!(w.entry(q, AT).is_some());
    w.ok(call::REVOKE, [memory, 0, 0, 0]);
    assert!(w.entry(q, AT).is_none());
    assert_eq!(
        w.rig.call(q, call::MAP, [given[0], AT, 0, 0]),
        failed(status::NO_CAPABILITY)
    );
    w.rig.check();
}

#[test]
fn a_domains_ports_follow_its_capabilities() {
    let mut w = world();
    let d = w.rig.domain(w.p);
    let com1 = w.ports(0x3f8, 8);
    assert_eq!(w.rig.world.ports(d), vec![COM_PORTS[0]]);
    let com2 = w.ports(0x2f8, 8);
    assert_eq!(w.rig.world.ports(d), COM_PORTS.to_vec());
    // A capability without both rights gives nothing.
    let (q, _) = w.other(&[(com1, rights::READ)]);
    assert_eq!(w.rig.world.ports(w.rig.domain(q)), vec![]);
    w.ok(call::DELETE, [com2, 0, 0, 0]);
    assert_eq!(w.rig.world.ports(d), vec![COM_PORTS[0]]);
    // Given to a child, and taken back.
    let child = w.ok(call::DOMAIN_CREATE, [B, 0, 0, 0]);
    let all = [child, com1, 0, rights::ALL, 0, 0, 0, 0];
    assert_eq!(
        w.rig.call8(w.p, call::DOMAIN_GIVE, all),
        Outcome::Reply(OK)
    );
    let e = *w.rig.world.started().last().expect("a child");
    assert_eq!(w.rig.world.ports(e), vec![COM_PORTS[0]]);
    w.ok(call::REVOKE, [com1, 0, 0, 0]);
    assert_eq!(w.rig.world.ports(e), vec![]);
    assert_eq!(w.rig.world.ports(d), vec![COM_PORTS[0]], "the source stays");
    w.ok(call::DELETE, [com1, 0, 0, 0]);
    assert_eq!(w.rig.world.ports(d), vec![]);
    w.rig.check();
}

/// More is derived from it than one hold hands up, and the thread that deletes
/// it is stopped after the first: the right to the ports is gone all the same.
#[test]
fn ports_go_in_the_first_hold_of_a_delete_that_is_never_finished() {
    let mut w = world();
    let (p, d) = (w.p, w.rig.domain(w.p));
    let com1 = w.ports(0x3f8, 8);
    let others = w.rig.derive_many(p, com1, rights::ALL);
    let thread = w.rig.second_thread(p);
    assert_eq!(w.rig.world.ports(d), vec![COM_PORTS[0]]);
    w.rig.delete_and_stop(p, thread, com1, |rig| {
        assert_eq!(rig.world.ports(d), vec![], "gone in the first hold");
    });
    // The others keep theirs; with the last of them the claim ends, though
    // the slot is still taken.
    for (q, slots) in others {
        let e = w.rig.domain(q);
        assert_eq!(w.rig.world.ports(e), vec![COM_PORTS[0]]);
        for slot in slots {
            w.rig.ok(q, call::DELETE, [slot, 0, 0, 0]);
        }
        assert_eq!(w.rig.world.ports(e), vec![]);
    }
    w.ports(0x3f8, 8);
    w.ok(call::DELETE, [com1, 0, 0, 0]);
    assert_eq!(w.rig.world.ports(d), vec![COM_PORTS[0]], "the new one's");
    w.rig.check();
}

/// As above: a line bound through the capability is masked and bound no more.
#[test]
fn an_interrupt_goes_in_the_first_hold_of_a_delete_that_is_never_finished() {
    let mut w = world();
    let p = w.p;
    let line = w.line(LINE);
    let others = w.rig.derive_many(p, line, rights::ALL);
    let thread = w.rig.second_thread(p);
    w.ok(call::INTERRUPT_BIND, [line, NOTIFY, 1, 0]);
    assert!(w.rig.world.unmasked(LINE as u32));
    w.rig.delete_and_stop(p, thread, line, |rig| {
        assert!(!rig.world.unmasked(LINE as u32), "masked in the first hold");
    });
    w.rig.scheduler.interrupt(LINE as u32);
    w.rig.collect();
    assert_eq!(w.rig.call(p, call::WAIT, [NOTIFY, 0, 0, 0]), failed(status::TIMED_OUT));
    for (q, slots) in others {
        for slot in slots {
            w.rig.ok(q, call::DELETE, [slot, 0, 0, 0]);
        }
    }
    // Nobody holds it: the line can be asked for again.
    w.line(LINE);
    w.ok(call::DELETE, [line, 0, 0, 0]);
    w.rig.check();
}

#[test]
fn moving_a_device_capability_moves_the_ports_and_keeps_the_binding() {
    let mut w = world();
    let line = w.line(LINE);
    let ports = w.ports(0x3f8, 8);
    w.ok(call::INTERRUPT_BIND, [line, NOTIFY, 1, 0]);
    let reply = w.rig.reply();
    let budget = w.rig.budget(BUDGET);
    let q = w.rig.spawn(&[(w.endpoint, rights::RECEIVE), (reply, 0)], budget);
    assert_eq!(
        w.rig
            .call(q, call::RECEIVE, [1 << 16 | 4 << 32, 0, NONE, NEVER]),
        Outcome::Blocked
    );
    let slots = line | ports << 16 | 0xffff_ffff_0000_0000;
    let args = [ENDPOINT, abi::info::MOVE, slots, NEVER, 0, 0, 0, 0];
    assert_eq!(w.rig.call8(w.p, call::SEND, args), Outcome::Reply(OK));
    assert!(w.rig.woken(q).is_some());
    // The binding goes with the capability, and ends when its new holder
    // deletes it.
    assert!(w.rig.world.unmasked(LINE as u32));
    assert_eq!(w.rig.world.ports(w.rig.domain(w.p)), vec![]);
    assert_eq!(w.rig.world.ports(w.rig.domain(q)), vec![COM_PORTS[0]]);
    assert_eq!(w.rig.call(q, call::EXIT, [0; 4]), Outcome::Ended);
    assert!(!w.rig.world.unmasked(LINE as u32));
    w.rig.check();
}

#[test]
fn a_bound_notification_outlives_its_capability_and_goes_with_the_binding() {
    let mut w = world();
    let line = w.line(LINE);
    let made = w.ok(call::CREATE, [B, 1, 0, 0]);
    let object = w.rig.object_in(w.p, made).expect("a notification");
    w.ok(call::INTERRUPT_BIND, [line, made, 1, 0]);
    w.ok(call::DELETE, [made, 0, 0, 0]);
    assert!(w.rig.exists(object), "the binding holds it");
    w.rig.scheduler.interrupt(LINE as u32);
    // A new binding drops the old one's.
    w.ok(call::INTERRUPT_BIND, [line, NOTIFY, 1, 0]);
    assert!(!w.rig.exists(object));
    assert!(w.rig.exists(w.notification));
    w.ok(call::DELETE, [line, 0, 0, 0]);
    w.rig.check();
}

#[test]
fn a_cleared_scheduler_leaves_lines_masked_and_no_claims() {
    let mut w = world();
    let line = w.line(LINE);
    w.ok(call::INTERRUPT_BIND, [line, NOTIFY, 1, 0]);
    w.rig.scheduler.clear();
    assert!(!w.rig.world.unmasked(LINE as u32));
    assert!(w.rig.scheduler.global().objects.get(w.control).is_none());
}

#[test]
fn only_the_bound_notifications_waiter_keeps_the_kernel_from_ending_it() {
    let mut w = world();
    let line = w.line(LINE);
    w.ok(call::INTERRUPT_BIND, [line, NOTIFY, 1, 0]);
    w.fire(LINE);
    w.ok(call::WAIT, [NOTIFY, 0, 0, NEVER]);
    // Fired and not acknowledged: nothing can wake it now.
    assert_eq!(
        w.rig.call(w.p, call::WAIT, [NOTIFY, 0, 0, NEVER]),
        Outcome::Blocked
    );
    assert!(w.rig.scheduler.end_if_stuck(|| true, format_args!("stuck")));
    assert!(!w.rig.alive(w.p));
}

fn words(bytes: &[u8]) -> [u64; 2] {
    let mut all = [0; 16];
    all[..bytes.len()].copy_from_slice(bytes);
    [0, 8].map(|at| u64::from_le_bytes(all[at..at + 8].try_into().unwrap()))
}

impl World {
    /// `CONSOLE_WRITE` of `bytes` through `port`: (taken, cut).
    fn serial(&mut self, port: u64, bytes: &[u8]) -> (u64, bool) {
        let [low, high] = words(bytes);
        let results = self.rig.ok(self.p, call::CONSOLE_WRITE, [port, bytes.len() as u64, low, high]);
        (results[1], results[2] != 0)
    }
}

#[test]
fn only_a_holder_of_the_serial_port_writes_it() {
    let mut w = world();
    let other = w.ports(0x2f8, 8);
    let port = w.ports(0x3f8, 8);
    w.refused(call::CONSOLE_WRITE, [other, 1, 0, 0], status::NO_CAPABILITY);
    w.refused(call::CONSOLE_WRITE, [NOTIFY, 1, 0, 0], status::NO_CAPABILITY);
    w.refused(call::CONSOLE_WRITE, [20, 1, 0, 0], status::NO_CAPABILITY);
    w.refused(call::CONSOLE_WRITE, [port, 17, 0, 0], status::INVALID);
    let read_only = w.ok(call::DERIVE, [port, rights::READ, 0, 0]);
    w.refused(call::CONSOLE_WRITE, [read_only, 1, 0, 0], status::NOT_PERMITTED);
    assert!(w.rig.world.output().is_empty());
    assert_eq!(w.serial(port, b"0123456789abcdef"), (16, false));
    assert_eq!(w.rig.world.output(), b"0123456789abcdef");
    // Given up, and the slot taken by ports that are not the serial port's.
    w.ok(call::DELETE, [read_only, 0, 0, 0]);
    w.ok(call::DELETE, [port, 0, 0, 0]);
    w.ok(call::DELETE, [other, 0, 0, 0]);
    // The serial port's device slot, the second one freed, is the first taken.
    w.ports(0x2f8, 4);
    let elsewhere = w.ports(0x2fc, 4);
    w.refused(call::CONSOLE_WRITE, [elsewhere, 1, 0, 0], status::NO_CAPABILITY);
    w.rig.check();
}

#[test]
fn a_line_of_the_log_ends_the_programs_open_one_and_says_so_once() {
    let mut w = world();
    let port = w.ports(0x3f8, 8);
    // Only what the port takes is counted as written.
    w.rig.world.serial_takes(3);
    assert_eq!(w.serial(port, b"> ls"), (3, false));
    w.rig.world.serial_takes(16);
    assert_eq!(w.serial(port, b"s"), (1, false));
    w.rig.ok(w.p, call::PRINT, [4, 0, 0, 0]);
    assert_eq!(w.rig.world.output(), b"> ls\r\n");
    assert_eq!(w.serial(port, b"-l"), (0, true));
    assert_eq!(w.serial(port, b"> ls\r\n"), (6, false));
    // A line that ended needs nothing before the kernel's, and nothing is cut.
    w.rig.ok(w.p, call::PRINT, [4, 0, 0, 0]);
    assert_eq!(w.serial(port, b"x\r\n"), (3, false));
    assert_eq!(w.rig.world.output(), b"> ls\r\n> ls\r\nx\r\n");
}

#[test]
fn a_sequence_left_open_does_not_take_the_log() {
    let mut line = crate::serial::SerialLine::new();
    let put = |line: &mut crate::serial::SerialLine, bytes: &[u8]| line.program(bytes, <[u8]>::len);
    assert_eq!(line.kernel().bytes(), b"");
    // Nothing shows yet: the sequence is ended, and no empty line is made.
    let opens = [&b"\x1b"[..], b"\x1b[3", b"\x1b]0;title", b"\x1bP\x1b", b"\x1b]\x1b[", b"\xc2\x9b3", b"\xc2\x9dt"];
    for open in opens {
        put(&mut line, open);
        assert_eq!(line.kernel().bytes(), b"\x18", "{open:?}");
        assert_eq!(put(&mut line, b"a"), (0, true));
        assert_eq!(line.kernel().bytes(), b"");
    }
    put(&mut line, b"\x1b[91mred\x1b[");
    assert_eq!(line.kernel().bytes(), b"\x18\x1b[0m\r\n");
    put(&mut line, b"");
    // A carriage return and a reset leave no line and nothing to reset.
    let mut line = crate::serial::SerialLine::new();
    put(&mut line, b"a\r\n\x1b[31m\x1b[0m\x1b[m\r");
    assert_eq!(line.kernel().bytes(), b"");
    assert_eq!(put(&mut line, b"b\r\n"), (3, false));
    // A colour alone leaves no line, and is told so that it comes back.
    put(&mut line, b"\x1b[1;32m");
    assert_eq!(line.kernel().bytes(), b"\x1b[0m");
    assert_eq!(put(&mut line, b"c"), (0, true));
    // Concealing outlives its line: reset, with nothing to write again.
    put(&mut line, b"\x1b[8m\r\n");
    assert_eq!(line.kernel().bytes(), b"\x1b[0m");
    assert_eq!(put(&mut line, b"d\r\n"), (3, false));
}

#[test]
fn a_dead_capability_to_the_serial_port_is_gone() {
    let mut w = world();
    // `q` claims the port out of a part of the budget, which `p` then ends.
    let part = w.ok(call::SPLIT, [B, 128, 0, 0]);
    let budget = w.rig.object_in(w.p, part).expect("a budget");
    let notification = w.rig.notification();
    let q = w.rig.spawn(&[(w.control, rights::CONTROL), (notification, rights::WAIT)], budget);
    let port = w.rig.ok(q, call::PORTS_CREATE, [CONTROL, 0x3f8, 8, 0])[1];
    let mine = w.rig.scheduler.give(w.rig.domain(q), port, w.rig.domain(w.p), rights::ALL);
    // It goes in steps.
    let mut outcome = w.rig.call(w.p, call::DESTROY, [part, 0, 0, 0]);
    for _ in 0..1000 {
        if outcome != Outcome::Blocked {
            break;
        }
        // `q`'s thread leaves its core.
        if w.rig.alive(q) {
            let id = w.rig.scheduler.id(q);
            w.rig.scheduler.interrupted(id);
        }
        outcome = w.rig.step(w.p);
    }
    assert_eq!(outcome, Outcome::Reply([status::OK, 0, 0]));
    w.refused(call::CONSOLE_WRITE, [mine, 0, 0, 0], status::GONE);
}

/// The first port claimed takes device slot 0, which is also the table slot of
/// the first notification and endpoint: only the kind tells them apart.
#[test]
fn another_kind_with_the_serial_ports_number_writes_nothing() {
    let mut w = world();
    w.ports(0x3f8, 8);
    w.refused(call::CONSOLE_WRITE, [NOTIFY, 1, 0, 0], status::NO_CAPABILITY);
    // The endpoint.
    w.refused(call::CONSOLE_WRITE, [2, 1, 0, 0], status::NO_CAPABILITY);
    assert!(w.rig.world.output().is_empty());
}

#[test]
fn the_serial_ports_registers_write_it_too() {
    let mut w = world();
    let registers = w.memory(DEVICE, 1);
    assert_eq!(w.serial(registers, b"ok"), (2, false));
    assert_eq!(w.rig.world.output(), b"ok");
}

#[test]
fn a_claim_that_ran_out_of_memory_leaves_no_serial_port() {
    let mut w = world();
    let mut hog = Vec::new();
    // The frames, then the slots left in the chunks there are.
    while let Some(list) = crate::object::Object::memory(0, None) {
        let Some(made) = w.rig.scheduler.global().objects.create(list) else { break };
        hog.push(made);
    }
    while let Some(made) = w.rig.scheduler.global().objects.create(crate::object::Object::DeviceControl) {
        hog.push(made);
    }
    w.refused(call::PORTS_CREATE, [CONTROL, 0x3f8, 8, 0], status::NO_MEMORY);
    w.refused(call::DEVICE_MEMORY, [CONTROL, DEVICE, 1, 0], status::NO_MEMORY);
    // Room for one object again: what is claimed now takes the same device slot.
    let last = hog.pop().expect("something was made");
    w.rig.scheduler.global().objects.release(last);
    let other = w.ports(0x2f8, 8);
    w.refused(call::CONSOLE_WRITE, [other, 0, 0, 0], status::NO_CAPABILITY);
    for made in hog {
        w.rig.scheduler.global().objects.release(made);
    }
}

/// The serial port held, its interrupt bound to `NOTIFY` for bits 1.
fn serial_with_interrupt(w: &mut World) -> (u64, u64) {
    let port = w.ports(0x3f8, 8);
    let line = w.line(u64::from(CONSOLE_LINE));
    w.ok(call::INTERRUPT_BIND, [line, NOTIFY, 1, 0]);
    (port, line)
}

impl World {
    /// Makes what signal is owed, and takes the bits `NOTIFY` then has.
    fn signalled(&mut self) -> u64 {
        self.rig.scheduler.console_signal();
        self.rig.collect();
        match self.rig.call(self.p, call::WAIT, [NOTIFY, 0, 0, 0]) {
            Outcome::Reply([status::OK, bits, _]) => bits,
            answer => {
                assert_eq!(answer, failed(status::TIMED_OUT));
                0
            }
        }
    }

    /// A line of the log, from the program's `PRINT`.
    fn log_line(&mut self) {
        self.rig.ok(self.p, call::PRINT, [4, 0, 0, 0]);
    }

    /// The kernel ends a line the console has open on `port`.
    fn cut(&mut self, port: u64) {
        assert_eq!(self.serial(port, b"> "), (2, false));
        self.log_line();
    }
}

#[test]
fn a_call_refused_while_the_console_is_held_is_signalled_once_it_is_free() {
    let mut w = world();
    let (port, _) = serial_with_interrupt(&mut w);
    // Nothing is owed by a call that was not refused.
    assert_eq!(w.serial(port, b"a\r\n"), (3, false));
    assert_eq!(w.signalled(), 0);
    let scheduler = w.rig.scheduler.clone();
    let held = scheduler.console.occupy();
    assert_eq!(w.serial(port, b"b"), (0, false));
    // Not before the holder has let go.
    assert_eq!(w.signalled(), 0);
    drop(held);
    assert_eq!(w.signalled(), 1);
    assert_eq!(w.signalled(), 0, "once");
    assert_eq!(w.serial(port, b"b"), (1, false));
    assert_eq!(w.signalled(), 0);
    // The line is neither counted nor masked by it.
    assert_eq!(w.rig.scheduler.interrupt_count(CONSOLE_LINE), 0);
    assert!(w.rig.world.unmasked(CONSOLE_LINE));
}

#[test]
fn a_line_cut_is_signalled_once_for_a_burst() {
    let mut w = world();
    let (port, _) = serial_with_interrupt(&mut w);
    // A line of the log with no line of the console's open: nothing.
    w.log_line();
    assert_eq!(w.signalled(), 0);
    w.cut(port);
    w.log_line();
    w.log_line();
    assert_eq!(w.signalled(), 1);
    assert_eq!(w.signalled(), 0);
    // Further lines of the same burst say nothing more until the console has
    // been told, which a call with no bytes does.
    w.log_line();
    assert_eq!(w.signalled(), 0);
    assert_eq!(w.serial(port, b""), (0, true));
    assert_eq!(w.serial(port, b""), (0, false));
    w.cut(port);
    assert_eq!(w.signalled(), 1);
}

#[test]
fn only_a_binding_of_the_serial_ports_interrupt_is_signalled() {
    let mut w = world();
    // Bound to another line, or to none: nothing, and nothing owed is kept.
    let port = w.ports(0x3f8, 8);
    let other = w.line(LINE);
    w.ok(call::INTERRUPT_BIND, [other, NOTIFY, 2, 0]);
    w.cut(port);
    assert_eq!(w.signalled(), 0);
    let line = w.line(u64::from(CONSOLE_LINE));
    assert_eq!(w.serial(port, b""), (0, true));
    w.cut(port);
    assert_eq!(w.signalled(), 0, "not bound");
    // Bound, with bits of the binder's choosing.
    w.ok(call::INTERRUPT_BIND, [line, NOTIFY, 0b1000, 0]);
    assert_eq!(w.serial(port, b""), (0, true));
    w.cut(port);
    assert_eq!(w.signalled(), 0b1000);
    // The capability deleted: the binding went with it.
    assert_eq!(w.serial(port, b""), (0, true));
    w.ok(call::DELETE, [line, 0, 0, 0]);
    w.cut(port);
    assert_eq!(w.signalled(), 0);
    // The line's slot taken by another line is not signalled for this one.
    let next = w.line(LINE + 1);
    w.ok(call::INTERRUPT_BIND, [next, NOTIFY, 4, 0]);
    assert_eq!(w.serial(port, b""), (0, true));
    w.cut(port);
    assert_eq!(w.signalled(), 0);
    w.rig.check();
}

#[test]
fn a_revoked_holder_of_the_interrupt_is_not_signalled() {
    let mut w = world();
    let (port, line) = serial_with_interrupt(&mut w);
    // Another binds it through a derived capability, which is then revoked.
    let (q, given) = w.other(&[(line, rights::CONTROL)]);
    w.rig.ok(q, call::INTERRUPT_BIND, [given[0], 1, 2, 0]);
    w.ok(call::REVOKE, [line, 0, 0, 0]);
    w.cut(port);
    w.rig.scheduler.console_signal();
    w.rig.collect();
    assert_eq!(
        w.rig.call(q, call::WAIT, [1, 0, 0, 0]),
        failed(status::TIMED_OUT)
    );
    assert_eq!(w.signalled(), 0);
}

#[test]
fn a_refused_console_write_is_not_counted_for_admission() {
    let mut w = world();
    let port = w.ports(0x3f8, 8);
    let p = w.p;
    let sc = context(&mut w.rig, p);
    assert_eq!(set(&mut w.rig, p, sc, 0, 1_000_000, 10_000_000), Outcome::Reply(OK));
    let scheduler = w.rig.scheduler.clone();
    let held = scheduler.console.occupy();
    assert_eq!(w.serial(port, b"a"), (0, false));
    assert_eq!(scheduler.metrics().admission_totals().1, 0);
    drop(held);
    assert_eq!(w.serial(port, b"a"), (1, false));
    assert_eq!(scheduler.metrics().admission_totals().1, 1);
}

#[test]
fn a_drivers_open_line_is_ended_before_the_console_programs_text_and_does_not_go_on_unnamed() {
    let mut line = crate::serial::SerialLine::new();
    let mut out = Vec::new();
    let (before, tagged) = line.tagged_start(7);
    assert!(tagged && before.bytes().is_empty());
    out.extend_from_slice(b"[x] net: a");
    line.tagged_wrote(7, true, 10);
    // The console program writes: the driver's line is ended first.
    let (taken, cut) = line.program(b"hi\n", |bytes| {
        out.extend_from_slice(bytes);
        bytes.len()
    });
    assert_eq!((taken, cut), (3, false));
    assert_eq!(out, b"[x] net: a\r\nhi\n");
    // The driver's next piece starts a line with its name.
    let (before, tagged) = line.tagged_start(7);
    assert!(tagged && before.bytes().is_empty());
    // A console line left open is ended by the kernel, not by the driver.
    line.program(b"> ", |bytes| bytes.len());
    assert_eq!(line.tagged_start(7).0.bytes(), b"\r\n");
}

#[test]
fn a_drivers_open_line_is_ended_a_byte_at_a_time_and_only_the_rest_is_sent() {
    let take = |line: &mut crate::serial::SerialLine, text: &[u8], room: usize| {
        let mut out = Vec::new();
        let done = line.program(text, |bytes| {
            let n = bytes.len().min(room);
            out.extend_from_slice(&bytes[..n]);
            n
        });
        (done, out)
    };
    let mut line = crate::serial::SerialLine::new();
    line.tagged_start(7);
    line.tagged_wrote(7, true, 5);
    // A port that takes none: nothing of the text, nothing of the end; the line
    // is still the driver's, and its next piece goes on with no new tag.
    assert_eq!(take(&mut line, b"hi\n", 0), ((0, false), vec![]));
    assert!(!line.tagged_start(7).1);
    assert_eq!(line.room(7), 256 - 5);
    // A port that takes one byte a call: the `\r` goes, the text waits...
    assert_eq!(take(&mut line, b"hi\n", 1), ((0, false), b"\r".to_vec()));
    // ... and the line counts as ended for its badge from then on: no more
    // is added to it, and what of its end is left goes before the next tag.
    assert_eq!(line.room(7), 256);
    // The next call sends only the `\n`, and then the text goes, a byte a write.
    assert_eq!(take(&mut line, b"hi\n", 1), ((1, false), b"\nh".to_vec()));
    assert_eq!(take(&mut line, b"i\n", 1), ((1, false), b"i".to_vec()));
    // Another driver's tag, or the kernel's line, after one byte of the end
    // went, sends the other.
    let mut line = crate::serial::SerialLine::new();
    line.tagged_start(7);
    line.tagged_wrote(7, true, 5);
    take(&mut line, b"x", 1);
    let (before, tagged) = line.tagged_start(7);
    assert!(tagged);
    assert_eq!(before.bytes(), b"\n");
    // All at once: ended and the text goes.
    let mut line = crate::serial::SerialLine::new();
    line.tagged_start(7);
    line.tagged_wrote(7, true, 5);
    assert_eq!(take(&mut line, b"hi\n", usize::MAX), ((3, false), b"\r\nhi\n".to_vec()));
}
