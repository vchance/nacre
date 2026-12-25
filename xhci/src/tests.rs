//! The crate against [`crate::fake::Fake`].

extern crate std;

use std::vec::Vec;

use crate::controller::ABORT_NS;
use crate::fake::*;
use crate::regs::*;
use crate::ring::*;
use crate::*;

const SEC: u64 = 1_000_000_000;
const MS: u64 = 1_000_000;

fn bring_up(fake: &mut Fake) -> Controller {
    let caps = probe(fake, BAR).expect("probe");
    hand_off(fake, &caps).expect("hand-off");
    let halted = halt(fake, &caps).expect("halt");
    let reset = reset(fake, &caps, halted).expect("reset");
    start(fake, &caps, reset, MEMORY, 16).expect("start")
}

fn machine() -> (Fake, Controller) {
    let mut fake = Fake::new();
    let controller = bring_up(&mut fake);
    (fake, controller)
}

/// Every event of one poll, and of those that follow while there are more.
fn poll(fake: &mut Fake, controller: &mut Controller) -> Result<Vec<Event>, Dead> {
    let mut events = Vec::new();
    for _ in 0..4 {
        if !controller.poll(fake, |event| events.push(event))? {
            return Ok(events);
        }
    }
    panic!("events without an end");
}

/// Polls at every deadline until `ns` have passed.
fn run(fake: &mut Fake, controller: &mut Controller, ns: u64) -> Result<Vec<Event>, Dead> {
    let until = fake.time + ns;
    let mut events = Vec::new();
    for _ in 0..100_000 {
        events.extend(poll(fake, controller)?);
        if fake.time >= until {
            return Ok(events);
        }
        let next = controller
            .next_deadline()
            .unwrap_or(until)
            .clamp(fake.time + MS / 2, until);
        // Interrupts would wake the program sooner.
        fake.time = next.min(fake.time + 5 * MS);
    }
    panic!("a deadline that does not move");
}

fn ports(events: &[Event]) -> Vec<PortEvent> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Port(port) => Some(*port),
            _ => None,
        })
        .collect()
}

fn outcomes(events: &[Event]) -> Vec<(Ticket, Outcome)> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Command {
                ticket, outcome, ..
            } => Some((*ticket, *outcome)),
            _ => None,
        })
        .collect()
}

fn done(code: u8, slot: u8) -> Outcome {
    Outcome::Done { code, slot }
}

/// A No Op that is answered: the rings work.
fn works(fake: &mut Fake, controller: &mut Controller) {
    let ticket = controller.submit(fake, Command::NoOp).expect("submit");
    let events = poll(fake, controller).expect("poll");
    assert_eq!(outcomes(&events), [(ticket, done(code::SUCCESS, 0))]);
}

fn clean(fake: &Fake) {
    assert!(fake.wrongs.is_empty(), "{:?}", fake.wrongs);
}

#[test]
fn what_the_controller_says_of_itself() {
    let mut fake = Fake::new();
    let caps = probe(&mut fake, BAR).unwrap();
    assert_eq!(
        (caps.max_slots, caps.max_ports, caps.scratchpads),
        (32, 6, 0)
    );
    assert_eq!(
        (caps.context_bytes, caps.addresses_64, caps.port_power),
        (32, true, false)
    );
    assert!(caps.has_legacy_support());
    assert_eq!(caps.protocol(0), None);
    assert_eq!(caps.protocol(1).unwrap().usb, Usb::Two);
    assert_eq!(caps.protocol(4).unwrap().usb, Usb::Two);
    assert_eq!(caps.protocol(5).unwrap().usb, Usb::Three);
    assert_eq!(caps.protocol(6).unwrap().usb, Usb::Three);
    assert_eq!(caps.protocol(7), None);
    assert_eq!(
        (caps.operational, caps.runtime, caps.doorbells),
        (OP, RUNTIME, DOORBELLS)
    );

    fake.rom
        .insert(HCCPARAMS1, (EXTENDED as u32 / 4) << 16 | HCC_CSZ | HCC_PPC);
    fake.scratchpads(34);
    let caps = probe(&mut fake, BAR).unwrap();
    assert_eq!(
        (caps.context_bytes, caps.addresses_64, caps.port_power),
        (64, false, true)
    );
    assert_eq!(caps.scratchpads, 34);
    fake.scratchpads(1023);
    assert_eq!(probe(&mut fake, BAR).unwrap().scratchpads, 1023);
    clean(&fake);
}

#[test]
fn a_protocol_names_the_slot_type() {
    let mut fake = Fake::new();
    fake.rom.insert(EXTENDED + 0x30 + 12, 0xffff_ffe3);
    let caps = probe(&mut fake, BAR).unwrap();
    assert_eq!(
        (
            caps.protocol(1).unwrap().slot_type,
            caps.protocol(5).unwrap().slot_type
        ),
        (0, 3)
    );
}

#[test]
fn hostile_capabilities_are_refused() {
    let refused = |change: &[(usize, u32)], why: Refuse| {
        let mut fake = Fake::new();
        for &(at, value) in change {
            fake.rom.insert(at, value);
        }
        assert_eq!(probe(&mut fake, BAR), Err(why), "{change:x?}");
    };
    refused(&[(CAPLENGTH, u32::MAX)], Refuse::Gone);
    refused(&[(CAPLENGTH, 0)], Refuse::Length);
    refused(&[(CAPLENGTH, 0x1c)], Refuse::Length);
    refused(&[(CAPLENGTH, 0x82)], Refuse::Length);
    refused(&[(HCSPARAMS1, u32::MAX)], Refuse::Gone);
    refused(&[(HCCPARAMS1, u32::MAX)], Refuse::Gone);
    refused(&[(HCSPARAMS1, 6 << 24)], Refuse::Empty);
    refused(&[(HCSPARAMS1, 32)], Refuse::Empty);
    refused(&[(DBOFF, BAR as u32 - 32 * 4)], Refuse::OutOfBar);
    refused(&[(DBOFF, 0xffff_fffc)], Refuse::OutOfBar);
    refused(&[(DBOFF, 0x10)], Refuse::OutOfBar);
    refused(&[(RTSOFF, BAR as u32 - 0x20)], Refuse::OutOfBar);
    refused(&[(RTSOFF, 0xffff_ffe0)], Refuse::OutOfBar);
    refused(&[(RTSOFF, 0)], Refuse::OutOfBar);
    // The last port's registers past the BAR.
    refused(
        &[
            (DBOFF, 0x100),
            (RTSOFF, 0x200),
            (CAPLENGTH, 0xf8),
            (HCSPARAMS1, 255 << 24 | 1),
            (HCCPARAMS1, 0xffff << 16),
        ],
        Refuse::OutOfBar,
    );
    // The capability list leaves the BAR.
    refused(&[(HCCPARAMS1, (BAR as u32 / 4) << 16)], Refuse::OutOfBar);
    refused(&[(HCCPARAMS1, 1 << 16)], Refuse::OutOfBar);
    refused(
        &[
            (EXTENDED + 0x30, CAP_PROTOCOL | 0xff << 8),
            (EXTENDED + 0x30 + 0xff * 4, u32::MAX),
        ],
        Refuse::Gone,
    );
    let near = BAR - 8;
    refused(
        &[
            (HCCPARAMS1, (near as u32 / 4) << 16),
            (near, CAP_PROTOCOL | 2 << 24),
        ],
        Refuse::OutOfBar,
    );
    refused(
        &[
            (HCCPARAMS1, ((BAR - 4) as u32 / 4) << 16),
            (BAR - 4, CAP_LEGACY),
        ],
        Refuse::OutOfBar,
    );
    let near = BAR - 16;
    refused(
        &[
            (HCCPARAMS1, (near as u32 / 4) << 16),
            (near, CAP_PROTOCOL | 2 << 24),
            (near + 4, PROTOCOL_USB),
            (near + 8, 1 | 1 << 8 | 15 << 28),
        ],
        Refuse::OutOfBar,
    );
    refused(&[(HCCPARAMS1, 0)], Refuse::NoProtocol);
    // Ports beyond the last one, a port 0, no ports, another name or revision.
    for bad in [3 | 5 << 8, 4 << 8, 1, 7 | 1 << 8] {
        refused(
            &[(EXTENDED + 0x18, bad), (EXTENDED + 0x38, bad)],
            Refuse::NoProtocol,
        );
    }
    refused(
        &[(EXTENDED + 0x14, 0), (EXTENDED + 0x34, 0)],
        Refuse::NoProtocol,
    );
    refused(
        &[
            (EXTENDED + 0x10, CAP_PROTOCOL | 8 << 8 | 4 << 24),
            (EXTENDED + 0x30, CAP_PROTOCOL | 1 << 24),
        ],
        Refuse::NoProtocol,
    );
    assert_eq!(probe(&mut Fake::new(), 0x1c), Err(Refuse::OutOfBar));
}

#[test]
fn a_port_claimed_twice_is_the_first_ones() {
    let mut fake = Fake::new();
    fake.rom.insert(EXTENDED + 0x38, 4 | 3 << 8);
    let caps = probe(&mut fake, BAR).unwrap();
    assert_eq!(caps.protocol(4).unwrap().usb, Usb::Two);
    assert_eq!(caps.protocol(6).unwrap().usb, Usb::Three);
}

/// Any capability registers at all: refused, or everything lies in the BAR.
#[test]
fn random_capabilities() {
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut random = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut taken = 0;
    for _ in 0..20_000 {
        let mut fake = Fake::new();
        for _ in 0..1 + random() % 3 {
            let at = [
                CAPLENGTH,
                HCSPARAMS1,
                HCCPARAMS1,
                DBOFF,
                RTSOFF,
                EXTENDED,
                EXTENDED + 0x10,
                EXTENDED + 0x18,
                EXTENDED + 0x30,
                EXTENDED + 0x38,
            ][(random() % 10) as usize];
            let value = random() as u32 >> (random() % 32);
            fake.rom.insert(at, value);
        }
        // The fake panics at a read outside the BAR.
        if let Ok(caps) = probe(&mut fake, BAR) {
            taken += 1;
            assert!(caps.portsc(caps.max_ports) + PORT_BYTES <= BAR);
            assert!(caps.doorbells + 4 * (usize::from(caps.max_slots) + 1) <= BAR);
            assert!(caps.runtime + RUNTIME_BYTES <= BAR);
        }
    }
    assert!(taken > 100, "{taken}");
}

#[test]
fn the_firmware_lets_go() {
    let mut fake = Fake::new();
    let caps = probe(&mut fake, BAR).unwrap();
    let began = fake.time;
    assert_eq!(hand_off(&mut fake, &caps), Ok(HandOff::Released));
    assert!(fake.time - began >= 10 * MS && fake.time - began < SEC);
    assert_eq!(fake.legsup & (LEGSUP_BIOS | LEGSUP_OS), LEGSUP_OS);
    // SMIs off, their statuses cleared, the reserved bits as they were.
    assert_eq!(fake.legctl, 7 << 1);
    // Again, as after a restart.
    assert_eq!(hand_off(&mut fake, &caps), Ok(HandOff::Released));
    clean(&fake);
}

#[test]
fn the_firmware_does_not_let_go() {
    let mut fake = Fake::new();
    fake.bios_release_after = None;
    let caps = probe(&mut fake, BAR).unwrap();
    let began = fake.time;
    assert_eq!(hand_off(&mut fake, &caps), Ok(HandOff::Taken));
    let took = fake.time - began;
    assert!((5 * SEC..6 * SEC).contains(&took), "{took}");
    assert_eq!(fake.legsup & (LEGSUP_BIOS | LEGSUP_OS), LEGSUP_OS);
    assert_eq!(fake.legctl, 7 << 1);
    clean(&fake);

    // Late, but within the limit.
    let mut fake = Fake::new();
    fake.bios_release_after = Some(4 * SEC);
    assert_eq!(hand_off(&mut fake, &caps), Ok(HandOff::Released));
    clean(&fake);
}

#[test]
fn no_hand_off_to_make() {
    let mut fake = Fake::new();
    fake.rom
        .insert(HCCPARAMS1, ((EXTENDED + 0x10) as u32 / 4) << 16 | HCC_AC64);
    let caps = probe(&mut fake, BAR).unwrap();
    assert!(!caps.has_legacy_support());
    assert_eq!(hand_off(&mut fake, &caps), Ok(HandOff::None));
    assert_eq!(fake.legctl, 0xe000_e011 | 7 << 1);
    clean(&fake);
}

#[test]
fn halt_and_reset_that_fail() {
    let fails = |set: fn(&mut Fake), why: Failed, within: u64| {
        let mut fake = Fake::new();
        let caps = probe(&mut fake, BAR).unwrap();
        set(&mut fake);
        let began = fake.time;
        let result = halt(&mut fake, &caps).and_then(|halted| reset(&mut fake, &caps, halted));
        assert_eq!(result.map(|_| ()), Err(why));
        assert!(fake.time - began <= within, "{}", fake.time - began);
        clean(&fake);
    };
    fails(|fake| fake.gone = true, Failed::Gone, SEC);
    fails(
        |fake| {
            fake.never_ready = true;
            fake.usbsts |= STS_CNR;
        },
        Failed::NotReady,
        SEC + 10 * MS,
    );
    fails(
        |fake| {
            fake.never_halts = true;
            fake.usbsts = 0;
            fake.usbcmd = CMD_RUN;
        },
        Failed::NotHalted,
        SEC / 5,
    );
    fails(
        |fake| fake.reset_never_ends = true,
        Failed::NotReset,
        SEC + 10 * MS,
    );
    fails(
        |fake| fake.never_ready = true,
        Failed::NotReady,
        SEC + 10 * MS,
    );
}

#[test]
fn a_slow_controller_is_waited_for() {
    let mut fake = Fake::new();
    fake.reset_takes = 900 * MS;
    let mut controller = bring_up(&mut fake);
    works(&mut fake, &mut controller);
    clean(&fake);
}

#[test]
fn not_ready_after_a_reset() {
    let mut fake = Fake::new();
    fake.ready_after = 500 * MS;
    let mut controller = bring_up(&mut fake);
    works(&mut fake, &mut controller);
    clean(&fake);

    let mut fake = Fake::new();
    fake.ready_after = 2 * SEC;
    let caps = probe(&mut fake, BAR).unwrap();
    let halted = halt(&mut fake, &caps).unwrap();
    assert_eq!(
        reset(&mut fake, &caps, halted).err(),
        Some(Failed::NotReady)
    );
    clean(&fake);
}

#[test]
fn a_controller_that_does_not_run() {
    let mut fake = Fake::new();
    fake.never_runs = true;
    let caps = probe(&mut fake, BAR).unwrap();
    let halted = halt(&mut fake, &caps).unwrap();
    let reset = reset(&mut fake, &caps, halted).unwrap();
    assert_eq!(
        start(&mut fake, &caps, reset, MEMORY, 16).err(),
        Some(Failed::NotRunning)
    );
}

#[test]
fn addresses_the_controller_cannot_take() {
    let started = |change: fn(&mut Fake), memory: u64| {
        let mut fake = Fake::new();
        change(&mut fake);
        let caps = probe(&mut fake, BAR).unwrap();
        let halted = halt(&mut fake, &caps).unwrap();
        let reset = reset(&mut fake, &caps, halted).unwrap();
        start(&mut fake, &caps, reset, memory, 16).map(|_| ())
    };
    assert_eq!(started(|_| (), MEMORY + 0x8000), Err(Failed::Address));
    assert_eq!(started(|_| (), MEMORY + 64), Err(Failed::Address));
    let short = |fake: &mut Fake| {
        fake.rom.insert(HCCPARAMS1, (EXTENDED as u32 / 4) << 16);
    };
    // Above 4 GiB for a controller of 32 bits.
    assert_eq!(started(short, MEMORY), Err(Failed::Address));
    assert_eq!(started(short, 0xffff_0000 + 0x1_0000), Err(Failed::Address));
    // Scratchpads above 4 GiB, the rest below.
    let mut fake = Fake::new();
    short(&mut fake);
    fake.scratchpads(2);
    let caps = probe(&mut fake, BAR).unwrap();
    let halted = halt(&mut fake, &caps).unwrap();
    let reset_ = reset(&mut fake, &caps, halted).unwrap();
    assert_eq!(
        start(&mut fake, &caps, reset_, 0x10_0000, 16).map(|_| ()),
        Err(Failed::Address)
    );
    let pages = |fake: &mut Fake| {
        fake.rom.insert(OP + PAGESIZE, 2);
    };
    assert_eq!(started(pages, MEMORY), Err(Failed::PageSize));
}

#[test]
fn scratchpads_are_in_place_before_run() {
    for count in [1, 34, 512, 513, 1023] {
        let mut fake = Fake::new();
        fake.scratchpads(count);
        let mut controller = bring_up(&mut fake);
        // The fake checks the array and the pages at Run.
        assert_eq!(fake.zeroed.len(), count as usize);
        works(&mut fake, &mut controller);
        // And again after a restart.
        controller.abandon(|_| ());
        let mut controller = bring_up(&mut fake);
        works(&mut fake, &mut controller);
        clean(&fake);
    }
}

#[test]
fn slots_enabled_are_no_more_than_there_are() {
    let (fake, controller) = machine();
    assert_eq!((controller.slots(), fake.config), (16, 16));
    let mut fake = Fake::new();
    fake.rom
        .insert(HCSPARAMS1, (PORTS as u32) << 24 | 1 << 8 | 4);
    let controller = bring_up(&mut fake);
    assert_eq!((controller.slots(), fake.config), (4, 4));
    clean(&fake);
}

#[test]
fn slots_are_enabled_and_disabled() {
    let (mut fake, mut controller) = machine();
    let fake = &mut fake;
    for want in 1..=16 {
        controller
            .submit(fake, Command::EnableSlot { slot_type: 0 })
            .unwrap();
        let events = poll(fake, &mut controller).unwrap();
        assert_eq!(outcomes(&events)[0].1, done(code::SUCCESS, want));
    }
    controller
        .submit(fake, Command::EnableSlot { slot_type: 0 })
        .unwrap();
    assert_eq!(
        outcomes(&poll(fake, &mut controller).unwrap())[0].1,
        done(code::NO_SLOTS, 0)
    );
    for (slot, want) in [
        (3, code::SUCCESS),
        (3, code::SLOT_NOT_ENABLED),
        (40, code::SLOT_NOT_ENABLED),
    ] {
        controller
            .submit(fake, Command::DisableSlot { slot })
            .unwrap();
        assert_eq!(
            outcomes(&poll(fake, &mut controller).unwrap())[0].1,
            done(want, slot)
        );
    }
    // A slot that is none of those enabled.
    for answer in [0, 17, 255] {
        fake.slot_answer = Some(answer);
        controller
            .submit(fake, Command::EnableSlot { slot_type: 0 })
            .unwrap();
        assert_eq!(
            outcomes(&poll(fake, &mut controller).unwrap())[0].1,
            Outcome::Nonsense { slot: answer }
        );
    }
    clean(fake);
}

#[test]
fn the_rings_wrap_many_times() {
    let (mut fake, mut controller) = machine();
    let mut sent = 0u64;
    let mut answered = 0u64;
    let mut last = None;
    // Batches of every size from 1 to a full ring.
    for round in 0..8_000u64 {
        let batch = 1 + (round * 37) % MAX_COMMANDS as u64;
        for _ in 0..batch {
            controller.submit(&mut fake, Command::NoOp).expect("room");
            sent += 1;
        }
        for (ticket, outcome) in outcomes(&poll(&mut fake, &mut controller).unwrap()) {
            assert_eq!(outcome, done(code::SUCCESS, 0));
            assert!(last < Some(ticket), "out of order");
            last = Some(ticket);
            answered += 1;
        }
        assert_eq!(answered, sent, "round {round}");
    }
    assert!(
        sent > 200 * COMMAND_TRBS as u64 && sent > 200 * EVENT_TRBS as u64,
        "{sent}"
    );
    assert_eq!(fake.executed, sent);
    assert_eq!(controller.counts(), Counts::default());
    clean(&fake);
}

#[test]
fn a_full_command_ring() {
    let (mut fake, mut controller) = machine();
    for round in 0..3 {
        fake.hang.insert(trb::NO_OP);
        for k in 0..MAX_COMMANDS {
            assert!(
                controller.submit(&mut fake, Command::NoOp).is_ok(),
                "{round} {k}"
            );
        }
        assert_eq!(
            controller.submit(&mut fake, Command::NoOp),
            Err(SubmitError::Full)
        );
        assert!(poll(&mut fake, &mut controller).unwrap().is_empty());
        // The controller goes on.
        fake.hang.clear();
        let at = fake.hanging.take().unwrap();
        fake.command_at = at;
        fake.write32(DOORBELLS, 0);
        let events = poll(&mut fake, &mut controller).unwrap();
        assert_eq!(outcomes(&events).len(), MAX_COMMANDS);
        works(&mut fake, &mut controller);
    }
    clean(&fake);
}

#[test]
fn a_command_that_is_not_answered_is_aborted() {
    for (quiet, takes) in [(false, 0), (true, 0), (false, 300 * MS), (true, 300 * MS)] {
        let (mut fake, mut controller) = machine();
        fake.quiet_abort = quiet;
        fake.abort_takes = takes;
        fake.hang.insert(trb::ENABLE_SLOT);
        let hangs = controller
            .submit(&mut fake, Command::EnableSlot { slot_type: 0 })
            .unwrap();
        let waits = controller.submit(&mut fake, Command::NoOp).unwrap();
        assert!(
            run(&mut fake, &mut controller, SEC - 10 * MS)
                .unwrap()
                .is_empty()
        );
        assert!(fake.hanging.is_some(), "not yet");
        let mut events = run(&mut fake, &mut controller, 20 * MS).unwrap();
        // One submitted while the ring is stopping.
        let late = controller.submit(&mut fake, Command::NoOp).unwrap();
        events.extend(run(&mut fake, &mut controller, 500 * MS).unwrap());
        assert_eq!(
            outcomes(&events),
            [
                (hangs, Outcome::TimedOut),
                (waits, done(1, 0)),
                (late, done(1, 0))
            ],
            "{quiet} {takes}"
        );
        assert_eq!(controller.dead(), None);
        assert_eq!(controller.next_deadline().filter(|&at| at > 0), None);
        works(&mut fake, &mut controller);
        clean(&fake);
    }
}

#[test]
fn only_the_oldest_command_has_a_clock() {
    let (mut fake, mut controller) = machine();
    fake.hang.insert(trb::NO_OP);
    let first = controller.submit(&mut fake, Command::NoOp).unwrap();
    let second = controller.submit(&mut fake, Command::NoOp).unwrap();
    let events = run(&mut fake, &mut controller, SEC + 100 * MS).unwrap();
    assert_eq!(outcomes(&events), [(first, Outcome::TimedOut)]);
    let events = run(&mut fake, &mut controller, 700 * MS).unwrap();
    assert!(events.is_empty(), "the second's second has not passed");
    let events = run(&mut fake, &mut controller, 400 * MS).unwrap();
    assert_eq!(outcomes(&events), [(second, Outcome::TimedOut)]);
    clean(&fake);
}

#[test]
fn a_commands_clock_starts_when_the_one_before_ends() {
    let (mut fake, mut controller) = machine();
    fake.hang.extend([trb::ENABLE_SLOT, trb::NO_OP]);
    let slow = controller
        .submit(&mut fake, Command::EnableSlot { slot_type: 0 })
        .unwrap();
    let hangs = controller.submit(&mut fake, Command::NoOp).unwrap();
    assert!(
        run(&mut fake, &mut controller, 900 * MS)
            .unwrap()
            .is_empty()
    );
    // The first is answered late; the second does not come.
    fake.hang.remove(&trb::ENABLE_SLOT);
    fake.command_at = fake.hanging.take().unwrap();
    fake.write32(DOORBELLS, 0);
    assert_eq!(
        outcomes(&poll(&mut fake, &mut controller).unwrap()),
        [(slow, done(1, 1))]
    );
    assert!(
        run(&mut fake, &mut controller, 900 * MS)
            .unwrap()
            .is_empty(),
        "too early"
    );
    let events = run(&mut fake, &mut controller, 200 * MS).unwrap();
    assert_eq!(outcomes(&events), [(hangs, Outcome::TimedOut)]);
    clean(&fake);
}

#[test]
fn an_abort_that_does_not_work() {
    for set in [(|fake| fake.ignore_abort = true) as fn(&mut Fake), |fake| {
        fake.abort_takes = ABORT_NS + SEC
    }] {
        let (mut fake, mut controller) = machine();
        fake.hang.insert(trb::NO_OP);
        set(&mut fake);
        let ticket = controller.submit(&mut fake, Command::NoOp).unwrap();
        assert!(
            run(&mut fake, &mut controller, SEC + ABORT_NS - 20 * MS)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            run(&mut fake, &mut controller, 40 * MS),
            Err(Dead::AbortFailed)
        );
        assert_eq!(poll(&mut fake, &mut controller), Err(Dead::AbortFailed));
        assert_eq!(controller.next_deadline(), None);
        assert_eq!(
            controller.submit(&mut fake, Command::NoOp),
            Err(SubmitError::Dead(Dead::AbortFailed))
        );
        let mut lost = Vec::new();
        controller.abandon(|event| lost.push(event));
        controller.abandon(|event| lost.push(event));
        assert_eq!(outcomes(&lost), [(ticket, Outcome::Lost)]);
    }
}

#[test]
fn a_doorbell_that_does_nothing() {
    let (mut fake, mut controller) = machine();
    fake.ignore_doorbell = true;
    controller.submit(&mut fake, Command::NoOp).unwrap();
    // The ring never ran, so it cannot be aborted: the controller is reset.
    assert_eq!(
        run(&mut fake, &mut controller, SEC + ABORT_NS + SEC),
        Err(Dead::AbortFailed)
    );
    clean(&fake);
}

#[test]
fn a_lost_completion() {
    let (mut fake, mut controller) = machine();
    works(&mut fake, &mut controller);
    fake.lose_events = 1;
    let lost = controller.submit(&mut fake, Command::NoOp).unwrap();
    let next = controller.submit(&mut fake, Command::NoOp).unwrap();
    let events = poll(&mut fake, &mut controller).unwrap();
    assert_eq!(outcomes(&events), [(next, done(1, 0))]);
    let events = run(&mut fake, &mut controller, SEC + 100 * MS).unwrap();
    assert_eq!(outcomes(&events), [(lost, Outcome::TimedOut)]);
    // The places are all free again.
    fake.hang.insert(trb::NO_OP);
    for _ in 0..MAX_COMMANDS {
        controller.submit(&mut fake, Command::NoOp).unwrap();
    }
    clean(&fake);
}

#[test]
fn a_stale_cycle_bit() {
    let (mut fake, mut controller) = machine();
    works(&mut fake, &mut controller);
    fake.stale_events = 1;
    controller.submit(&mut fake, Command::NoOp).unwrap();
    // The event is not there for the driver, and what follows is behind it.
    assert!(poll(&mut fake, &mut controller).unwrap().is_empty());
    assert_eq!(
        run(&mut fake, &mut controller, SEC + ABORT_NS + SEC),
        Err(Dead::AbortFailed)
    );
    controller.abandon(|_| ());
    let mut controller = bring_up(&mut fake);
    works(&mut fake, &mut controller);
    clean(&fake);
}

#[test]
fn completions_for_commands_never_sent() {
    let (mut fake, mut controller) = machine();
    works(&mut fake, &mut controller);
    fake.hang.insert(trb::NO_OP);
    let ticket = controller.submit(&mut fake, Command::NoOp).unwrap();
    let ring = MEMORY + COMMAND_RING.0 as u64;
    let real = ring + 16;
    let bad = [
        0,
        ring - 16,
        ring,
        real + 4,
        real + 16,
        ring + 255 * 16,
        ring + 256 * 16,
        u64::MAX,
        real | 1 << 63,
    ];
    for pointer in bad {
        fake.complete(pointer, 1, 0);
    }
    // A "ring stopped" nobody asked for.
    fake.complete(real, 24, 0);
    assert!(poll(&mut fake, &mut controller).unwrap().is_empty());
    assert_eq!(
        controller.counts().spurious_completions,
        bad.len() as u32 + 1
    );
    // The real one, twice.
    fake.complete(real, 1, 0);
    fake.complete(real, 1, 0);
    let events = poll(&mut fake, &mut controller).unwrap();
    assert_eq!(outcomes(&events), [(ticket, done(1, 0))]);
    assert_eq!(
        controller.counts().spurious_completions,
        bad.len() as u32 + 2
    );
    assert_eq!(controller.next_deadline().filter(|&at| at > 0), None);
}

#[test]
fn events_that_name_nothing() {
    let (mut fake, mut controller) = machine();
    poll(&mut fake, &mut controller).unwrap();
    for port in [0, 7, 200, 255] {
        fake.port_event(port);
    }
    fake.post([1, 2, 3 << 24, 39 << 10]);
    fake.post([1, 2, 3 << 24, 63 << 10]);
    fake.post([1, 2, 1 << 24, 37 << 10]);
    fake.post([1, 2, 3 << 24, 32 << 10 | 5 << 24]);
    let events = poll(&mut fake, &mut controller).unwrap();
    assert!(matches!(events[..], [Event::Transfer([1, 2, _, _])]));
    let counts = controller.counts();
    assert_eq!(
        (
            counts.bad_ports,
            counts.other_events,
            counts.spurious_completions
        ),
        (4, 3, 0)
    );
    works(&mut fake, &mut controller);
    clean(&fake);
}

#[test]
fn a_full_event_ring_or_a_lost_event_ends_it() {
    for code in [21, 32] {
        let (mut fake, mut controller) = machine();
        fake.post([0, 0, code << 24, 37 << 10]);
        assert_eq!(poll(&mut fake, &mut controller), Err(Dead::EventsLost));
    }
    // The fake's ring overflows by itself.
    let (mut fake, mut controller) = machine();
    for _ in 0..EVENT_TRBS + 10 {
        fake.port_event(1);
    }
    assert_eq!(poll(&mut fake, &mut controller), Err(Dead::EventsLost));
}

#[test]
fn the_dequeue_pointer_keeps_the_ring_from_filling() {
    let (mut fake, mut controller) = machine();
    poll(&mut fake, &mut controller).unwrap();
    for _ in 0..50 {
        for _ in 0..EVENT_TRBS - 24 {
            fake.port_event(2);
        }
        poll(&mut fake, &mut controller).unwrap();
    }
    works(&mut fake, &mut controller);
    clean(&fake);
}

#[test]
fn one_pass_takes_one_ring_at_most() {
    let (mut fake, mut controller) = machine();
    poll(&mut fake, &mut controller).unwrap();
    // A controller that fills the ring and ignores how full it is.
    let ring = EVENT_RING.0 / 4;
    for k in 0..EVENT_TRBS {
        let cycle = u32::from(k >= fake.event_index);
        fake.memory[ring + 4 * k..ring + 4 * k + 4].copy_from_slice(&[0, 0, 0, 39 << 10 | cycle]);
    }
    let before = controller.counts().other_events;
    assert_eq!(
        controller.poll(&mut fake, |_| ()),
        Ok(true),
        "there may be more"
    );
    assert_eq!(
        (controller.counts().other_events - before) as usize,
        EVENT_TRBS
    );
    assert_eq!(controller.poll(&mut fake, |_| ()), Ok(false));
}

#[test]
fn interrupts_are_acknowledged() {
    let (mut fake, mut controller) = machine();
    works(&mut fake, &mut controller);
    assert_eq!(fake.iman, IMAN_IE);
    assert_eq!(fake.usbsts & STS_EINT, 0);
    assert_eq!(fake.erdp & u64::from(ERDP_EHB), 0);
    assert_eq!(
        fake.erdp,
        MEMORY + EVENT_RING.0 as u64 + 16 * fake.event_index as u64
    );
    // Busy with nothing new on the ring is cleared too.
    fake.erdp |= u64::from(ERDP_EHB);
    poll(&mut fake, &mut controller).unwrap();
    assert_eq!(fake.erdp & u64::from(ERDP_EHB), 0);
    assert_eq!(fake.imod, IMOD_INTERVAL);
    assert_eq!(fake.usbcmd, CMD_RUN | CMD_INTE);
}

#[test]
fn a_controller_that_dies() {
    let deaths: [(fn(&mut Fake), Dead); 4] = [
        (|fake| fake.usbsts |= STS_HCE, Dead::ControllerError),
        (
            |fake| fake.usbsts |= STS_HSE | STS_HCH,
            Dead::HostSystemError,
        ),
        (|fake| fake.usbsts |= STS_HCH, Dead::Halted),
        (|fake| fake.gone = true, Dead::Gone),
    ];
    for (kill, dead) in deaths {
        let (mut fake, mut controller) = machine();
        fake.hang.insert(trb::NO_OP);
        let tickets: Vec<_> = (0..3)
            .map(|_| controller.submit(&mut fake, Command::NoOp).unwrap())
            .collect();
        kill(&mut fake);
        assert_eq!(poll(&mut fake, &mut controller), Err(dead));
        assert_eq!(controller.dead(), Some(dead));
        assert!(!controller.reset_port(&mut fake, 1));
        let mut lost = Vec::new();
        controller.abandon(|event| lost.push(event));
        assert_eq!(
            outcomes(&lost),
            tickets
                .iter()
                .map(|&t| (t, Outcome::Lost))
                .collect::<Vec<_>>()
        );
        // Back again, but for one that is gone.
        if dead != Dead::Gone {
            fake.hang.clear();
            let mut controller = bring_up(&mut fake);
            works(&mut fake, &mut controller);
            clean(&fake);
        }
    }
}

#[test]
fn restart_from_every_state() {
    type State = fn(&mut Fake, &mut Controller);
    let states: [State; 14] = [
        |_, _| (),
        |fake, controller| {
            for _ in 0..300 {
                controller.submit(fake, Command::NoOp).unwrap();
                poll(fake, controller).unwrap();
            }
        },
        |fake, controller| {
            fake.hang.insert(trb::NO_OP);
            for _ in 0..MAX_COMMANDS {
                controller.submit(fake, Command::NoOp).unwrap();
            }
        },
        // Aborting.
        |fake, controller| {
            fake.hang.insert(trb::NO_OP);
            fake.abort_takes = 500 * MS;
            controller.submit(fake, Command::NoOp).unwrap();
            run(fake, controller, SEC + 100 * MS).unwrap();
        },
        // Events nobody has read, the ring overflowed.
        |fake, _| {
            for _ in 0..EVENT_TRBS + 1 {
                fake.port_event(1);
            }
        },
        |fake, _| fake.usbsts |= STS_HCE,
        |fake, _| fake.usbsts |= STS_HSE | STS_HCH,
        |fake, _| fake.usbsts |= STS_HCH,
        // A port in reset.
        |fake, controller| {
            fake.plug(1, 3);
            run(fake, controller, 200 * MS).unwrap();
            assert!(controller.reset_port(fake, 1));
        },
        // Slots in use.
        |fake, controller| {
            for _ in 0..16 {
                controller
                    .submit(fake, Command::EnableSlot { slot_type: 0 })
                    .unwrap();
            }
        },
        // The firmware has it again.
        |fake, _| fake.legsup |= LEGSUP_BIOS,
        |fake, _| fake.usbsts |= STS_CNR | STS_HCH,
        // In the middle of a reset that someone else began.
        |fake, controller| {
            let caps = probe(fake, BAR).unwrap();
            let halted = halt(fake, &caps).unwrap();
            drop(halted);
            fake.write32(OP + USBCMD, CMD_HCRST);
            controller.abandon(|_| ());
            fake.time += 2 * MS;
        },
        // As left by a driver that was killed between the steps of a start.
        |fake, _| {
            let caps = probe(fake, BAR).unwrap();
            let halted = halt(fake, &caps).unwrap();
            drop(halted);
            fake.write32(OP + CONFIG, 3);
            fake.write32(OP + DCBAAP, MEMORY as u32);
        },
    ];
    for (k, state) in states.iter().enumerate() {
        let (mut fake, mut controller) = machine();
        fake.plug(2, 3);
        fake.plug(5, 4);
        state(&mut fake, &mut controller);
        controller.abandon(|_| ());
        drop(controller);
        fake.hang.clear();
        fake.abort_takes = 0;
        if fake.usbsts & STS_CNR != 0 && fake.usbcmd & CMD_HCRST == 0 {
            // It comes to be ready, as after a power-on.
            fake.usbsts &= !STS_CNR;
        }
        let mut controller = bring_up(&mut fake);
        let events = run(&mut fake, &mut controller, 300 * MS).unwrap();
        let ports = ports(&events);
        assert!(
            ports.contains(&PortEvent::Connected {
                port: 2,
                usb: Usb::Two,
                again: false
            }),
            "state {k}: {ports:?}"
        );
        assert!(
            ports.contains(&PortEvent::Enabled {
                port: 5,
                speed: Speed::Super,
                speed_id: 4
            }),
            "state {k}"
        );
        works(&mut fake, &mut controller);
        controller
            .submit(&mut fake, Command::EnableSlot { slot_type: 0 })
            .unwrap();
        assert_eq!(
            outcomes(&poll(&mut fake, &mut controller).unwrap())[0].1,
            done(1, 1),
            "state {k}"
        );
        assert!(controller.reset_port(&mut fake, 2), "state {k}");
        run(&mut fake, &mut controller, 100 * MS).unwrap();
        assert!(fake.wrongs.is_empty(), "state {k}: {:?}", fake.wrongs);
    }
}

#[test]
fn stop_halts_and_ends_every_command() {
    let (mut fake, mut controller) = machine();
    fake.hang.insert(trb::NO_OP);
    let ticket = controller.submit(&mut fake, Command::NoOp).unwrap();
    let mut events = Vec::new();
    controller
        .stop(&mut fake, |event| events.push(event))
        .unwrap();
    assert_eq!(outcomes(&events), [(ticket, Outcome::Lost)]);
    assert!(!fake.running());
    clean(&fake);
}

// Ports.

const CONNECTED_2: PortEvent = PortEvent::Connected {
    port: 2,
    usb: Usb::Two,
    again: false,
};
const CONNECTED_5: PortEvent = PortEvent::Connected {
    port: 5,
    usb: Usb::Three,
    again: false,
};
/// The device that was there, back through a warm reset.
const AGAIN_5: PortEvent = PortEvent::Connected {
    port: 5,
    usb: Usb::Three,
    again: true,
};
const HIGH_2: PortEvent = PortEvent::Enabled {
    port: 2,
    speed: Speed::High,
    speed_id: 3,
};
const SUPER_5: PortEvent = PortEvent::Enabled {
    port: 5,
    speed: Speed::Super,
    speed_id: 4,
};

fn failed(port: u8, fault: PortFault) -> PortEvent {
    PortEvent::Failed { port, fault }
}

fn gone(port: u8) -> PortEvent {
    PortEvent::Disconnected { port }
}

fn ran(fake: &mut Fake, controller: &mut Controller, ns: u64) -> Vec<PortEvent> {
    ports(&run(fake, controller, ns).unwrap())
}

#[test]
fn devices_that_were_there_give_no_event() {
    for events_at_run in [false, true] {
        let mut fake = Fake::new();
        fake.port_events_at_run = events_at_run;
        fake.plug(2, 3);
        fake.plug(5, 4);
        let mut controller = bring_up(&mut fake);
        assert!(
            ran(&mut fake, &mut controller, 90 * MS).is_empty(),
            "not steady yet"
        );
        // The USB 3 link comes up later than the first look.
        assert_eq!(
            ran(&mut fake, &mut controller, 40 * MS),
            [CONNECTED_2, CONNECTED_5, SUPER_5]
        );
        // A USB 2 port waits to be reset.
        assert!(ran(&mut fake, &mut controller, SEC).is_empty());
        assert_eq!(
            controller
                .port(&mut fake, 2)
                .map(|p| (p.connected, p.enabled)),
            Some((true, false))
        );
        assert!(controller.reset_port(&mut fake, 2));
        assert!(!controller.reset_port(&mut fake, 2), "one is under way");
        assert_eq!(ran(&mut fake, &mut controller, 100 * MS), [HIGH_2]);
        assert_eq!(
            controller.port(&mut fake, 2).map(|p| (p.enabled, p.usb)),
            Some((true, Usb::Two))
        );
        // No change bit is left set.
        assert!(fake.ports.iter().all(|port| port.sc & PORT_CHANGES == 0));
        assert_eq!(controller.next_deadline(), None);
        clean(&fake);
    }
}

#[test]
fn plugged_and_pulled() {
    let (mut fake, mut controller) = machine();
    assert!(ran(&mut fake, &mut controller, 50 * MS).is_empty());
    fake.plug(2, 2);
    fake.plug(5, 4);
    assert_eq!(
        ran(&mut fake, &mut controller, 150 * MS),
        [CONNECTED_2, CONNECTED_5, SUPER_5]
    );
    assert!(controller.reset_port(&mut fake, 2));
    assert_eq!(
        ran(&mut fake, &mut controller, 100 * MS),
        [PortEvent::Enabled {
            port: 2,
            speed: Speed::Low,
            speed_id: 2
        }]
    );
    fake.unplug(2);
    fake.unplug(5);
    assert_eq!(ran(&mut fake, &mut controller, 10 * MS), [gone(2), gone(5)]);
    assert!(!controller.reset_port(&mut fake, 2), "nothing there");
    // Again.
    fake.plug(5, 4);
    assert_eq!(
        ran(&mut fake, &mut controller, 150 * MS),
        [CONNECTED_5, SUPER_5]
    );
    clean(&fake);
}

#[test]
fn replaced_between_two_looks() {
    let (mut fake, mut controller) = machine();
    fake.plug(5, 4);
    ran(&mut fake, &mut controller, 150 * MS);
    fake.unplug(5);
    fake.plug(5, 4);
    assert_eq!(
        ran(&mut fake, &mut controller, 150 * MS),
        [gone(5), CONNECTED_5, SUPER_5]
    );
    clean(&fake);
}

#[test]
fn a_connection_that_does_not_hold() {
    let (mut fake, mut controller) = machine();
    for _ in 0..20 {
        fake.plug(2, 3);
        assert!(ran(&mut fake, &mut controller, 60 * MS).is_empty());
        fake.unplug(2);
        assert!(ran(&mut fake, &mut controller, 20 * MS).is_empty());
    }
    // It is 100 ms from the last change, not from the first.
    fake.plug(2, 3);
    ran(&mut fake, &mut controller, 60 * MS);
    fake.unplug(2);
    fake.plug(2, 3);
    assert!(ran(&mut fake, &mut controller, 60 * MS).is_empty());
    assert_eq!(ran(&mut fake, &mut controller, 60 * MS), [CONNECTED_2]);
    clean(&fake);
}

#[test]
fn resets_that_fail() {
    let (mut fake, mut controller) = machine();
    fake.ports[0].reset_never_ends = true;
    fake.ports[1].reset_fails = true;
    fake.plug(1, 3);
    fake.plug(2, 3);
    ran(&mut fake, &mut controller, 150 * MS);
    assert!(controller.reset_port(&mut fake, 1));
    assert!(controller.reset_port(&mut fake, 2));
    assert_eq!(
        ran(&mut fake, &mut controller, 100 * MS),
        [failed(2, PortFault::ResetFailed)]
    );
    assert!(ran(&mut fake, &mut controller, 350 * MS).is_empty());
    assert_eq!(
        ran(&mut fake, &mut controller, 100 * MS),
        [failed(1, PortFault::ResetTimeout)]
    );
    assert!(ran(&mut fake, &mut controller, 2 * SEC).is_empty(), "once");
    // It may be tried again, and leaves as any device does.
    fake.ports[1].reset_fails = false;
    assert!(controller.reset_port(&mut fake, 2));
    assert_eq!(ran(&mut fake, &mut controller, 100 * MS), [HIGH_2]);
    fake.unplug(1);
    assert_eq!(ran(&mut fake, &mut controller, 10 * MS), [gone(1)]);
    clean(&fake);
}

#[test]
fn a_usb_3_port_that_does_not_train() {
    let (mut fake, mut controller) = machine();
    fake.ports[4].never_trains = true;
    fake.plug(5, 4);
    assert_eq!(ran(&mut fake, &mut controller, 150 * MS), [CONNECTED_5]);
    assert!(!controller.reset_port(&mut fake, 5));
    assert_eq!(
        ran(&mut fake, &mut controller, SEC),
        [failed(5, PortFault::NotEnabled)]
    );
    clean(&fake);
}

#[test]
fn a_usb_3_link_that_wants_a_warm_reset() {
    let (mut fake, mut controller) = machine();
    fake.ports[4].inactive = true;
    fake.plug(5, 4);
    assert_eq!(
        ran(&mut fake, &mut controller, 150 * MS),
        [CONNECTED_5, SUPER_5]
    );
    clean(&fake);
}

#[test]
fn a_port_the_controller_disables() {
    let (mut fake, mut controller) = machine();
    fake.plug(5, 4);
    ran(&mut fake, &mut controller, 150 * MS);
    fake.disable(5);
    assert_eq!(
        ran(&mut fake, &mut controller, 100 * MS),
        [failed(5, PortFault::Disabled)]
    );
    fake.unplug(5);
    assert_eq!(ran(&mut fake, &mut controller, 10 * MS), [gone(5)]);
    clean(&fake);
}

#[test]
fn over_current() {
    let (mut fake, mut controller) = machine();
    fake.plug(2, 3);
    ran(&mut fake, &mut controller, 150 * MS);
    fake.over_current(2, true);
    assert_eq!(
        ran(&mut fake, &mut controller, SEC),
        [failed(2, PortFault::OverCurrent)]
    );
    // It passes; the port has no power until it is given.
    fake.over_current(2, false);
    fake.ports[1].device = Some(3);
    assert_eq!(
        ran(&mut fake, &mut controller, 200 * MS),
        [gone(2), CONNECTED_2]
    );
    clean(&fake);
}

#[test]
fn ports_with_power_switches() {
    let mut fake = Fake::new();
    fake.rom
        .insert(HCCPARAMS1, (EXTENDED as u32 / 4) << 16 | HCC_AC64 | HCC_PPC);
    let caps = probe(&mut fake, BAR).unwrap();
    let halted = halt(&mut fake, &caps).unwrap();
    let reset_ = reset(&mut fake, &caps, halted).unwrap();
    for port in &mut fake.ports {
        port.sc &= !PORT_PP;
    }
    fake.ports[1].device = Some(3);
    let mut controller = start(&mut fake, &caps, reset_, MEMORY, 16).unwrap();
    assert!(ran(&mut fake, &mut controller, 10 * MS).is_empty());
    assert!(
        fake.ports.iter().all(|port| port.sc & PORT_PP != 0),
        "powered"
    );
    assert_eq!(ran(&mut fake, &mut controller, 200 * MS), [CONNECTED_2]);
    clean(&fake);
}

#[test]
fn speeds_by_the_controllers_own_table() {
    let mut fake = Fake::new();
    let psi = |id: u32, exponent: u32, mantissa: u32| id | exponent << 4 | mantissa << 16;
    // Legacy support, then a USB 2 capability whose speeds 7, 8 and 9 are
    // low, high and full, then the USB 3 one with none of its own.
    let (two, three) = (EXTENDED + 0x40, EXTENDED + 0x70);
    fake.legsup = CAP_LEGACY | 16 << 8;
    fake.rom.extend([
        (two, CAP_PROTOCOL | 12 << 8 | 2 << 24),
        (two + 4, PROTOCOL_USB),
        (two + 8, 1 | 4 << 8 | 3 << 28),
        (two + 12, 0),
        (two + 16, psi(7, 1, 1500)),
        (two + 20, psi(8, 2, 480)),
        (two + 24, psi(9, 2, 12)),
        (three, CAP_PROTOCOL | 3 << 24),
        (three + 4, PROTOCOL_USB),
        (three + 8, 5 | 2 << 8),
        (three + 12, 0),
    ]);
    let mut controller = bring_up(&mut fake);
    let speeds = [
        (1, 7, Speed::Low),
        (2, 8, Speed::High),
        (3, 9, Speed::Full),
        // Not in the table: the default numbers.
        (4, 3, Speed::High),
        (4, 4, Speed::Unknown),
    ];
    for (port, id, speed) in speeds {
        fake.plug(port, id);
        ran(&mut fake, &mut controller, 150 * MS);
        assert!(controller.reset_port(&mut fake, port));
        let enabled = PortEvent::Enabled {
            port,
            speed,
            speed_id: id as u8,
        };
        assert_eq!(ran(&mut fake, &mut controller, 100 * MS), [enabled]);
    }
    fake.plug(5, 5);
    let enabled = PortEvent::Enabled {
        port: 5,
        speed: Speed::SuperPlus,
        speed_id: 5,
    };
    assert_eq!(ran(&mut fake, &mut controller, 150 * MS)[1], enabled);
    clean(&fake);
}

/// Ports plugged, pulled, reset and disabled at random, commands among it:
/// every command ends once, a port is never announced twice without leaving,
/// and what is there at the end is announced.
#[test]
fn a_long_random_run() {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut random = move |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % n
    };
    let (mut fake, mut controller) = machine();
    let mut there = [false; PORTS];
    let mut open = std::collections::BTreeSet::new();
    let take = |events: Vec<Event>,
                there: &mut [bool; PORTS],
                open: &mut std::collections::BTreeSet<Ticket>| {
        for event in events {
            match event {
                Event::Command { ticket, .. } => {
                    assert!(open.remove(&ticket), "{ticket:?} ended twice")
                }
                Event::Port(PortEvent::Connected { port, .. }) => {
                    assert!(!core::mem::replace(&mut there[usize::from(port) - 1], true));
                }
                Event::Port(PortEvent::Disconnected { port }) => {
                    assert!(core::mem::replace(&mut there[usize::from(port) - 1], false));
                }
                _ => {}
            }
        }
    };
    for _ in 0..20_000 {
        let port = 1 + random(PORTS as u64) as u8;
        match random(8) {
            0 => fake.plug(port, if Fake::usb3(port) { 4 } else { 3 }),
            1 => fake.unplug(port),
            2 => {
                controller.reset_port(&mut fake, port);
            }
            3 => {
                if let Ok(ticket) = controller.submit(&mut fake, Command::NoOp) {
                    open.insert(ticket);
                }
            }
            4 => fake.disable(port),
            _ => fake.time += random(60) * MS,
        }
        take(
            poll(&mut fake, &mut controller).unwrap(),
            &mut there,
            &mut open,
        );
    }
    take(
        run(&mut fake, &mut controller, 2 * SEC).unwrap(),
        &mut there,
        &mut open,
    );
    assert!(open.is_empty());
    for (n, port) in fake.ports.iter().enumerate() {
        assert_eq!(there[n], port.device.is_some(), "port {}", n + 1);
    }
    clean(&fake);
}

// Ports that do not read cleanly.

/// Polls whenever the driver asks to for `ns`, and counts.
fn served(fake: &mut Fake, controller: &mut Controller, ns: u64) -> (u32, Vec<PortEvent>) {
    let end = fake.time + ns;
    let (mut polls, mut events) = (0, Vec::new());
    while fake.time < end && polls < 1_000 {
        events.extend(poll(fake, controller).unwrap());
        polls += 1;
        match controller.next_deadline() {
            Some(at) => {
                assert!(at > fake.time, "a deadline that has passed: {at}");
                fake.time = at.min(end);
            }
            None => fake.time = end,
        }
    }
    (polls, ports(&events))
}

#[test]
fn a_change_bit_that_comes_back() {
    let (mut fake, mut controller) = machine();
    fake.ports[1].sticky_change = true;
    fake.plug(2, 3);
    let (polls, events) = served(&mut fake, &mut controller, SEC);
    assert!(polls < 20, "{polls}");
    assert_eq!(events, [failed(2, PortFault::Stuck)]);
    // Said once; the rest goes on working.
    fake.port_event(2);
    assert_eq!(served(&mut fake, &mut controller, SEC).1, []);
    works(&mut fake, &mut controller);
    assert!(!controller.reset_port(&mut fake, 2));
    fake.ports[1].sticky_change = false;
    fake.port_event(2);
    let events = served(&mut fake, &mut controller, SEC).1;
    assert_eq!(events, [CONNECTED_2], "{events:?}");
    clean(&fake);
}

#[test]
fn a_change_seen_while_the_port_would_not_read_cleanly() {
    let (mut fake, mut controller) = machine();
    fake.plug(2, 3);
    ran(&mut fake, &mut controller, 150 * MS);
    // Another device, and for a while the bit does not clear.
    fake.ports[1].sticky_change = true;
    fake.unplug(2);
    fake.plug(2, 3);
    assert_eq!(ran(&mut fake, &mut controller, 5 * MS), []);
    fake.ports[1].sticky_change = false;
    fake.ports[1].sc &= !PORT_CHANGES;
    assert_eq!(ran(&mut fake, &mut controller, SEC), [gone(2), CONNECTED_2]);
    clean(&fake);
}

#[test]
fn a_usb_2_port_is_never_given_a_warm_reset() {
    let (mut fake, mut controller) = machine();
    ran(&mut fake, &mut controller, 10 * MS);
    fake.ports[1].sc = PORT_PP | PLS_INACTIVE << PORT_PLS_SHIFT | PORT_PLC;
    fake.port_event(2);
    assert_eq!(ran(&mut fake, &mut controller, SEC), []);
    assert!(!controller.reset_port(&mut fake, 2));
    clean(&fake);
}

#[test]
fn a_port_that_reads_all_ones() {
    let (mut fake, mut controller) = machine();
    fake.plug(2, 3);
    ran(&mut fake, &mut controller, 150 * MS);
    let good = fake.ports[1].sc;
    fake.ports[1].sc = u32::MAX;
    fake.port_event(2);
    let (polls, events) = served(&mut fake, &mut controller, SEC);
    assert!(polls < 20, "{polls}");
    // The device that was announced is said to be gone.
    assert_eq!(events, [gone(2), failed(2, PortFault::Stuck)]);
    fake.ports[1].sc = good;
    fake.unplug(2);
    assert_eq!(ran(&mut fake, &mut controller, 2 * SEC), []);
    clean(&fake);
}

#[test]
fn a_port_that_reads_all_ones_for_a_moment() {
    let (mut fake, mut controller) = machine();
    fake.plug(2, 3);
    ran(&mut fake, &mut controller, 150 * MS);
    let good = fake.ports[1].sc;
    fake.ports[1].sc = u32::MAX;
    fake.port_event(2);
    assert_eq!(ran(&mut fake, &mut controller, 30 * MS), []);
    fake.ports[1].sc = good;
    assert_eq!(ran(&mut fake, &mut controller, SEC), []);
    clean(&fake);
}

// USB 3 links in error (figure 4-27).

#[test]
fn an_enabled_link_that_fails() {
    let (mut fake, mut controller) = machine();
    fake.plug(5, 4);
    ran(&mut fake, &mut controller, 150 * MS);
    fake.link_error(5);
    assert_eq!(
        ran(&mut fake, &mut controller, SEC),
        [gone(5), AGAIN_5, SUPER_5]
    );
    clean(&fake);
}

#[test]
fn a_link_that_stays_in_error() {
    let (mut fake, mut controller) = machine();
    fake.ports[4].inactive = true;
    fake.ports[4].broken = true;
    fake.plug(5, 4);
    let (polls, events) = served(&mut fake, &mut controller, 5 * SEC);
    assert!(polls < 40, "{polls}");
    assert_eq!(events, [failed(5, PortFault::NotEnabled)]);
    // A further event does not start it all over.
    fake.port_event(5);
    assert_eq!(served(&mut fake, &mut controller, 5 * SEC).1, []);
    // Asked for, it is tried again, and says so again.
    assert!(controller.reset_port(&mut fake, 5));
    let events = served(&mut fake, &mut controller, 5 * SEC).1;
    assert_eq!(events, [failed(5, PortFault::NotEnabled)]);
    // A changed connect status says there is something new, in error too.
    fake.ports[4].broken = false;
    fake.ports[4].sc |= PORT_CSC;
    fake.port_event(5);
    assert_eq!(ran(&mut fake, &mut controller, SEC), [CONNECTED_5, SUPER_5]);
    fake.unplug(5);
    assert_eq!(ran(&mut fake, &mut controller, 100 * MS), [gone(5)]);
    fake.ports[4].broken = true;
    fake.ports[4].inactive = true;
    fake.plug(5, 4);
    let events = served(&mut fake, &mut controller, 5 * SEC).1;
    assert_eq!(events, [failed(5, PortFault::NotEnabled)]);
    // Something else is plugged in.
    fake.unplug(5);
    assert_eq!(ran(&mut fake, &mut controller, 100 * MS), []);
    fake.ports[4].broken = false;
    fake.ports[4].inactive = false;
    fake.plug(5, 4);
    assert_eq!(ran(&mut fake, &mut controller, SEC), [CONNECTED_5, SUPER_5]);
    clean(&fake);
}

#[test]
fn a_warm_reset_that_never_ends() {
    let (mut fake, mut controller) = machine();
    fake.ports[4].inactive = true;
    fake.ports[4].reset_never_ends = true;
    fake.plug(5, 4);
    let (polls, events) = served(&mut fake, &mut controller, 5 * SEC);
    assert!(polls < 40, "{polls}");
    assert_eq!(events, [failed(5, PortFault::NotEnabled)]);
    clean(&fake);
}

#[test]
fn compliance_gives_no_event() {
    let (mut fake, mut controller) = machine();
    ran(&mut fake, &mut controller, 10 * MS);
    fake.ports[4].compliance = true;
    fake.plug(5, 4);
    assert_eq!(ran(&mut fake, &mut controller, SEC), []);
    assert!(controller.reset_port(&mut fake, 5));
    assert_eq!(ran(&mut fake, &mut controller, SEC), [CONNECTED_5, SUPER_5]);
    clean(&fake);
}

#[test]
fn a_reset_of_an_announced_port_in_compliance() {
    let (mut fake, mut controller) = machine();
    fake.plug(5, 4);
    ran(&mut fake, &mut controller, 150 * MS);
    // No event says it.
    fake.ports[4].sc = PORT_PP | PLS_COMPLIANCE << PORT_PLS_SHIFT;
    fake.ports[4].compliance = true;
    assert!(controller.reset_port(&mut fake, 5));
    assert_eq!(ran(&mut fake, &mut controller, 10 * MS), [gone(5)]);
    assert_eq!(ran(&mut fake, &mut controller, SEC), [AGAIN_5, SUPER_5]);
    clean(&fake);
}

#[test]
fn a_device_attached_while_the_port_was_off() {
    let (mut fake, mut controller) = machine();
    ran(&mut fake, &mut controller, 10 * MS);
    fake.ports[4].device = Some(4);
    fake.ports[4].sc = PORT_PP | PORT_CAS | 5 << PORT_PLS_SHIFT | PORT_CSC;
    fake.port_event(5);
    assert_eq!(ran(&mut fake, &mut controller, SEC), [CONNECTED_5, SUPER_5]);
    clean(&fake);
}

// Commands.

#[test]
fn the_abort_hits_the_command_after_the_slow_one() {
    let (mut fake, mut controller) = machine();
    fake.hang.insert(trb::ENABLE_SLOT);
    let slow = controller
        .submit(&mut fake, Command::EnableSlot { slot_type: 0 })
        .unwrap();
    let innocent = controller
        .submit(&mut fake, Command::DisableSlot { slot: 3 })
        .unwrap();
    assert_eq!(
        run(&mut fake, &mut controller, SEC - 5 * MS),
        Ok(Vec::new())
    );
    fake.finish_then_abort = true;
    let events = run(&mut fake, &mut controller, 100 * MS).unwrap();
    assert_eq!(
        outcomes(&events),
        [
            (slow, done(code::SUCCESS, 1)),
            (innocent, done(code::SLOT_NOT_ENABLED, 3))
        ]
    );
    assert!(!controller.slots_in_doubt());
    clean(&fake);
}

#[test]
fn an_abort_nobody_asked_for() {
    let (mut fake, mut controller) = machine();
    fake.hang.insert(trb::NO_OP);
    controller.submit(&mut fake, Command::NoOp).unwrap();
    let at = fake.hanging.unwrap();
    fake.complete(at, 25, 0);
    assert!(poll(&mut fake, &mut controller).unwrap().is_empty());
    assert_eq!(controller.counts().spurious_completions, 1);
}

#[test]
fn slots_lost_with_their_completions() {
    let (mut fake, mut controller) = machine();
    let enable = Command::EnableSlot { slot_type: 0 };
    let kept = controller.submit(&mut fake, enable).unwrap();
    let events = poll(&mut fake, &mut controller).unwrap();
    assert_eq!(outcomes(&events), [(kept, done(code::SUCCESS, 1))]);
    assert_eq!(controller.disable_unknown_slots(&mut fake), Ok(0));
    for _ in 0..15 {
        fake.lose_events = 1;
        controller.submit(&mut fake, enable).unwrap();
        run(&mut fake, &mut controller, SEC + 100 * MS).unwrap();
        assert!(controller.slots_in_doubt());
    }
    assert_eq!(fake.slots.len(), 16);
    fake.hang.insert(trb::ENABLE_SLOT);
    controller.submit(&mut fake, enable).unwrap();
    assert_eq!(
        controller.disable_unknown_slots(&mut fake),
        Err(SubmitError::Busy)
    );
    fake.hang.clear();
    run(&mut fake, &mut controller, SEC + 100 * MS).unwrap();
    assert_eq!(controller.disable_unknown_slots(&mut fake), Ok(15));
    assert!(!controller.slots_in_doubt());
    let events = run(&mut fake, &mut controller, SEC).unwrap();
    assert_eq!(outcomes(&events).len(), 15);
    // All but the one the caller holds.
    assert_eq!(fake.slots.iter().copied().collect::<Vec<_>>(), [1]);
    let new = controller.submit(&mut fake, enable).unwrap();
    let events = poll(&mut fake, &mut controller).unwrap();
    assert_eq!(outcomes(&events), [(new, done(code::SUCCESS, 2))]);
    clean(&fake);
}

#[test]
fn a_slot_given_twice() {
    let (mut fake, mut controller) = machine();
    let enable = Command::EnableSlot { slot_type: 0 };
    fake.slot_answer = Some(7);
    for want in [done(code::SUCCESS, 7), Outcome::Nonsense { slot: 7 }] {
        controller.submit(&mut fake, enable).unwrap();
        let events = poll(&mut fake, &mut controller).unwrap();
        assert_eq!(outcomes(&events)[0].1, want);
    }
    assert!(controller.slots_in_doubt());
}

// Time and the order of looking.

/// The program is not scheduled between a look at a register and the next look
/// at the clock.
struct Late {
    fake: Fake,
    hide: u32,
    jump: bool,
}

impl Hw for Late {
    fn read32(&mut self, offset: usize) -> u32 {
        let value = self.fake.read32(offset);
        if offset == OP + USBSTS && self.hide > 0 {
            self.hide -= 1;
            self.jump = true;
            return value & !STS_HCH;
        }
        value
    }
    fn write32(&mut self, offset: usize, value: u32) {
        self.fake.write32(offset, value)
    }
    fn write64(&mut self, offset: usize, value: u64) {
        self.fake.write64(offset, value)
    }
    fn write8(&mut self, offset: usize, value: u8) {
        self.fake.write8(offset, value)
    }
    fn load(&mut self, at: usize) -> u32 {
        self.fake.load(at)
    }
    fn store(&mut self, at: usize, value: u32) {
        self.fake.store(at, value)
    }
    fn scratchpad(&mut self, page: u16) -> u64 {
        self.fake.scratchpad(page)
    }
    fn release(&mut self) {
        self.fake.release()
    }
    fn acquire(&mut self) {
        self.fake.acquire()
    }
    fn now(&mut self) -> u64 {
        if core::mem::take(&mut self.jump) {
            self.fake.time += 150 * MS;
        }
        self.fake.now()
    }
    fn idle(&mut self, deadline: u64, turn: u32) {
        self.fake.idle(deadline, turn)
    }
}

#[test]
fn a_look_after_the_deadline() {
    let mut fake = Fake::new();
    let caps = probe(&mut fake, BAR).unwrap();
    let mut late = Late {
        fake,
        // The wait for "not ready" looks first, then the one for "halted".
        hide: 2,
        jump: false,
    };
    assert!(halt(&mut late, &caps).is_ok());
}

#[test]
fn a_reset_not_yet_begun() {
    let (mut fake, mut controller) = machine();
    fake.plug(2, 3);
    ran(&mut fake, &mut controller, 150 * MS);
    assert!(controller.reset_port(&mut fake, 2));
    ran(&mut fake, &mut controller, 100 * MS);
    let before = fake.ports[1].sc;
    assert!(controller.reset_port(&mut fake, 2));
    // The register still reads as it did: enabled, not in reset.
    fake.ports[1].sc = before;
    fake.ports[1].done_at = None;
    fake.port_event(2);
    assert_eq!(ran(&mut fake, &mut controller, 10 * MS), []);
}

#[test]
fn a_controller_that_will_not_run_is_told_not_to() {
    let mut fake = Fake::new();
    fake.never_runs = true;
    let caps = probe(&mut fake, BAR).unwrap();
    let halted = halt(&mut fake, &caps).unwrap();
    let reset_ = reset(&mut fake, &caps, halted).unwrap();
    assert_eq!(
        start(&mut fake, &caps, reset_, MEMORY, 16).err(),
        Some(Failed::NotRunning)
    );
    assert_eq!(fake.usbcmd & (CMD_RUN | CMD_INTE), 0);
}

#[test]
fn registers_of_64_bits() {
    let mut fake = Fake::new();
    let mut caps = probe(&mut fake, BAR).unwrap();
    assert_eq!(caps.hci_version, 0x0120);
    let halted = halt(&mut fake, &caps).unwrap();
    reset(&mut fake, &caps, halted).unwrap();
    let value = 0x12_3456_7000;
    for wide in [false, true] {
        caps.addresses_64 = wide;
        fake.dcbaap = 0;
        crate::write_address(&mut fake, &caps, OP + DCBAAP, value);
        assert_eq!(fake.dcbaap, value);
        assert_eq!(fake.wide, u64::from(wide));
    }
    clean(&fake);
}

/// The program keeps this on its stack or in a static.
#[test]
fn the_size_of_the_driver() {
    assert!(
        size_of::<Controller>() <= 5 * 1024,
        "{}",
        size_of::<Controller>()
    );
}

/// An Address Device that an abort hits may have reached its device: it is
/// ended, never put on the ring again (`xHCI` 4.6.5).
#[test]
fn an_address_device_is_never_queued_again() {
    for hit_by_another in [false, true] {
        let (mut fake, mut c) = machine();
        c.submit(&mut fake, Command::EnableSlot { slot_type: 0 })
            .unwrap();
        poll(&mut fake, &mut c).unwrap();
        let address = Command::AddressDevice {
            slot: 1,
            input: 0x1000,
        };
        let slow = if hit_by_another {
            fake.hang.insert(trb::NO_OP);
            fake.finish_then_abort = true;
            Some(c.submit(&mut fake, Command::NoOp).unwrap())
        } else {
            fake.hang.insert(trb::ADDRESS_DEVICE);
            None
        };
        let ticket = c.submit(&mut fake, address).unwrap();
        let executed = fake.executed;
        let events = run(&mut fake, &mut c, 7 * SEC).unwrap();
        let ended = outcomes(&events);
        assert!(ended.contains(&(ticket, Outcome::Aborted)), "{ended:?}");
        assert_eq!(ended.len(), 1 + usize::from(slow.is_some()));
        // Only what was in front of it ran.
        assert!(fake.executed - executed <= 1);
        clean(&fake);
    }
}

#[test]
fn commands_that_have_run_are_not_run_again() {
    let (mut fake, mut c) = machine();
    c.submit(&mut fake, Command::EnableSlot { slot_type: 0 })
        .unwrap();
    poll(&mut fake, &mut c).unwrap();
    fake.lose_events = 2;
    let first = c.submit(&mut fake, Command::NoOp).unwrap();
    let second = c
        .submit(&mut fake, Command::DisableSlot { slot: 1 })
        .unwrap();
    let third = c
        .submit(&mut fake, Command::EnableSlot { slot_type: 0 })
        .unwrap();
    // The slot that was disabled is given out again, and taken.
    let events = poll(&mut fake, &mut c).unwrap();
    assert_eq!(outcomes(&events), [(third, done(code::SUCCESS, 1))]);
    let executed = fake.executed;
    let events = run(&mut fake, &mut c, 2 * SEC).unwrap();
    assert_eq!(
        outcomes(&events),
        [(first, Outcome::TimedOut), (second, Outcome::TimedOut)]
    );
    assert_eq!(fake.executed, executed);
    assert!(fake.slots.contains(&1));
}

/// Pulled as the warm reset is written: no event, no failure.
#[test]
fn a_port_that_is_empty_after_its_recovery() {
    let (mut fake, mut c) = machine();
    fake.plug(5, 4);
    ran(&mut fake, &mut c, 200 * MS);
    fake.link_error(5);
    poll(&mut fake, &mut c).unwrap();
    let mut events = Vec::new();
    for _ in 0..3000 {
        fake.ports[4].device = None;
        fake.ports[4].done_at = None;
        fake.ports[4].inactive = false;
        fake.ports[4].sc = PORT_PP | 5 << PORT_PLS_SHIFT;
        events.extend(ports(&poll(&mut fake, &mut c).unwrap()));
        fake.time += MS;
    }
    assert_eq!(events, []);
}

#[test]
fn registers_at_a_multiple_of_4_only() {
    let mut fake = Fake::new();
    fake.rom.insert(CAPLENGTH, 0x0110_0000 | 0x84);
    let caps = probe(&mut fake, BAR).expect("taken");
    assert_eq!(caps.operational, 0x84);
}
