//! A hostile xHCI controller against `xhci`'s bring-up, rings and ports: the
//! registers start as a plausible controller's and change as the input says,
//! and the input writes what it likes into the event ring. Nothing may panic or
//! reach past the BAR or the shared memory; every wait ends; a pass takes one
//! event ring at most; every command ends exactly once, and a port is never
//! announced twice without leaving. An input that begins with an odd byte goes
//! to the bus instead ([`bus`]).
//!
//! Run with `cargo +nightly fuzz run xhci_events` from the repository root.
#![no_main]

use std::collections::{BTreeSet, HashMap};

use libfuzzer_sys::fuzz_target;
use nacre_xhci::ring::{COMMAND_RING, EVENT_RING, EVENT_TRBS};
use nacre_xhci::*;

#[path = "xhci/bus.rs"]
mod bus;

/// Far longer than a bring-up takes, by the machine's clock.
const BOUND_NS: u64 = 15_000_000_000;
const BAR: usize = 0x2000;
const MEMORY: u64 = 0x10_0000;

struct Input<'a>(&'a [u8]);

impl Input<'_> {
    fn byte(&mut self) -> u8 {
        let Some((&byte, rest)) = self.0.split_first() else {
            return 0;
        };
        self.0 = rest;
        byte
    }

    fn word(&mut self) -> u32 {
        u32::from_le_bytes([self.byte(), self.byte(), self.byte(), self.byte()])
    }
}

struct Machine<'a> {
    input: Input<'a>,
    registers: HashMap<usize, u32>,
    memory: Vec<u32>,
    now: u64,
    /// When the driver was last called: no call takes [`BOUND_NS`].
    call: u64,
    /// Where the next event goes, and with what cycle bit.
    place: usize,
    cycle: bool,
}

impl<'a> Machine<'a> {
    fn new(input: &'a [u8]) -> Self {
        // Operational at 0x40, runtime at 0x1000, doorbells at 0x1800,
        // capabilities at 0x1c00: legacy, USB 2 ports 1-4, USB 3 ports 5-8.
        let registers = HashMap::from([
            (0x00, 0x40),
            (0x04, 8 << 24 | 1 << 8 | 32),
            (0x08, 0),
            (0x10, (0x1c00 / 4) << 16 | 1),
            (0x14, 0x1800),
            (0x18, 0x1000),
            (0x48, 1),
            (0x1c00, 1 | 4 << 8),
            (0x1c10, 2 | 4 << 8 | 2 << 24),
            (0x1c14, 0x2042_5355),
            (0x1c18, 1 | 4 << 8),
            (0x1c20, 2 | 3 << 24),
            (0x1c24, 0x2042_5355),
            (0x1c28, 5 | 4 << 8),
        ]);
        Machine {
            input: Input(input),
            registers,
            memory: vec![0; MEMORY_BYTES / 4],
            now: 0,
            call: 0,
            place: 0,
            cycle: true,
        }
    }

    /// Writes an event, mostly where and as the driver looks for it.
    fn event(&mut self) {
        let choice = self.input.byte();
        let mut event = [0, 0, u32::from(self.input.byte()) << 24, 0];
        let kind = match choice & 7 {
            0..=2 => {
                // A completion for one of the first places of the ring.
                let back = u64::from(self.input.byte());
                event[0] = (MEMORY as u32 + COMMAND_RING.0 as u32).wrapping_add((back * 16) as u32);
                33
            }
            3 | 4 => {
                event[0] = u32::from(self.input.byte()) << 24;
                34
            }
            5 => u32::from(self.input.byte() & 63),
            _ => {
                event = [self.input.word(), self.input.word(), self.input.word(), 0];
                33
            }
        };
        let slot = if choice & 8 != 0 {
            u32::from(self.input.byte())
        } else {
            1
        };
        let cycle = self.cycle ^ (choice & 0xf0 == 0xf0);
        event[3] = slot << 24 | kind << 10 | u32::from(cycle);
        let at = EVENT_RING.0 / 4 + 4 * self.place;
        self.memory[at..at + 4].copy_from_slice(&event);
        self.place += 1;
        if self.place == EVENT_TRBS {
            self.place = 0;
            self.cycle = !self.cycle;
        }
    }
}

impl Hw for Machine<'_> {
    fn read32(&mut self, offset: usize) -> u32 {
        assert!(offset < BAR && offset % 4 == 0);
        // A read takes time, so that no loop of reads alone is endless.
        self.now += 1_000;
        assert!(self.now - self.call < BOUND_NS, "a wait without a bound");
        let choice = self.input.byte();
        match choice {
            // The register changes.
            1..=40 => {
                let value = self.input.word();
                self.registers.insert(offset, value);
            }
            41..=60 => {
                let bit = 1 << (self.input.byte() % 32);
                *self.registers.entry(offset).or_default() ^= bit;
            }
            61 => return u32::MAX,
            _ => {}
        }
        self.registers.get(&offset).copied().unwrap_or(0)
    }

    fn write32(&mut self, offset: usize, value: u32) {
        assert!(offset < BAR && offset % 4 == 0);
        // The few things a controller does by itself, so that the bring-up is
        // often got through.
        match offset {
            0x40 => {
                self.registers.insert(0x44, u32::from(value & 1 == 0));
                self.registers.insert(offset, value & !2);
            }
            _ => {
                self.registers.insert(offset, value);
            }
        }
    }

    fn write64(&mut self, offset: usize, value: u64) {
        assert!(offset % 8 == 0);
        self.write32(offset, value as u32);
        self.write32(offset + 4, (value >> 32) as u32);
    }

    fn write8(&mut self, offset: usize, _: u8) {
        assert!(offset < BAR);
    }

    fn load(&mut self, at: usize) -> u32 {
        assert!(at < MEMORY_BYTES && at % 4 == 0);
        self.memory[at / 4]
    }

    fn store(&mut self, at: usize, value: u32) {
        assert!(at < MEMORY_BYTES && at % 4 == 0);
        self.memory[at / 4] = value;
    }

    fn scratchpad(&mut self, page: u16) -> u64 {
        assert!(page < 1023);
        // Now and then somewhere it cannot be.
        let odd = u64::from(self.input.byte() == 0xff);
        0x20_0000 + 4096 * u64::from(page) + odd
    }

    fn release(&mut self) {}
    fn acquire(&mut self) {}

    fn now(&mut self) -> u64 {
        self.now
    }

    fn idle(&mut self, deadline: u64, _: u32) {
        assert!(self.now < deadline, "idle past a deadline");
        self.now = deadline.min(self.now + 5_000_000);
    }
}

/// What must hold of the events the driver reports.
#[derive(Default)]
struct Seen {
    open: BTreeSet<Ticket>,
    /// The driver has submitted commands of its own, whose tickets nobody
    /// was told.
    unknown: bool,
    there: BTreeSet<u8>,
}

impl Seen {
    fn event(&mut self, event: Event) {
        match event {
            Event::Command {
                ticket, command, ..
            } => {
                let own = self.unknown && matches!(command, Command::DisableSlot { .. });
                assert!(self.open.remove(&ticket) || own, "ended twice");
            }
            Event::Port(PortEvent::Connected { port, .. }) => assert!(self.there.insert(port)),
            Event::Port(PortEvent::Disconnected { port }) => assert!(self.there.remove(&port)),
            _ => {}
        }
    }
}

fn session(machine: &mut Machine) -> Option<()> {
    let caps = probe(machine, BAR).ok()?;
    hand_off(machine, &caps).ok()?;
    let halted = halt(machine, &caps).ok()?;
    let reset = reset(machine, &caps, halted).ok()?;
    (machine.place, machine.cycle) = (0, true);
    let mut controller = start(machine, &caps, reset, MEMORY, 16).ok()?;
    let mut seen = Seen::default();
    while !machine.input.0.is_empty() && controller.dead().is_none() {
        machine.call = machine.now;
        match machine.input.byte() % 8 {
            0 => {
                let command = match machine.input.byte() % 3 {
                    0 => Command::NoOp,
                    1 => Command::EnableSlot {
                        slot_type: machine.input.byte(),
                    },
                    _ => Command::DisableSlot {
                        slot: machine.input.byte(),
                    },
                };
                for _ in 0..1 + u32::from(machine.input.byte()) {
                    if let Ok(ticket) = controller.submit(machine, command) {
                        assert!(seen.open.insert(ticket), "a ticket twice");
                    }
                }
            }
            1 | 2 => {
                for _ in 0..1 + machine.input.byte() % 8 {
                    machine.event();
                }
            }
            3 => {
                let port = machine.input.byte();
                controller.reset_port(machine, port);
                let _ = controller.port(machine, port);
            }
            4 => {
                machine.now += u64::from(machine.input.byte()) * 20_000_000;
                if controller.slots_in_doubt() {
                    // Its tickets are not told: they end as the others do.
                    if controller.disable_unknown_slots(machine).is_ok() {
                        seen.unknown = true;
                    }
                }
            }
            5 => {
                // To the next thing due.
                if let Some(at) = controller.next_deadline() {
                    machine.now = machine.now.max(at);
                }
            }
            _ => {
                let mut count = 0;
                let began = machine.now;
                let polled = controller.poll(machine, |event| {
                    count += 1;
                    seen.event(event);
                });
                // Or the program would spin.
                if let (Ok(_), Some(at)) = (polled, controller.next_deadline()) {
                    assert!(at > began, "a deadline that has passed: {at} {began}");
                }
                // A ring of events, a command ring of time-outs and three for
                // each port.
                assert!(count <= EVENT_TRBS + 256 + 3 * 255);
            }
        }
    }
    controller.abandon(|event| seen.event(event));
    assert!(seen.open.is_empty(), "a command that did not end");
    Some(())
}

fuzz_target!(|data: &[u8]| {
    let Some((&first, data)) = data.split_first() else {
        return;
    };
    if first & 1 != 0 {
        return bus::run(data);
    }
    let mut machine = Machine::new(data);
    // And once more over what the first left.
    session(&mut machine);
    machine.call = machine.now;
    session(&mut machine);
});
