//! A controller in memory, for the tests: it behaves as the specification says,
//! has what QEMU's models lack (the hand-off from the firmware, scratchpads,
//! 64-byte contexts, a reset that takes time, a controller that never becomes
//! ready), checks the order of what the driver does, and can be told to
//! misbehave. What the driver must not do is kept in [`Fake::wrongs`].

extern crate std;

use std::collections::{BTreeMap, BTreeSet};
use std::format;
use std::string::String;
use std::vec;
use std::vec::Vec;

use crate::regs::*;
use crate::ring::*;
use crate::{BUS_MEMORY_BYTES, Hw, MEMORY_BYTES};

pub mod usb;

/// The shared memory's device address for a bus: below 4 GiB.
pub const LOW: u64 = 0x0340_0000;
/// Memory past the bus's, for sessions' regions.
pub const DATA_BYTES: usize = 0x8_0000;

pub const BAR: usize = 0x4000;
/// The shared memory's device address: above 4 GiB.
pub const MEMORY: u64 = 0x12_3451_0000;
pub const PAGES: u64 = 0x20_0000_0000;
pub const OP: usize = 0x80;
pub const RUNTIME: usize = 0x1000;
pub const DOORBELLS: usize = 0x2000;
pub const EXTENDED: usize = 0x3000;
pub const LEGACY: usize = EXTENDED;
/// Ports 1 to 4 are USB 2, 5 and 6 are USB 3.
pub const PORTS: usize = 6;

const MS: u64 = 1_000_000;

#[derive(Clone, Copy, Debug, Default)]
pub struct Port {
    pub sc: u32,
    /// The speed number of the device that is plugged in.
    pub device: Option<u32>,
    /// A reset or the USB 3 training ends at this time.
    pub done_at: Option<u64>,
    pub reset_never_ends: bool,
    pub reset_fails: bool,
    pub never_trains: bool,
    /// A USB 3 link that only a warm reset brings up: it goes to Error.
    pub inactive: bool,
    /// The same, to Compliance, which no change bit reports.
    pub compliance: bool,
    /// A link in error that a warm reset does not help.
    pub broken: bool,
    /// The reset under way is a warm one.
    warm: bool,
    /// Sets its change bit again as soon as it is cleared.
    pub sticky_change: bool,
    /// When it was last enabled, and whether it has been since the last
    /// Address Device for it.
    pub enabled_at: u64,
    pub fresh: bool,
}

pub struct Fake {
    pub time: u64,
    /// What may not happen, and did.
    pub wrongs: Vec<String>,

    // The registers that only say things, by offset.
    pub rom: BTreeMap<usize, u32>,

    pub usbcmd: u32,
    pub usbsts: u32,
    pub config: u32,
    pub crcr: u64,
    pub dcbaap: u64,
    pub iman: u32,
    pub imod: u32,
    pub erstsz: u32,
    pub erstba: u64,
    pub erdp: u64,
    pub legsup: u32,
    pub legctl: u32,
    pub ports: [Port; PORTS],

    pub memory: Vec<u32>,
    /// The memory's device address.
    pub base: u64,
    /// What [`Hw::load`] and [`Hw::store`] reach.
    pub limit: usize,
    pub devices: [Option<usb::Device>; PORTS],
    pub usb_slots: BTreeMap<u8, usb::Slot>,
    pub zeroed: BTreeSet<u16>,

    // The controller's own state.
    pub command_at: u64,
    pub command_cycle: bool,
    pub event_index: usize,
    pub event_cycle: bool,
    event_full: bool,
    /// The command that hangs.
    pub hanging: Option<u64>,
    pub slots: BTreeSet<u8>,
    pub executed: u64,

    reset_at: Option<u64>,
    abort_at: Option<u64>,
    bios_at: Option<u64>,

    // Order of stores and loads.
    unreleased: BTreeSet<usize>,
    cycle_read: bool,
    events_read: bool,

    // What it can be told.
    pub bios_release_after: Option<u64>,
    pub never_ready: bool,
    pub reset_never_ends: bool,
    pub never_halts: bool,
    pub never_runs: bool,
    pub gone: bool,
    pub reset_takes: u64,
    /// "Not ready" stays this long after the reset bit has cleared.
    pub ready_after: u64,
    /// Commands of these TRB types are never answered.
    pub hang: BTreeSet<u32>,
    pub ignore_abort: bool,
    pub ignore_doorbell: bool,
    /// An abort posts no "aborted" completion.
    pub quiet_abort: bool,
    /// The ring stops this long after the abort.
    pub abort_takes: u64,
    /// Events to drop.
    pub lose_events: u32,
    /// Events to write with the wrong cycle bit.
    pub stale_events: u32,
    /// The slot Enable Slot answers with, whatever is free.
    pub slot_answer: Option<u8>,
    /// Port events for devices that were there at Run, as the specification
    /// says. Off, as QEMU does it.
    pub port_events_at_run: bool,
    /// Writes of 64 bits there were.
    pub wide: u64,
    /// The command that hangs succeeds as the abort comes, which then hits
    /// the one after it (4.6.1.2).
    pub finish_then_abort: bool,
    /// Stop Endpoints of a running endpoint that are refused, as by a
    /// controller that has not yet seen its doorbell.
    pub stop_refused: u32,
    /// Stop Endpoints of a running endpoint that are refused while its output
    /// context says stopped, and it runs on.
    pub stop_lies: u32,
    lie: Option<(u8, u8)>,
    /// A silent control transfer is stopped in its setup stage.
    pub stop_at_setup: bool,
}

impl Fake {
    pub fn new() -> Self {
        let mut rom = BTreeMap::new();
        rom.insert(CAPLENGTH, 0x0120_0000 | OP as u32);
        rom.insert(HCSPARAMS1, (PORTS as u32) << 24 | 1 << 8 | 32);
        rom.insert(HCSPARAMS2, 0);
        rom.insert(HCCPARAMS1, (EXTENDED as u32 / 4) << 16 | HCC_AC64);
        rom.insert(DBOFF, DOORBELLS as u32);
        rom.insert(RTSOFF, RUNTIME as u32);
        rom.insert(OP + PAGESIZE, 1);
        // Legacy support, then USB 2 ports 1-4, then USB 3 ports 5-6.
        rom.insert(LEGACY, CAP_LEGACY | 4 << 8);
        for (at, next, major, first, count) in [(0x10, 8, 2u32, 1u32, 4u32), (0x30, 0, 3, 5, 2)] {
            let at = EXTENDED + at;
            rom.insert(at, CAP_PROTOCOL | next << 8 | major << 24);
            rom.insert(at + 4, PROTOCOL_USB);
            rom.insert(at + 8, first | count << 8);
            rom.insert(at + 12, 0);
        }
        let mut fake = Fake {
            time: 1,
            wrongs: Vec::new(),
            rom,
            usbcmd: 0,
            usbsts: STS_HCH,
            config: 0,
            crcr: 0,
            dcbaap: 0,
            iman: 0,
            imod: 0,
            erstsz: 0,
            erstba: 0,
            erdp: 0,
            legsup: CAP_LEGACY | 4 << 8 | LEGSUP_BIOS,
            legctl: 0xe000_e011 | 7 << 1,
            ports: [Port::default(); PORTS],
            memory: vec![0xa5a5_a5a5; MEMORY_BYTES / 4],
            base: MEMORY,
            limit: MEMORY_BYTES,
            devices: Default::default(),
            usb_slots: BTreeMap::new(),
            zeroed: BTreeSet::new(),
            command_at: 0,
            command_cycle: false,
            event_index: 0,
            event_cycle: true,
            event_full: false,
            hanging: None,
            slots: BTreeSet::new(),
            executed: 0,
            reset_at: None,
            abort_at: None,
            bios_at: None,
            unreleased: BTreeSet::new(),
            cycle_read: false,
            events_read: false,
            bios_release_after: Some(10 * MS),
            never_ready: false,
            reset_never_ends: false,
            never_halts: false,
            never_runs: false,
            gone: false,
            reset_takes: 5 * MS,
            ready_after: 0,
            hang: BTreeSet::new(),
            ignore_abort: false,
            ignore_doorbell: false,
            quiet_abort: false,
            abort_takes: 0,
            lose_events: 0,
            stale_events: 0,
            slot_answer: None,
            port_events_at_run: false,
            wide: 0,
            finish_then_abort: false,
            stop_refused: 0,
            stop_lies: 0,
            lie: None,
            stop_at_setup: false,
        };
        for port in &mut fake.ports {
            port.sc = PORT_PP | 5 << PORT_PLS_SHIFT;
        }
        fake
    }

    /// One whose memory holds a bus and session regions.
    pub fn for_bus() -> Self {
        let mut fake = Fake::new();
        fake.base = LOW;
        fake.limit = BUS_MEMORY_BYTES;
        fake.memory = vec![0xa5a5_a5a5; (BUS_MEMORY_BYTES + DATA_BYTES) / 4];
        fake
    }

    pub fn scratchpads(&mut self, count: u32) {
        self.rom
            .insert(HCSPARAMS2, (count >> 5) << 21 | (count & 31) << 27);
    }

    pub fn usb3(port: u8) -> bool {
        port >= 5
    }

    pub fn running(&self) -> bool {
        self.usbsts & STS_HCH == 0
    }

    fn wrong(&mut self, what: &str) {
        if self.wrongs.len() < 20 {
            self.wrongs.push(what.into());
        }
    }

    // Ports.

    /// Sets change bits; an event goes out if none was set before (4.19.2).
    fn change(&mut self, n: usize, bits: u32) {
        let before = self.ports[n].sc & PORT_CHANGES;
        self.ports[n].sc |= bits;
        if before == 0 && self.running() {
            self.port_event(n as u8 + 1);
        }
    }

    pub fn port_event(&mut self, port: u8) {
        self.post([
            u32::from(port) << 24,
            0,
            1 << 24,
            trb::PORT_EVENT << trb::TYPE_SHIFT,
        ]);
    }

    pub fn plug(&mut self, port: u8, speed_id: u32) {
        let n = usize::from(port) - 1;
        let time = self.time;
        let p = &mut self.ports[n];
        p.device = Some(speed_id);
        if p.sc & PORT_PP == 0 {
            return;
        }
        if !Self::usb3(port) {
            p.sc = p.sc & !(15 << PORT_PLS_SHIFT) | PORT_CCS | 7 << PORT_PLS_SHIFT;
            return self.change(n, PORT_CSC);
        }
        // USB 3: not "connected" until the link is up (5.4.8, note 81).
        if p.inactive || p.compliance {
            let (link, bits) = if p.compliance {
                (PLS_COMPLIANCE, 0)
            } else {
                (PLS_INACTIVE, PORT_PLC | PORT_CEC)
            };
            p.sc = p.sc & !(15 << PORT_PLS_SHIFT | PORT_CCS | PORT_PED) | link << PORT_PLS_SHIFT;
            if bits != 0 {
                self.change(n, bits);
            }
        } else {
            p.sc = p.sc & !(15 << PORT_PLS_SHIFT) | 7 << PORT_PLS_SHIFT;
            if p.never_trains {
                p.sc |= PORT_CCS;
                self.change(n, PORT_CSC);
            } else {
                p.done_at = Some(time + 20 * MS);
            }
        }
    }

    /// An enabled USB 3 link fails: the Error state (figure 4-27).
    pub fn link_error(&mut self, port: u8) {
        let n = usize::from(port) - 1;
        let p = &mut self.ports[n];
        p.inactive = true;
        p.done_at = None;
        p.sc = p.sc & (PORT_PP | PORT_CHANGES) | PLS_INACTIVE << PORT_PLS_SHIFT;
        self.change(n, PORT_CSC | PORT_PLC);
    }

    pub fn unplug(&mut self, port: u8) {
        let n = usize::from(port) - 1;
        let p = &mut self.ports[n];
        p.device = None;
        p.done_at = None;
        p.sc = p.sc & (PORT_PP | PORT_CHANGES) | 5 << PORT_PLS_SHIFT;
        self.change(n, PORT_CSC);
    }

    pub fn over_current(&mut self, port: u8, on: bool) {
        let n = usize::from(port) - 1;
        if on {
            self.ports[n].sc = PORT_OCA | self.ports[n].sc & PORT_CHANGES;
        } else {
            self.ports[n].sc &= !PORT_OCA;
        }
        self.change(n, PORT_OCC);
    }

    /// The controller disables a port by itself (a port error).
    pub fn disable(&mut self, port: u8) {
        let n = usize::from(port) - 1;
        self.ports[n].sc &= !PORT_PED;
        self.change(n, PORT_PEC);
    }

    fn enable(&mut self, n: usize, mut extra: u32) {
        let Some(speed) = self.ports[n].device else {
            return;
        };
        let p = &mut self.ports[n];
        if p.sc & PORT_CCS == 0 {
            p.sc |= PORT_CCS;
            extra |= PORT_CSC;
        }
        p.sc = p.sc & !(15 << PORT_PLS_SHIFT | 15 << PORT_SPEED_SHIFT | PORT_PR)
            | PORT_PED
            | speed << PORT_SPEED_SHIFT;
        self.ports[n].enabled_at = self.time;
        self.ports[n].fresh = true;
        self.change(n, extra);
    }

    fn write_port(&mut self, n: usize, value: u32) {
        if !self.running() {
            self.wrong("PORTSC written while halted");
        }
        let old = self.ports[n].sc;
        if value & PORT_PED != 0 {
            // Only a USB 2 port whose device cannot be served is disabled.
            if Self::usb3(n as u8 + 1) {
                self.wrong("a write that disables a port");
            }
            self.ports[n].sc &= !PORT_PED;
        }
        if old & PORT_PP != 0 && value & PORT_PP == 0 {
            self.wrong("a write that takes a port's power");
        }
        self.ports[n].sc &= !(value & PORT_CHANGES);
        if self.ports[n].sticky_change && value & PORT_CHANGES != 0 {
            self.ports[n].sc |= PORT_CSC;
        }
        if old & PORT_PP == 0 && value & PORT_PP != 0 {
            self.ports[n].sc |= PORT_PP;
            if let Some(speed) = self.ports[n].device {
                self.plug(n as u8 + 1, speed);
            }
        }
        let usb3 = Self::usb3(n as u8 + 1);
        let takes = self.time + 50 * MS;
        let port = &mut self.ports[n];
        if value & PORT_WPR != 0 {
            if !usb3 {
                return self.wrong("warm reset of a USB 2 port");
            }
            port.warm = true;
            port.sc = port.sc & !(PORT_PED | PORT_CCS | PORT_CAS) | PORT_PR;
            port.done_at = Some(takes);
        } else if value & PORT_PR != 0 && port.sc & PORT_CCS != 0 {
            port.warm = false;
            port.sc = port.sc & !PORT_PED | PORT_PR;
            port.done_at = Some(takes);
            if let Some(device) = &mut self.devices[n] {
                device.reset();
            }
        }
    }

    fn port_done(&mut self, n: usize) {
        self.ports[n].done_at = None;
        let usb3 = Self::usb3(n as u8 + 1);
        let port = &mut self.ports[n];
        if port.sc & PORT_PR == 0 {
            // USB 3 training. One that never trains is "connected" and no
            // more, as a lax controller may say it.
            return self.enable(n, 0);
        }
        if port.reset_never_ends {
            return;
        }
        // "Warm reset changed" after a warm one only (5.4.8, `WRC`).
        let done = if port.warm {
            PORT_PRC | PORT_WRC
        } else {
            PORT_PRC
        };
        if port.warm && (port.broken || port.device.is_none()) {
            let link = if port.broken { PLS_INACTIVE } else { 5 };
            port.sc = port.sc & !(15 << PORT_PLS_SHIFT | PORT_PR) | link << PORT_PLS_SHIFT;
            self.change(n, done);
        } else if port.reset_fails {
            port.sc &= !(PORT_PR | PORT_PED);
            self.change(n, PORT_PRC);
        } else {
            if usb3 {
                (port.inactive, port.compliance) = (false, false);
            }
            self.enable(n, done);
        }
    }

    // Events.

    fn word(&self, address: u64) -> usize {
        assert!(
            address >= self.base && address < self.base + 4 * self.memory.len() as u64,
            "DMA at {address:#x}"
        );
        ((address - self.base) / 4) as usize
    }

    fn address(&self, address: u64) -> u64 {
        u64::from(self.memory[self.word(address)])
            | u64::from(self.memory[self.word(address + 4)]) << 32
    }

    /// Writes an event, as the controller would (4.9.4).
    pub fn post(&mut self, event: [u32; 4]) {
        if !self.running() || self.event_full {
            return;
        }
        if self.lose_events > 0 {
            self.lose_events -= 1;
            return;
        }
        let segment = self.address(self.erstba);
        let size = self.memory[self.word(self.erstba + 8)] as usize;
        let dequeue = ((self.erdp & !15) - segment) as usize / 16;
        let mut event = event;
        if (self.event_index + 1) % size == dequeue {
            self.event_full = true;
            event = [0, 0, 21 << 24, trb::HOST_EVENT << trb::TYPE_SHIFT];
        }
        let mut cycle = self.event_cycle;
        if self.stale_events > 0 {
            self.stale_events -= 1;
            cycle = !cycle;
        }
        let at = self.word(segment + 16 * self.event_index as u64);
        self.memory[at..at + 3].copy_from_slice(&event[..3]);
        self.memory[at + 3] = event[3] & !1 | u32::from(cycle);
        self.event_index += 1;
        if self.event_index == size {
            self.event_index = 0;
            self.event_cycle = !self.event_cycle;
        }
        self.iman |= IMAN_IP;
        self.usbsts |= STS_EINT;
        self.erdp |= u64::from(ERDP_EHB);
    }

    pub fn complete(&mut self, trb_address: u64, code: u32, slot: u8) {
        let kind = trb::COMMAND_EVENT << trb::TYPE_SHIFT;
        self.post([
            trb_address as u32,
            (trb_address >> 32) as u32,
            code << 24,
            kind | u32::from(slot) << 24,
        ]);
    }

    // Commands.

    fn run_commands(&mut self) {
        if !self.running() || self.hanging.is_some() {
            return;
        }
        self.crcr |= u64::from(CRCR_CRR);
        let base = self.base + COMMAND_RING.0 as u64;
        for _ in 0..2 * COMMAND_TRBS {
            let at = self.command_at;
            if at < base || at >= base + COMMAND_RING.1 as u64 {
                return self.wrong("command pointer outside the ring");
            }
            let word = self.word(at);
            let control = self.memory[word + 3];
            if (control & trb::CYCLE != 0) != self.command_cycle {
                return;
            }
            let kind = control >> trb::TYPE_SHIFT & 63;
            if kind == trb::LINK {
                if self.address(at) != base || control & trb::TOGGLE == 0 {
                    self.wrong("a bad link");
                }
                self.command_at = base;
                self.command_cycle = !self.command_cycle;
                continue;
            }
            if self.hang.contains(&kind) {
                self.hanging = Some(at);
                return;
            }
            self.command_at = at + 16;
            self.executed += 1;
            let slot = (control >> 24) as u8;
            let (code, slot) = match kind {
                trb::NO_OP => (1, 0),
                trb::ENABLE_SLOT => {
                    let free = (1..=self.config as u8).find(|slot| !self.slots.contains(slot));
                    match (self.slot_answer, free) {
                        (Some(answer), _) => (1, answer),
                        (None, Some(slot)) => {
                            self.slots.insert(slot);
                            (1, slot)
                        }
                        (None, None) => (9, 0),
                    }
                }
                trb::DISABLE_SLOT => {
                    self.usb_slots.remove(&slot);
                    (if self.slots.remove(&slot) { 1 } else { 11 }, slot)
                }
                _ => {
                    let parameter = self.address(at);
                    (self.slot_command(kind, parameter, control), slot)
                }
            };
            self.complete(at, code, slot);
        }
        self.wrong("a ring without an end");
    }

    fn abort(&mut self) {
        self.abort_at = None;
        if self.finish_then_abort {
            if let Some(at) = self.hanging.take() {
                self.complete(at, 1, 1);
                self.hanging = Some(at + 16);
            }
        }
        if let Some(at) = self.hanging.take() {
            self.command_at = at + 16;
            if !self.quiet_abort {
                self.complete(at, 25, 0);
            }
        }
        self.crcr &= !u64::from(CRCR_CRR);
        let at = self.command_at;
        self.complete(at, 24, 0);
    }

    // The controller as a whole.

    fn reset(&mut self) {
        self.reset_at = Some(self.time);
        self.usbcmd = CMD_HCRST;
        self.usbsts = STS_HCH | STS_CNR;
        (self.config, self.crcr, self.dcbaap) = (0, 0, 0);
        (self.iman, self.imod, self.erstsz, self.erstba, self.erdp) = (0, 4000, 0, 0, 0);
        self.hanging = None;
        self.abort_at = None;
        self.slots.clear();
        self.usb_slots.clear();
        self.zeroed.clear();
        for n in 0..PORTS {
            let device = self.ports[n].device;
            self.ports[n].sc = PORT_PP | 5 << PORT_PLS_SHIFT;
            self.ports[n].done_at = None;
            if let Some(speed) = device {
                self.plug(n as u8 + 1, speed);
            }
        }
    }

    fn tick(&mut self) {
        if let Some(at) = self.reset_at {
            if !self.reset_never_ends && self.time >= at + self.reset_takes {
                self.usbcmd &= !CMD_HCRST;
                if !self.never_ready && self.time >= at + self.reset_takes + self.ready_after {
                    self.usbsts &= !STS_CNR;
                    self.reset_at = None;
                }
            }
        }
        if self.never_ready {
            self.usbsts |= STS_CNR;
        }
        if self.abort_at.is_some_and(|at| self.time >= at) {
            self.abort();
        }
        if self.bios_at.is_some_and(|at| self.time >= at) {
            self.bios_at = None;
            self.legsup &= !LEGSUP_BIOS;
        }
        for n in 0..PORTS {
            if self.ports[n].done_at.is_some_and(|at| self.time >= at) {
                self.port_done(n);
            }
        }
        self.run_endpoints();
    }

    /// What must be there when the controller is set running (4.2).
    fn check_start(&mut self) {
        if !self.unreleased.is_empty() {
            self.wrong("run before the memory was released");
        }
        if self.config & 0xff == 0 || self.erstsz != 1 || self.dcbaap != self.base {
            return self.wrong("run without its registers");
        }
        if self.address(self.erstba) != self.base + EVENT_RING.0 as u64
            || self.memory[self.word(self.erstba + 8)] != EVENT_TRBS as u32
            || self.erdp & !15 != self.base + EVENT_RING.0 as u64
            || self.command_at != self.base + COMMAND_RING.0 as u64
            || !self.command_cycle
        {
            self.wrong("run with the rings not set up");
        }
        let ring = EVENT_RING.0 / 4;
        if self.memory[ring..ring + EVENT_RING.1 / 4]
            .iter()
            .any(|&word| word != 0)
        {
            self.wrong("run with an event ring that is not zero");
        }
        let count = self.rom[&HCSPARAMS2];
        let count = ((count >> 21 & 31) << 5 | count >> 27) as u16;
        let array = self.address(self.dcbaap);
        if count == 0 {
            if array != 0 {
                self.wrong("a scratchpad array that was not asked for");
            }
        } else if array != self.base + SCRATCHPAD_ARRAY.0 as u64 {
            self.wrong("no scratchpad array");
        } else {
            for page in 0..count {
                let entry = self.address(array + 8 * u64::from(page));
                if entry != PAGES + 4096 * u64::from(page) || !self.zeroed.contains(&page) {
                    return self.wrong("a scratchpad page is wrong");
                }
            }
        }
        if (1..=self.config as u8).any(|slot| self.address(self.dcbaap + 8 * u64::from(slot)) != 0)
        {
            self.wrong("contexts from before");
        }
    }

    fn write_operational(&mut self, register: usize, value: u32) {
        if self.usbsts & STS_CNR != 0 && register != USBSTS {
            self.wrong("written while not ready");
        }
        if self.usbcmd & CMD_HCRST != 0 {
            self.wrong("written during a reset");
        }
        match register {
            USBCMD => {
                if value & CMD_HCRST != 0 {
                    if !self.running() {
                        return self.reset();
                    }
                    return self.wrong("reset while running");
                }
                let was = self.usbcmd;
                self.usbcmd = value;
                if value & CMD_RUN != 0 && was & CMD_RUN == 0 {
                    if self.running() {
                        self.wrong("run while not halted");
                    }
                    self.check_start();
                    if !self.never_runs {
                        self.usbsts &= !STS_HCH;
                        for n in 0..PORTS {
                            // Devices from before give an event (4.19.4); the
                            // driver must not need it.
                            if self.ports[n].sc & PORT_CHANGES != 0 && self.port_events_at_run {
                                self.port_event(n as u8 + 1);
                            }
                        }
                    }
                }
                if value & CMD_RUN == 0 && !self.never_halts {
                    self.usbsts |= STS_HCH;
                    self.crcr &= !u64::from(CRCR_CRR);
                    self.hanging = None;
                }
            }
            USBSTS => self.usbsts &= !(value & (STS_HSE | STS_EINT)),
            CONFIG => self.config = value,
            r if r == CRCR || r == CRCR + 4 => {
                if self.crcr & u64::from(CRCR_CRR) != 0 {
                    if r == CRCR && value & CRCR_CA != 0 && !self.ignore_abort {
                        if self.abort_takes == 0 {
                            self.abort();
                        } else {
                            self.abort_at = Some(self.time + self.abort_takes);
                        }
                    }
                    return;
                }
                if r == CRCR && value & CRCR_CA != 0 {
                    // With the ring stopped this would be taken for a pointer.
                    self.wrong("an abort of a ring that is not running");
                }
                if !self.unreleased.is_empty() {
                    self.wrong("CRCR before the memory was released");
                }
                let shift = if r == CRCR { 0 } else { 32 };
                self.crcr = self.crcr & !(0xffff_ffff << shift) | u64::from(value) << shift;
                // The pointer has bits 63:6 only (5.4.5).
                self.command_at = self.crcr & !63;
                self.command_cycle = self.crcr & 1 != 0;
                self.hanging = None;
            }
            r if r == DCBAAP => self.dcbaap = self.dcbaap & !0xffff_ffff | u64::from(value),
            r if r == DCBAAP + 4 => {
                self.dcbaap = self.dcbaap & 0xffff_ffff | u64::from(value) << 32
            }
            r if r >= PORTSC && r < PORTSC + PORTS * PORT_BYTES && r % PORT_BYTES == 0 => {
                self.write_port((r - PORTSC) / PORT_BYTES, value)
            }
            _ => self.wrong(&format!("write of operational register {register:#x}")),
        }
    }

    fn write_runtime(&mut self, register: usize, value: u32) {
        if self.usbsts & STS_CNR != 0 {
            self.wrong("written while not ready");
        }
        let half = |old: u64, high: bool| {
            if high {
                old & 0xffff_ffff | u64::from(value) << 32
            } else {
                old & !0xffff_ffff | u64::from(value)
            }
        };
        match register {
            IMAN => self.iman = value & IMAN_IE | self.iman & IMAN_IP & !value,
            IMOD => self.imod = value,
            ERSTSZ => self.erstsz = value,
            r if r == ERSTBA || r == ERSTBA + 4 => {
                if !self.unreleased.is_empty() {
                    self.wrong("ERSTBA before the memory was released");
                }
                if self.erstsz != 1 || self.erdp == 0 {
                    self.wrong("ERSTBA before the size and the dequeue pointer");
                }
                self.erstba = half(self.erstba, r != ERSTBA);
                (self.event_index, self.event_cycle, self.event_full) = (0, true, false);
            }
            ERDP => {
                if self.events_read {
                    self.wrong("ERDP before the reads were done");
                }
                let busy = self.erdp & u64::from(ERDP_EHB) & !u64::from(value & ERDP_EHB);
                self.erdp = half(self.erdp, false) & !u64::from(ERDP_EHB) | busy;
                self.event_full = false;
            }
            r if r == ERDP + 4 => self.erdp = half(self.erdp, true),
            _ => self.wrong(&format!("write of runtime register {register:#x}")),
        }
    }
}

impl Hw for Fake {
    fn read32(&mut self, offset: usize) -> u32 {
        assert!(offset % 4 == 0 && offset < BAR, "read at {offset:#x}");
        self.time += 100;
        self.tick();
        if self.gone {
            return u32::MAX;
        }
        if let Some(&value) = self.rom.get(&offset) {
            if offset != LEGACY {
                return value;
            }
        }
        if offset == LEGACY {
            return self.legsup;
        }
        if offset == LEGACY + LEGCTLSTS {
            return self.legctl;
        }
        if (OP..RUNTIME).contains(&offset) {
            if self.reset_at.is_some_and(|at| self.time < at + MS) {
                self.wrong("read too soon after a reset");
            }
            return match offset - OP {
                USBCMD => self.usbcmd,
                USBSTS => self.usbsts,
                CONFIG => self.config,
                // The pointer and the cycle state read as 0.
                CRCR => self.crcr as u32 & CRCR_CRR,
                r if r >= PORTSC && r < PORTSC + PORTS * PORT_BYTES && r % PORT_BYTES == 0 => {
                    self.ports[(r - PORTSC) / PORT_BYTES].sc
                }
                _ => 0,
            };
        }
        if (RUNTIME..DOORBELLS).contains(&offset) {
            return match offset - RUNTIME {
                IMAN => self.iman,
                ERDP => self.erdp as u32,
                _ => 0,
            };
        }
        0
    }

    fn write32(&mut self, offset: usize, value: u32) {
        assert!(offset % 4 == 0 && offset < BAR, "write at {offset:#x}");
        self.time += 100;
        self.tick();
        if self.gone {
            return;
        }
        if offset == LEGACY + LEGCTLSTS {
            if value & LEGCTL_PRESERVE != self.legctl & LEGCTL_PRESERVE {
                self.wrong("reserved bits of USBLEGCTLSTS changed");
            }
            self.legctl = value & !LEGCTL_STATUS | self.legctl & LEGCTL_STATUS & !value;
        } else if (OP..RUNTIME).contains(&offset) {
            self.write_operational(offset - OP, value);
        } else if (RUNTIME..DOORBELLS).contains(&offset) {
            self.write_runtime(offset - RUNTIME, value);
        } else if offset == DOORBELLS {
            if value != 0 {
                self.wrong("a command doorbell with a target");
            }
            if !self.unreleased.is_empty() {
                self.wrong("doorbell before the TRB was released");
            }
            if self.abort_at.is_some() {
                self.wrong("doorbell while the ring is stopping");
            }
            if !self.ignore_doorbell {
                self.run_commands();
            }
        } else if (DOORBELLS + 4..DOORBELLS + 4 * 33).contains(&offset) {
            self.doorbell(((offset - DOORBELLS) / 4) as u8, value);
        } else {
            self.wrong(&format!("write of register {offset:#x}"));
        }
    }

    fn write64(&mut self, offset: usize, value: u64) {
        assert!(offset % 8 == 0, "a 64-bit write at {offset:#x}");
        if self.rom[&HCCPARAMS1] & HCC_AC64 == 0 {
            self.wrong("a 64-bit write of a 32-bit controller");
        }
        self.wide += 1;
        // One access: an abort that stops the ring does not let the high half
        // through as a pointer.
        let aborting = offset == OP + CRCR && self.crcr & u64::from(CRCR_CRR) != 0;
        self.write32(offset, value as u32);
        if !aborting {
            self.write32(offset + 4, (value >> 32) as u32);
        }
    }

    fn write8(&mut self, offset: usize, value: u8) {
        assert!(offset < BAR);
        self.time += 100;
        self.tick();
        if offset == LEGACY + 3 && value == 1 {
            self.legsup |= LEGSUP_OS;
            if self.legsup & LEGSUP_BIOS != 0 {
                self.bios_at = self.bios_release_after.map(|after| self.time + after);
            }
        } else if offset == LEGACY + 2 && value == 0 {
            self.legsup &= !LEGSUP_BIOS;
        } else {
            self.wrong("a byte write that is no semaphore");
        }
    }

    fn load(&mut self, at: usize) -> u32 {
        assert!(at % 4 == 0 && at < self.limit, "load at {at:#x}");
        if at >= EVENT_RING.0 && at < MEMORY_BYTES {
            self.events_read = true;
            if at % 16 == 12 {
                self.cycle_read = true;
            } else if self.cycle_read {
                self.wrong("an event read before the acquire after its cycle bit");
            }
        }
        self.memory[at / 4]
    }

    fn store(&mut self, at: usize, value: u32) {
        assert!(at % 4 == 0 && at < self.limit, "store at {at:#x}");
        let commands = COMMAND_RING.0..COMMAND_RING.0 + COMMAND_RING.1;
        if commands.contains(&at) && at % 16 == 12 && value != 0 {
            if (1..4).any(|k| self.unreleased.contains(&(at - 4 * k))) {
                self.wrong("a TRB given before its words were released");
            }
        }
        self.unreleased.insert(at);
        self.memory[at / 4] = value;
    }

    fn scratchpad(&mut self, page: u16) -> u64 {
        self.zeroed.insert(page);
        PAGES + 4096 * u64::from(page)
    }

    fn release(&mut self) {
        self.unreleased.clear();
        self.events_read = false;
    }

    fn acquire(&mut self) {
        self.cycle_read = false;
    }

    fn now(&mut self) -> u64 {
        self.tick();
        self.time
    }

    fn idle(&mut self, deadline: u64, _turn: u32) {
        assert!(self.time < deadline, "idle past a deadline");
        self.time = deadline.min(self.time + 5 * MS);
        self.tick();
    }
}
