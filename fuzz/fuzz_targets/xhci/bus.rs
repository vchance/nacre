//! The bus over a controller and devices that the input steers: commands are
//! run, rings are read and descriptors answered, mostly rightly. Every request
//! must end once, never with more bytes than asked, and no region may come
//! back while the controller, as it really is, could still write to it. At the
//! end the controller behaves and time goes on: every request with a time
//! limit and every closed session must then have ended.

use std::collections::{BTreeMap, HashMap, HashSet};

use nacre_usb::bind::{Named, PortPath};
use nacre_usb::request::Setup;
use nacre_xhci::ring::{EVENT_RING, EVENT_TRBS};
use nacre_xhci::*;

use super::Input;

const BAR: usize = 0x2000;
const MEMORY: u64 = 0x10_0000;
const REGIONS: u64 = 0x80_0000;
const REGION: u32 = 0x2_0000;
const PORTSC: usize = 0x440;

/// Device and configuration descriptors: a stick, a keyboard, an adapter.
const DEVICES: [(&str, &str); 3] = [
    (
        "1201000200000040f4460100000001020301",
        "09022000010105c000090400000208065000070581020002000705020200 0200",
    ),
    (
        "120100020000004027060100000001040b01",
        "09022200010108a03209040000010301010009211101 0001223f000705810308 0007",
    ),
    (
        "12010002020000402505a2a4000001020a01",
        "09025000020107c032090400000102060005 24 0010010524060001 0d240f0300000000ea05000000 070581031000 20 09040100000a000000 09040101020a000004 07058202400000 07050202400000",
    ),
];

fn hex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text
        .bytes()
        .filter_map(|b| (b as char).to_digit(16).map(|d| d as u8))
        .collect();
    digits.chunks_exact(2).map(|p| p[0] << 4 | p[1]).collect()
}

#[derive(Clone, Copy)]
struct Endpoint {
    dequeue: u64,
    cycle: bool,
    running: bool,
    halted: bool,
}

struct Machine<'a> {
    input: Input<'a>,
    registers: HashMap<usize, u32>,
    memory: Vec<u32>,
    now: u64,
    place: usize,
    cycle: bool,
    command: (u64, bool),
    slots: HashSet<u8>,
    endpoints: BTreeMap<(u8, u8), Endpoint>,
    /// What device each port has.
    devices: [Option<usize>; 9],
    slot_ports: HashMap<u8, u8>,
    /// Regions that a made up event may have lied about.
    exempt: HashSet<u64>,
    /// Every command succeeds from now on.
    honest: bool,
    /// What `CRCR` says: the command ring runs, from the first command
    /// doorbell to the abort.
    running: bool,
}

impl<'a> Machine<'a> {
    fn new(input: &'a [u8]) -> Self {
        let registers = HashMap::from([
            (0x00, 0x40),
            (0x04, 8 << 24 | 1 << 8 | 32),
            (0x08, 0),
            (0x10, (0x1c00 / 4) << 16 | 1),
            (0x14, 0x1800),
            (0x18, 0x1000),
            (0x48, 1),
            (0x1c00, 2 | 4 << 8 | 2 << 24),
            (0x1c04, 0x2042_5355),
            (0x1c08, 1 | 4 << 8),
            (0x1c10, 2 | 3 << 24),
            (0x1c14, 0x2042_5355),
            (0x1c18, 5 | 4 << 8),
            (0x44, 1),
        ]);
        Machine {
            input: Input(input),
            registers,
            memory: vec![0; (BUS_MEMORY_BYTES + 0x20_0000) / 4],
            now: 0,
            place: 0,
            cycle: true,
            command: (0, true),
            slots: HashSet::new(),
            endpoints: BTreeMap::new(),
            devices: [None; 9],
            slot_ports: HashMap::new(),
            exempt: HashSet::new(),
            honest: false,
            running: false,
        }
    }

    fn word(&self, address: u64) -> u32 {
        let at = address.wrapping_sub(MEMORY) / 4;
        self.memory.get(at as usize).copied().unwrap_or(0)
    }

    fn address(&self, at: u64) -> u64 {
        u64::from(self.word(at)) | u64::from(self.word(at + 4)) << 32
    }

    fn post(&mut self, mut event: [u32; 4]) {
        event[3] = event[3] & !1 | u32::from(self.cycle);
        let at = EVENT_RING.0 / 4 + 4 * self.place;
        self.memory[at..at + 4].copy_from_slice(&event);
        self.place += 1;
        if self.place == EVENT_TRBS {
            self.place = 0;
            self.cycle = !self.cycle;
        }
    }

    fn port_event(&mut self, port: u8) {
        self.post([u32::from(port) << 24, 0, 1 << 24, 34 << 10]);
    }

    fn portsc(port: u8) -> usize {
        PORTSC + 16 * (usize::from(port) - 1)
    }

    fn plug(&mut self, port: u8, device: Option<usize>) {
        self.devices[usize::from(port)] = device;
        let at = Self::portsc(port);
        // Power, the link, and the change of the connection.
        let value = match device {
            // USB 3 ports, from 5, enable themselves.
            Some(_) if port >= 5 => 1 << 9 | 1 | 2 | 4 << 10 | 1 << 17,
            Some(_) => 1 << 9 | 1 | 7 << 5 | 1 << 17,
            None => 1 << 9 | 5 << 5 | 1 << 17,
        };
        self.registers.insert(at, value);
        self.port_event(port);
    }

    /// The TRB at a dequeue position, if it has been given.
    fn trb(&self, at: u64, cycle: bool) -> Option<(u64, [u32; 4], bool)> {
        let read = |at: u64| [0, 4, 8, 12].map(|k| self.word(at + k));
        let mut at = at;
        let mut cycle = cycle;
        let mut words = read(at);
        if (words[3] & 1 != 0) != cycle {
            return None;
        }
        if words[3] >> 10 & 63 == 6 {
            if words[3] & 2 != 0 {
                cycle = !cycle;
            }
            at = u64::from(words[0]) | u64::from(words[1]) << 32;
            words = read(at);
            if (words[3] & 1 != 0) != cycle {
                return None;
            }
        }
        Some((at, words, cycle))
    }

    /// A completion code for a command that would succeed: mostly it does.
    fn verdict(&mut self) -> u8 {
        if self.honest {
            return 1;
        }
        match self.input.byte() {
            0..=230 => 1,
            231..=240 => 4,
            241..=246 => 5,
            247..=250 => 7,
            // No answer.
            _ => 0,
        }
    }

    fn commands(&mut self) {
        for _ in 0..64 {
            let Some((at, words, cycle)) = self.trb(self.command.0, self.command.1) else {
                return;
            };
            let code = self.verdict();
            if code == 0 {
                return;
            }
            self.command = (at + 16, cycle);
            let kind = words[3] >> 10 & 63;
            let mut slot = (words[3] >> 24) as u8;
            let dci = (words[3] >> 16 & 31) as u8;
            let parameter = u64::from(words[0]) | u64::from(words[1]) << 32;
            let answer = match kind {
                9 if code == 1 => {
                    slot = (1..=32).find(|s| !self.slots.contains(s)).unwrap_or(0);
                    self.slots.insert(slot);
                    1
                }
                10 if code == 1 => {
                    self.slots.remove(&slot);
                    self.endpoints.retain(|&(s, _), _| s != slot);
                    1
                }
                11 if code == 1 => {
                    self.slot_ports
                        .insert(slot, (self.word(parameter + 32 + 4) >> 16) as u8);
                    self.context(slot, parameter, 1);
                    1
                }
                12 if code == 1 => {
                    let drop = self.word(parameter);
                    let add = self.word(parameter + 4);
                    for dci in 2..32u8 {
                        if drop & 1 << dci != 0 {
                            self.endpoints.remove(&(slot, dci));
                        }
                        if add & 1 << dci != 0 {
                            self.context(slot, parameter, dci);
                        }
                    }
                    1
                }
                14 | 15 | 16 => {
                    let Some(mut ep) = self.endpoints.get(&(slot, dci)).copied() else {
                        self.post_command(at, 12, slot);
                        continue;
                    };
                    let fits = match kind {
                        14 => ep.halted,
                        15 => !ep.halted && ep.running,
                        _ => !ep.halted && !ep.running,
                    };
                    if !fits {
                        19
                    } else {
                        if code == 1 {
                            match kind {
                                14 => ep.halted = false,
                                15 => ep.running = false,
                                _ => {
                                    ep.dequeue = parameter & !15;
                                    ep.cycle = parameter & 1 != 0;
                                }
                            }
                            self.endpoints.insert((slot, dci), ep);
                        }
                        code
                    }
                }
                _ => code,
            };
            self.post_command(at, answer, slot);
        }
    }

    fn post_command(&mut self, at: u64, code: u8, slot: u8) {
        self.post([
            at as u32,
            0,
            u32::from(code) << 24,
            33 << 10 | u32::from(slot) << 24,
        ]);
    }

    /// The output contexts say what the endpoints are.
    fn publish(&mut self) {
        let base = u64::from(self.registers.get(&0x70).copied().unwrap_or(0));
        for slot in 1..=32u8 {
            let output = self.address(base + 8 * u64::from(slot));
            if !self.slots.contains(&slot) || output == 0 {
                continue;
            }
            for dci in 1..32u8 {
                let state = match self.endpoints.get(&(slot, dci)) {
                    None => 0,
                    Some(ep) if ep.halted => 2,
                    Some(ep) if ep.running => 1,
                    Some(_) => 3,
                };
                let at = (output + 32 * u64::from(dci)).wrapping_sub(MEMORY) / 4;
                if let Some(word) = self.memory.get_mut(at as usize) {
                    *word = state;
                }
            }
        }
    }

    /// Takes note of the regions that the ring at `at` names.
    fn exempt_ring(&mut self, at: u64) {
        let page = at & !0xfff;
        for k in 0..256 {
            let buffer = u64::from(self.word(page + 16 * k));
            if buffer >= REGIONS {
                let base = buffer - (buffer - REGIONS) % u64::from(REGION);
                self.exempt.insert(base);
            }
        }
    }

    fn context(&mut self, slot: u8, input: u64, dci: u8) {
        let at = input + 32 * (u64::from(dci) + 1);
        let low = self.word(at + 8);
        self.endpoints.insert(
            (slot, dci),
            Endpoint {
                dequeue: u64::from(low & !15),
                cycle: low & 1 != 0,
                running: true,
                halted: false,
            },
        );
    }

    fn answer(&mut self, slot: u8, setup: [u8; 8]) -> Vec<u8> {
        let port = self.slot_ports.get(&slot).copied().unwrap_or(0);
        let Some(Some(which)) = self.devices.get(usize::from(port)).copied() else {
            return Vec::new();
        };
        let mut bytes = match (setup[0], setup[1], setup[3]) {
            (0x80, 6, 1) => hex(DEVICES[which].0),
            (0x80, 6, 2) => hex(DEVICES[which].1),
            _ => vec![0; 8],
        };
        // Now and then other bytes.
        while !self.honest && self.input.byte() > 240 && !bytes.is_empty() {
            let at = usize::from(self.input.byte()) % bytes.len();
            bytes[at] = self.input.byte();
        }
        bytes
    }

    fn event(&mut self, slot: u8, dci: u8, at: u64, code: u8, residual: u32) {
        self.post([
            at as u32,
            0,
            u32::from(code) << 24 | residual & 0xff_ffff,
            32 << 10 | u32::from(slot) << 24 | u32::from(dci) << 16,
        ]);
    }

    /// Runs what is on an endpoint's ring, as far as the input lets it.
    fn transfers(&mut self, slot: u8, dci: u8) {
        for _ in 0..40 {
            let Some(mut ep) = self.endpoints.get(&(slot, dci)).copied() else {
                return;
            };
            if ep.halted {
                return;
            }
            ep.running = true;
            self.endpoints.insert((slot, dci), ep);
            let choice = if self.honest { 0 } else { self.input.byte() };
            // It waits for the device.
            if choice > 225 {
                return;
            }
            let mut td = Vec::new();
            let mut setup = None;
            loop {
                let Some((at, words, cycle)) = self.trb(ep.dequeue, ep.cycle) else {
                    return;
                };
                ep.dequeue = at + 16;
                ep.cycle = cycle;
                let kind = words[3] >> 10 & 63;
                if kind == 2 {
                    let low = words[0].to_le_bytes();
                    let high = words[1].to_le_bytes();
                    setup = Some([
                        low[0], low[1], low[2], low[3], high[0], high[1], high[2], high[3],
                    ]);
                }
                td.push((at, words));
                let done = if dci == 1 {
                    kind == 4
                } else {
                    words[3] & 1 << 4 == 0
                };
                if done || td.len() > 4 {
                    break;
                }
            }
            if choice > 205 {
                let code = [2, 3, 4, 6, 36, 200][usize::from(choice) % 6];
                ep.halted = true;
                let at = td[0].0;
                // The dequeue position stays.
                if let Some(old) = self.endpoints.get_mut(&(slot, dci)) {
                    old.halted = true;
                }
                let residual = u32::from(self.input.byte());
                self.event(slot, dci, at, code, residual);
                return;
            }
            let mut bytes = setup.map_or(vec![0; 64], |s| self.answer(slot, s));
            for &(at, words) in &td {
                let kind = words[3] >> 10 & 63;
                let length = words[2] & 0x1ffff;
                let buffer = u64::from(words[0]);
                if kind == 1 || kind == 3 {
                    let n = bytes.len().min(length as usize);
                    for (k, &byte) in bytes[..n].iter().enumerate() {
                        let a = buffer + k as u64;
                        let index = (a.wrapping_sub(MEMORY) / 4) as usize;
                        if let Some(word) = self.memory.get_mut(index) {
                            let shift = 8 * (a & 3);
                            *word = *word & !(0xff << shift) | u32::from(byte) << shift;
                        }
                    }
                    bytes.drain(..n);
                    if n < length as usize && words[3] & 4 != 0 {
                        self.event(slot, dci, at, 13, length - n as u32);
                    }
                }
                if words[3] & 1 << 5 != 0 {
                    self.event(slot, dci, at, 1, 0);
                }
            }
            self.endpoints.insert((slot, dci), ep);
        }
    }

    /// Whether some live transfer could still write between `base` and
    /// `base + bytes`.
    fn can_write(&self, base: u64, bytes: u64) -> bool {
        self.endpoints.values().any(|ep| {
            if ep.halted || !ep.running {
                return false;
            }
            let (mut at, mut cycle) = (ep.dequeue, ep.cycle);
            for _ in 0..256 {
                let Some((here, words, next)) = self.trb(at, cycle) else {
                    return false;
                };
                let kind = words[3] >> 10 & 63;
                let buffer = u64::from(words[0]);
                if (kind == 1 || kind == 3) && buffer >= base && buffer < base + bytes {
                    return true;
                }
                (at, cycle) = (here + 16, next);
            }
            false
        })
    }
}

impl Hw for Machine<'_> {
    fn read32(&mut self, offset: usize) -> u32 {
        assert!(offset < BAR && offset % 4 == 0);
        self.now += 1_000;
        match offset {
            // CRR.
            0x58 => u32::from(self.running) << 3,
            0x5c => 0,
            _ => self.registers.get(&offset).copied().unwrap_or(0),
        }
    }

    fn write32(&mut self, offset: usize, value: u32) {
        assert!(offset < BAR && offset % 4 == 0);
        match offset {
            0x40 => {
                self.running &= value & 1 != 0;
                self.registers.insert(0x44, u32::from(value & 1 == 0));
                self.registers.insert(offset, value & !2);
            }
            // Status: write 1 to clear.
            0x44 => {}
            // Stop or abort: what is on the ring next is aborted. Now and
            // then without saying so, or the ring does not stop at all.
            0x58 if value & 6 != 0 => {
                let how = if self.honest { 0 } else { self.input.byte() };
                if how > 250 {
                    return;
                }
                self.running = false;
                if let Some((at, words, cycle)) = self.trb(self.command.0, self.command.1) {
                    self.command = (at + 16, cycle);
                    if how < 200 {
                        self.post_command(at, 25, (words[3] >> 24) as u8);
                    }
                }
                self.post_command(self.command.0, 24, 0);
            }
            0x58 => {
                self.registers.insert(offset, 0);
                self.command = (u64::from(value & !63), value & 1 != 0);
            }
            0x5c => {}
            0x1800 => {
                self.running = true;
                self.commands();
                self.publish();
            }
            0x1804..=0x1880 => {
                let slot = ((offset - 0x1800) / 4) as u8;
                self.transfers(slot, value as u8);
                self.publish();
            }
            _ if (PORTSC..PORTSC + 8 * 16).contains(&offset) && offset % 16 == 0 => {
                let port = ((offset - PORTSC) / 16 + 1) as u8;
                let old = self.registers.get(&offset).copied().unwrap_or(0);
                let mut new = old & !(value & 0x00fe_0000);
                if value & 1 << 4 != 0 && self.devices[usize::from(port)].is_some() {
                    // A reset ends at once: enabled, at high speed.
                    new |= 2 | 1 << 21 | 3 << 10;
                    self.registers.insert(offset, new);
                    self.port_event(port);
                    return;
                }
                if value & 2 != 0 {
                    new &= !2;
                }
                self.registers.insert(offset, new);
            }
            _ => {
                self.registers.insert(offset, value);
            }
        }
    }

    fn write64(&mut self, offset: usize, value: u64) {
        self.write32(offset, value as u32);
        self.write32(offset + 4, (value >> 32) as u32);
    }

    fn write8(&mut self, _: usize, _: u8) {}

    fn load(&mut self, at: usize) -> u32 {
        assert!(at < BUS_MEMORY_BYTES && at % 4 == 0);
        self.memory[at / 4]
    }

    fn store(&mut self, at: usize, value: u32) {
        assert!(at < BUS_MEMORY_BYTES && at % 4 == 0);
        self.memory[at / 4] = value;
    }

    fn scratchpad(&mut self, _: u16) -> u64 {
        0x20_0000
    }

    fn release(&mut self) {}
    fn acquire(&mut self) {}

    fn now(&mut self) -> u64 {
        self.now
    }

    fn idle(&mut self, deadline: u64, _: u32) {
        self.now = deadline.min(self.now + 5_000_000);
    }
}

#[derive(Default)]
struct Seen {
    /// Requests not yet answered: what they asked, and whether they have a
    /// time limit.
    open: HashMap<(u64, u64), (u32, bool)>,
    /// Sessions that were closed and have not ended.
    closed: HashSet<u64>,
    gone: HashSet<u64>,
    regions: HashSet<u64>,
    sessions: Vec<(SessionId, u64)>,
    released: Vec<u64>,
}

impl Seen {
    fn number(&self, session: SessionId) -> u64 {
        self.sessions
            .iter()
            .find(|s| s.0 == session)
            .expect("a session of ours")
            .1
    }

    fn event(&mut self, event: BusEvent) {
        match event {
            BusEvent::Done {
                session,
                tag,
                bytes,
                ..
            } => {
                let key = (self.number(session), tag);
                let (asked, _) = self.open.remove(&key).expect("answered twice");
                assert!(bytes <= asked, "{bytes} of {asked}");
            }
            BusEvent::SessionGone(session) => {
                let number = self.number(session);
                self.closed.remove(&number);
                self.gone.insert(number);
            }
            BusEvent::Released(region) => {
                assert!(self.regions.remove(&region.base()), "released twice");
                self.released.push(region.base());
            }
            _ => {}
        }
    }
}

pub fn run(data: &[u8]) {
    let mut machine = Machine::new(data);
    let hw = &mut machine;
    let Ok(caps) = probe(hw, BAR) else { return };
    let Ok(halted) = halt(hw, &caps) else { return };
    let Ok(done) = reset(hw, &caps, halted) else {
        return;
    };
    (hw.place, hw.cycle) = (0, true);
    let Ok(controller) = start(hw, &caps, done, MEMORY, 32) else {
        return;
    };
    let mut store = Box::new(Store::new());
    let named = Named {
        keyboard: PortPath::root(2),
        net: PortPath::root(3),
        mouse: PortPath::root(4),
    };
    let Ok(mut bus) = Bus::new(controller, &mut store, named) else {
        return;
    };
    let mut seen = Seen::default();
    let mut tag = 0;
    let mut next_region = 0u64;
    let mut ids: Vec<DeviceId> = Vec::new();
    let mut steps = 0;
    // So that most inputs get as far as sessions: devices are plugged and run
    // in first, for as long as the input says.
    for port in [2, 3, 5] {
        let device = hw.input.byte() % 4;
        let device = usize::from(if port == 2 { device / 3 } else { device });
        hw.plug(
            port,
            (device < 3).then_some(if port == 2 { 1 } else { device }),
        );
    }
    let run_in = hw.input.byte();
    for _ in 0..run_in {
        let mut events = Vec::new();
        let _ = bus.poll(hw, |event| events.push(event));
        for event in events {
            if let BusEvent::Added(id) = event {
                ids.push(id);
                let base = REGIONS + next_region % 16 * u64::from(REGION);
                next_region += 1;
                let region = Region::new(base, REGION).expect("low");
                if let Ok(session) = bus.open(id, 0, region) {
                    seen.regions.insert(base);
                    seen.sessions.push((session, seen.sessions.len() as u64));
                }
            }
        }
        if let Some(at) = bus.next_deadline() {
            hw.now = hw.now.max(at);
        }
        hw.now += 1_000_000;
    }
    while !hw.input.0.is_empty() && bus.controller().dead().is_none() && steps < 3000 {
        steps += 1;
        match hw.input.byte() % 16 {
            0 => {
                let port = 1 + hw.input.byte() % 8;
                let device = hw.input.byte() % 4;
                hw.plug(port, (device < 3).then_some(usize::from(device)));
            }
            1 => {
                if let Some(&id) = ids.get(usize::from(hw.input.byte()) % ids.len().max(1)) {
                    let base = REGIONS + next_region % 16 * u64::from(REGION);
                    next_region += 1;
                    let interface = hw.input.byte() % 3;
                    if !seen.regions.contains(&base) {
                        let region = Region::new(base, REGION).expect("low");
                        if let Ok(session) = bus.open(id, interface / 2, region) {
                            hw.exempt.remove(&base);
                            seen.regions.insert(base);
                            seen.sessions.push((session, seen.sessions.len() as u64));
                        }
                    }
                }
            }
            2..=4 => {
                let count = seen.sessions.len().max(1);
                let back = usize::from(hw.input.byte() % 4) % count;
                let Some(&(session, number)) = seen.sessions.iter().rev().nth(back) else {
                    continue;
                };
                let endpoint = [0x81, 0x02, 0x82, 0x01, 0][usize::from(hw.input.byte() % 5)];
                let offset = u32::from(hw.input.byte()) * 0x1f0;
                let length = u32::from(hw.input.byte()) * 0x107;
                let request = match hw.input.byte() % 6 {
                    0 => Request::In {
                        endpoint,
                        offset,
                        length,
                        limit_ns: (hw.input.byte() & 1 != 0).then_some(50_000_000),
                    },
                    1 => Request::Out {
                        endpoint,
                        offset,
                        length,
                        limit_ns: 50_000_000,
                    },
                    2 => Request::Clear { endpoint },
                    3 => Request::Cancel { endpoint },
                    _ => {
                        let setup = match hw.input.byte() % 5 {
                            0 => Setup::get_descriptor(1, 0, 0, 18),
                            1 => Setup::set_interface(1, hw.input.byte() % 3),
                            2 => Setup::get_max_lun(0),
                            3 => Setup::bulk_only_reset(0),
                            _ => {
                                let mut bytes = [0; 8];
                                bytes.fill_with(|| hw.input.byte());
                                Setup::from_bytes(bytes)
                            }
                        };
                        Request::Control { setup, offset }
                    }
                };
                let asked = match request {
                    Request::In { length, .. } | Request::Out { length, .. } => length,
                    Request::Control { setup, .. } => u32::from(setup.length),
                    _ => 0,
                };
                tag += 1;
                if bus.submit(hw, session, tag, request).is_ok() {
                    let limited = !matches!(request, Request::In { limit_ns: None, .. });
                    seen.open.insert((number, tag), (asked, limited));
                }
            }
            5 => {
                let back = usize::from(hw.input.byte() % 4) % seen.sessions.len().max(1);
                if let Some(&(session, number)) = seen.sessions.iter().rev().nth(back) {
                    // One that has ended already stays ended.
                    if !seen.gone.contains(&number) {
                        seen.closed.insert(number);
                    }
                    bus.close(session);
                }
            }
            6 => {
                if let Some(&id) = ids.get(usize::from(hw.input.byte()) % ids.len().max(1)) {
                    bus.reset_device(id);
                }
                bus.allow_port(hw.input.byte());
            }
            7 => hw.now += u64::from(hw.input.byte()) * 50_000_000,
            8 => {
                if let Some(at) = bus.next_deadline() {
                    hw.now = hw.now.max(at);
                }
            }
            9 => {
                // The device answers what it kept waiting for.
                let waiting: Vec<_> = hw.endpoints.keys().copied().collect();
                if !waiting.is_empty() {
                    let (slot, dci) = waiting[usize::from(hw.input.byte()) % waiting.len()];
                    if hw.endpoints[&(slot, dci)].running {
                        hw.transfers(slot, dci);
                    }
                }
            }
            10 if hw.input.byte() > 200 => {
                // An event out of nothing.
                let status = hw.input.word();
                let live: Vec<_> = hw
                    .endpoints
                    .iter()
                    .map(|(&k, ep)| (k, ep.dequeue))
                    .collect();
                let pick = usize::from(hw.input.byte());
                if hw.input.byte() & 1 != 0 && !live.is_empty() {
                    // Of a transfer that is there.
                    let ((slot, dci), at) = live[pick % live.len()];
                    hw.exempt_ring(at);
                    let kind = 32 << 10 | u32::from(slot) << 24 | u32::from(dci) << 16;
                    hw.post([at as u32, 0, status, kind]);
                } else {
                    // Of nothing: no ring and no command is up there.
                    let words = [
                        hw.input.word() | 1 << 31,
                        0,
                        status,
                        u32::from(32 + hw.input.byte() % 2) << 10
                            | u32::from(hw.input.byte() % 8) << 24
                            | u32::from(hw.input.byte() % 32) << 16,
                    ];
                    hw.post(words);
                }
            }
            _ => {
                let mut events = Vec::new();
                let _ = bus.poll(hw, |event| events.push(event));
                for event in events {
                    match event {
                        BusEvent::Added(id) => ids.push(id),
                        BusEvent::Removed(id) => ids.retain(|&have| have != id),
                        event => seen.event(event),
                    }
                }
                for base in seen.released.drain(..) {
                    assert!(
                        hw.exempt.contains(&base) || !hw.can_write(base, u64::from(REGION)),
                        "a region came back while it could be written"
                    );
                }
            }
        }
    }
    // The controller behaves and time goes on.
    hw.honest = true;
    let until = hw.now + 120_000_000_000;
    while hw.now < until
        && bus.controller().dead().is_none()
        && (!seen.closed.is_empty() || seen.open.values().any(|r| r.1))
    {
        let mut events = Vec::new();
        let _ = bus.poll(hw, |event| events.push(event));
        for event in events {
            seen.event(event);
        }
        let next = bus.next_deadline().unwrap_or(until);
        hw.now = next.clamp(hw.now + 1_000_000, hw.now + 500_000_000);
    }
    if bus.controller().dead().is_none() {
        let waiting = seen.open.values().filter(|r| r.1).count();
        assert_eq!(waiting, 0, "a request that was to end has not");
        assert!(seen.closed.is_empty(), "a closed session has not ended");
    }
    let mut events = Vec::new();
    let stopped = bus.abandon(|event| events.push(event));
    for event in events.drain(..) {
        seen.event(event);
    }
    assert!(seen.open.is_empty(), "a request without an answer");
    // What `abandon` keeps comes back after a halt.
    hw.registers.insert(0x44, 1);
    if let Ok(halted) = halt(hw, &caps) {
        stopped.release(&halted, |event| seen.event(event));
        assert!(seen.regions.is_empty(), "a region that did not come back");
    }
}
