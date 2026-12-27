//! The fake's device slots, transfer rings and USB devices. It refuses what a
//! controller refuses: a context that is wrong, a command in the wrong state,
//! a doorbell for an endpoint that is not configured.

extern crate std;

use std::boxed::Box;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::format;
use std::vec::Vec;

use super::{Fake, PORTS};
use crate::regs::HCC_CSZ;
use crate::regs::HCCPARAMS1;
use crate::ring::trb;

/// A device plugged into the fake.
#[derive(Clone, Default)]
pub struct Device {
    pub speed_id: u32,
    pub descriptor: Vec<u8>,
    pub configs: Vec<Vec<u8>>,
    pub addressed: bool,
    pub configuration: u8,
    pub alternate: BTreeMap<u8, u8>,
    /// Endpoints that are halted on the device's side.
    pub halted: BTreeSet<u8>,
    /// What an IN endpoint will send, one transfer each.
    pub inbox: BTreeMap<u8, VecDeque<Vec<u8>>>,
    /// What came OUT.
    pub outbox: BTreeMap<u8, Vec<u8>>,
    /// The length of each transfer to an OUT endpoint, those of no bytes too.
    pub sent: BTreeMap<u8, Vec<usize>>,
    /// Every setup packet.
    pub log: Vec<[u8; 8]>,
    /// `(bmRequestType, bRequest)` that is stalled, or never answered.
    pub stall: BTreeSet<(u8, u8)>,
    pub silent: BTreeSet<(u8, u8)>,
    /// The next transfer of an endpoint ends with this completion code.
    pub inject: BTreeMap<u8, u8>,
    /// Transaction errors that Address Device answers first.
    pub address_errors: u32,
    /// How long each control transfer takes to be answered.
    pub slow: u64,
    pub since: Option<u64>,
    /// It is a hub.
    pub hub: Option<Box<Hub>>,
    /// Reset and not addressed since.
    pub fresh: bool,
}

/// A port of a fake hub.
#[derive(Clone, Default)]
pub struct HubPort {
    pub device: Option<Device>,
    pub status: u16,
    pub change: u16,
}

#[derive(Clone, Default)]
pub struct Hub {
    pub super_speed: bool,
    pub ports: Vec<HubPort>,
    /// The number of ports its descriptor says, if not that of `ports`.
    pub said: Option<u8>,
    /// Sent for the hub descriptor instead.
    pub descriptor: Option<Vec<u8>>,
    /// `CLEAR_FEATURE` of a change does nothing.
    pub never_clears: bool,
    /// The status endpoint always reports port 1.
    pub restless: bool,
    /// A port reset does not end.
    pub reset_never_ends: bool,
    /// A USB 3 port reset leaves the link inactive.
    pub inactive_on_reset: bool,
    /// A warm reset only begins: the test ends it.
    pub warm_waits: bool,
    pub depth: Option<u8>,
    /// `(wValue, wIndex)` of every `CLEAR_TT_BUFFER`.
    pub tt_cleared: Vec<(u16, u16)>,
    /// The hub's own status and change.
    pub status: u16,
    pub change: u16,
}

/// A slot's device is given this and the slot's number as its address.
pub const ADDRESSES: u32 = 40;

const CONNECTED: u16 = 1;
const ENABLED: u16 = 1 << 1;
const OVER_CURRENT: u16 = 1 << 3;
const RESETTING: u16 = 1 << 4;
/// The port power bit: bit 8 of a USB 2 hub's port, bit 9 of a USB 3 one's,
/// where bits 5 to 8 are the link's state.
const fn power(super_speed: bool) -> u16 {
    if super_speed { 1 << 9 } else { 1 << 8 }
}

impl Hub {
    pub fn new(ports: u8, super_speed: bool) -> Hub {
        Hub {
            super_speed,
            ports: (0..ports).map(|_| HubPort::default()).collect(),
            ..Hub::default()
        }
    }

    fn port(&mut self, number: u16) -> Option<&mut HubPort> {
        self.ports.get_mut(usize::from(number).checked_sub(1)?)
    }

    /// What a port shows once it has power and something is in it.
    fn look(super_speed: bool, port: &mut HubPort) {
        if port.status & power(super_speed) == 0 || port.status & CONNECTED != 0 {
            return;
        }
        let Some(device) = &mut port.device else {
            return;
        };
        port.status |= CONNECTED;
        port.change |= 1;
        if super_speed {
            // A USB 3 link trains by itself.
            port.status |= ENABLED;
            device.reset();
            device.fresh = true;
        }
    }

    pub fn attach(&mut self, number: u8, device: Device) {
        let super_speed = self.super_speed;
        let port = self.port(number.into()).unwrap();
        port.device = Some(device);
        Self::look(super_speed, port);
    }

    pub fn pull(&mut self, number: u8) {
        let power = power(self.super_speed);
        let port = self.port(number.into()).unwrap();
        port.device = None;
        if port.status & CONNECTED != 0 {
            port.change |= 1;
        }
        port.status &= power;
    }

    pub fn over_current(&mut self, number: u8, on: bool) {
        let super_speed = self.super_speed;
        let port = self.port(number.into()).unwrap();
        if on {
            port.status = OVER_CURRENT;
        } else {
            port.status &= !OVER_CURRENT;
        }
        port.change |= 1 << 3;
        Self::look(super_speed, port);
    }

    /// The hub was reset or lost its power.
    fn reset(&mut self) {
        for port in &mut self.ports {
            port.status = 0;
            port.change = 0;
        }
        (self.depth, self.status, self.change) = (None, 0, 0);
    }

    fn report(&self) -> Option<Vec<u8>> {
        let mut map = u16::from(self.change != 0);
        for (n, port) in self.ports.iter().enumerate() {
            if port.change != 0 && n < 15 {
                map |= 2 << n;
            }
        }
        if self.restless {
            map |= 2;
        }
        let bytes = (self.ports.len() + 8) / 8;
        (map != 0).then(|| map.to_le_bytes()[..bytes.min(2)].to_vec())
    }

    fn request(&mut self, kind: u8, request: u8, value: u16, index: u16) -> Option<Answer> {
        let super_speed = self.super_speed;
        let words = |status: u16, change: u16| {
            let ([a, b], [c, d]) = (status.to_le_bytes(), change.to_le_bytes());
            Answer::Data(std::vec![a, b, c, d])
        };
        Some(match (kind, request) {
            (0x23, 8) => {
                self.tt_cleared.push((value, index));
                Answer::Ack
            }
            (0xa0, 6) => {
                if let Some(bytes) = &self.descriptor {
                    return Some(Answer::Data(bytes.clone()));
                }
                let ports = self.said.unwrap_or(self.ports.len() as u8);
                let kind = if super_speed { 0x2a } else { 0x29 };
                if value >> 8 != kind {
                    return Some(Answer::Stall);
                }
                // As QEMU's: one byte of the power mask.
                Answer::Data(std::vec![9, kind as u8, ports, 0, 0, 1, 0, 0, 0xff])
            }
            (0xa0, 0) => words(self.status, self.change),
            (0x20, 1) => {
                self.change &= !(1 << value);
                Answer::Ack
            }
            (0x20, 12) => {
                self.depth = Some(value as u8);
                Answer::Ack
            }
            (0xa3, 0) => match self.port(index) {
                Some(port) => words(port.status, port.change),
                None => Answer::Stall,
            },
            (0x23, 3) => {
                let never = self.reset_never_ends;
                let (fails, waits) = (self.inactive_on_reset, self.warm_waits);
                let Some(port) = self.port(index) else {
                    return Some(Answer::Stall);
                };
                match value {
                    8 => {
                        port.status |= power(super_speed);
                        Self::look(super_speed, port);
                    }
                    28 if waits => port.status |= RESETTING,
                    // A warm reset: the only way out of an inactive link.
                    28 if super_speed && port.status & CONNECTED != 0 => {
                        port.status = port.status & !(0xf << 5) | ENABLED;
                        port.change |= 1 << 5;
                        if let Some(device) = &mut port.device {
                            device.reset();
                            device.fresh = true;
                        }
                    }
                    4 if fails && port.status & CONNECTED != 0 => {
                        port.status = port.status & !(0xf << 5) & !ENABLED | 6 << 5;
                        port.change |= 1 << 6;
                    }
                    4 if port.status & CONNECTED != 0 => {
                        if never {
                            port.status |= RESETTING;
                        } else if let Some(device) = &mut port.device {
                            device.reset();
                            device.fresh = true;
                            port.status |= ENABLED;
                            if !super_speed {
                                port.status &= !(3 << 9);
                                port.status |= match device.speed_id {
                                    2 => 1 << 9,
                                    3 => 1 << 10,
                                    _ => 0,
                                };
                            }
                            port.change |= 1 << 4;
                        }
                    }
                    _ => {}
                }
                Answer::Ack
            }
            (0x23, 1) => {
                let never = self.never_clears;
                let Some(port) = self.port(index) else {
                    return Some(Answer::Stall);
                };
                match value {
                    1 => port.status &= !ENABLED,
                    16..=26 if !never => port.change &= !(1 << (value - if value >= 25 { 19 } else { 16 })),
                    29 if !never => port.change &= !(1 << 5),
                    _ => {}
                }
                Answer::Ack
            }
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Running,
    Halted,
    Stopped,
    /// After a TRB it cannot run: neither Reset nor Stop Endpoint is for it.
    Error,
}

#[derive(Clone, Copy, Debug)]
pub struct Endpoint {
    pub state: State,
    pub dequeue: u64,
    pub cycle: bool,
    pub kind: u32,
    pub packet: u16,
}

#[derive(Clone, Default)]
pub struct Slot {
    /// 0: not addressed.
    pub port: u8,
    pub route: u32,
    /// Its slot context says that it is a hub.
    pub hub: bool,
    /// Its device has left.
    pub detached: bool,
    pub endpoints: BTreeMap<u8, Endpoint>,
}

#[derive(Clone, Copy)]
struct Trb {
    at: u64,
    parameter: u64,
    status: u32,
    control: u32,
}

impl Trb {
    fn kind(self) -> u32 {
        self.control >> trb::TYPE_SHIFT & 63
    }
    fn length(self) -> u32 {
        self.status & 0x1ffff
    }
}

const CHAIN: u32 = 1 << 4;
const ISP: u32 = 1 << 2;
const IOC: u32 = 1 << 5;
const IDT: u32 = 1 << 6;
const DIR_IN: u32 = 1 << 16;

enum Answer {
    Data(Vec<u8>),
    Ack,
    Stall,
    Silent,
}

impl Device {
    /// What a port reset does to it.
    pub fn reset(&mut self) {
        self.addressed = false;
        self.configuration = 0;
        self.alternate.clear();
        self.halted.clear();
        if let Some(hub) = &mut self.hub {
            hub.reset();
        }
    }

    fn packet0(&self) -> u16 {
        match self.speed_id {
            4 => 1 << self.descriptor[7],
            _ => u16::from(self.descriptor[7]),
        }
    }

    /// `(address, attributes, packet size)` of every endpoint of every setting.
    fn endpoints(&self) -> Vec<(u8, u8, u16)> {
        let mut out = Vec::new();
        for config in &self.configs {
            let mut at = 0;
            while at + 2 <= config.len() && config[at] >= 2 {
                if config[at + 1] == 5 && at + 7 <= config.len() {
                    let packet = u16::from_le_bytes([config[at + 4], config[at + 5]]) & 0x7ff;
                    out.push((config[at + 2], config[at + 3] & 3, packet));
                }
                at += usize::from(config[at]);
            }
        }
        out
    }

    fn control(&mut self, setup: [u8; 8], out: &[u8]) -> Answer {
        self.log.push(setup);
        let [kind, request, v0, v1, i0, i1, _, _] = setup;
        if self.silent.contains(&(kind, request)) {
            return Answer::Silent;
        }
        if self.stall.contains(&(kind, request)) {
            return Answer::Stall;
        }
        let _ = out;
        if let Some(hub) = &mut self.hub
            && let Some(answer) = hub.request(kind, request, u16::from_le_bytes([v0, v1]), u16::from_le_bytes([i0, i1]))
        {
            return answer;
        }
        match (kind, request) {
            (0x80, 6) => match v1 {
                1 => Answer::Data(self.descriptor.clone()),
                2 => match self.configs.get(usize::from(v0)) {
                    Some(config) => Answer::Data(config.clone()),
                    None => Answer::Stall,
                },
                _ => Answer::Stall,
            },
            (0, 9) => {
                if v0 != 0 && !self.configs.iter().any(|c| c[5] == v0) {
                    return Answer::Stall;
                }
                self.configuration = v0;
                self.alternate.clear();
                self.halted.clear();
                Answer::Ack
            }
            (1, 11) => {
                self.alternate.insert(i0, v0);
                Answer::Ack
            }
            (2, 1) => {
                self.halted.remove(&i0);
                Answer::Ack
            }
            (0xa1, 0xfe) => Answer::Data(std::vec![0]),
            _ if kind & 0x80 != 0 => Answer::Data(std::vec![0; 2]),
            _ => Answer::Ack,
        }
    }
}

fn address_of(dci: u8) -> u8 {
    dci / 2 | (dci & 1) << 7
}

impl Fake {
    /// Puts a device into a port.
    pub fn attach(&mut self, port: u8, device: Device) {
        let speed = device.speed_id;
        self.devices[usize::from(port) - 1] = Some(device);
        self.plug(port, speed);
    }

    /// Pulls it: nothing of it is answered again.
    /// The device at `port` and the hubs' ports of `route` from there, if its
    /// way is there: every port on it powered and enabled.
    pub fn at(&mut self, port: u8, route: u32) -> Option<&mut Device> {
        let mut device = self.devices[usize::from(port).checked_sub(1)?].as_mut()?;
        let mut route = route;
        while route != 0 {
            let hub = device.hub.as_mut()?;
            device = hub.port((route & 15) as u16)?.device.as_mut()?;
            route >>= 4;
        }
        Some(device)
    }

    /// The hub at `port` and `route`.
    pub fn hub(&mut self, port: u8, route: u32) -> &mut Hub {
        self.at(port, route).unwrap().hub.as_mut().unwrap()
    }

    /// Pulls a device out of a hub's port: nothing of it or of what is behind
    /// it is answered again.
    pub fn pull_at(&mut self, port: u8, route: u32, number: u8) {
        let depth = (0..5).find(|d| route >> (4 * d) == 0).unwrap_or(5);
        let gone = route | u32::from(number) << (4 * depth);
        let mask = (1u32 << (4 * (depth + 1))) - 1;
        for slot in self.usb_slots.values_mut() {
            if slot.port == port && slot.route & mask == gone {
                slot.detached = true;
            }
        }
        self.hub(port, route).pull(number);
    }

    pub fn pull(&mut self, port: u8) {
        self.devices[usize::from(port) - 1] = None;
        for slot in self.usb_slots.values_mut() {
            if slot.port == port {
                slot.detached = true;
            }
        }
        self.unplug(port);
    }

    pub fn dev(&mut self, port: u8) -> &mut Device {
        self.devices[usize::from(port) - 1].as_mut().unwrap()
    }

    fn context_bytes(&self) -> u64 {
        if self.rom[&HCCPARAMS1] & HCC_CSZ != 0 {
            64
        } else {
            32
        }
    }

    fn dword(&self, address: u64) -> u32 {
        self.memory[self.word(address)]
    }

    fn put(&mut self, address: u64, value: u32) {
        let at = self.word(address);
        self.memory[at] = value;
    }

    /// The bytes of a data buffer. No TRB's buffer may cross a 64 KiB line.
    pub fn bytes(&self, address: u64, length: usize) -> Vec<u8> {
        (0..length as u64)
            .map(|k| {
                let a = address + k;
                (self.dword(a & !3) >> (8 * (a & 3))) as u8
            })
            .collect()
    }

    pub fn write_bytes(&mut self, address: u64, bytes: &[u8]) {
        for (k, &byte) in bytes.iter().enumerate() {
            let a = address + k as u64;
            let shift = 8 * (a & 3);
            let old = self.dword(a & !3);
            self.put(a & !3, old & !(0xff << shift) | u32::from(byte) << shift);
        }
    }

    fn check_buffer(&mut self, t: Trb) {
        let length = u64::from(t.length());
        if length > 0 && t.parameter >> 16 != (t.parameter + length - 1) >> 16 {
            self.wrong("a buffer across a 64 KiB line");
        }
    }

    /// Writes every endpoint's state into its output context (6.2.3).
    fn publish(&mut self) {
        let states: Vec<(u8, u8, u32)> = self
            .usb_slots
            .iter()
            .flat_map(|(&slot, s)| {
                (1..32).map(move |dci| {
                    let state = match s.endpoints.get(&dci).map(|e| e.state) {
                        None => 0,
                        Some(State::Running) => 1,
                        Some(State::Halted) => 2,
                        Some(State::Stopped) => 3,
                        Some(State::Error) => 4,
                    };
                    (slot, dci, state)
                })
            })
            .collect();
        for (slot, dci, mut state) in states {
            if self.lie == Some((slot, dci)) {
                state = 3;
            }
            let output = self.address(self.dcbaap + 8 * u64::from(slot));
            if output != 0 {
                self.put(output + u64::from(dci) * self.context_bytes(), state);
            }
        }
    }

    pub(super) fn slot_command(&mut self, kind: u32, parameter: u64, control: u32) -> u32 {
        self.lie = None;
        let code = self.run_slot_command(kind, parameter, control);
        self.publish();
        code
    }

    fn run_slot_command(&mut self, kind: u32, parameter: u64, control: u32) -> u32 {
        let slot = (control >> 24) as u8;
        let dci = (control >> 16 & 31) as u8;
        if !self.slots.contains(&slot) {
            return 11;
        }
        match kind {
            trb::ADDRESS_DEVICE => self.address_device(slot, parameter, control),
            trb::CONFIGURE_ENDPOINT => self.configure(slot, parameter),
            trb::EVALUATE_CONTEXT => self.evaluate(slot, parameter),
            trb::RESET_ENDPOINT | trb::STOP_ENDPOINT | trb::SET_TR_DEQUEUE => {
                let Some(mut ep) = self
                    .usb_slots
                    .get(&slot)
                    .and_then(|s| s.endpoints.get(&dci))
                    .copied()
                else {
                    return 12;
                };
                match kind {
                    trb::RESET_ENDPOINT if ep.state == State::Halted => ep.state = State::Stopped,
                    trb::STOP_ENDPOINT if ep.state == State::Running && self.stop_lies > 0 => {
                        self.stop_lies -= 1;
                        self.lie = Some((slot, dci));
                        return 19;
                    }
                    trb::STOP_ENDPOINT if ep.state == State::Running && self.stop_refused > 0 => {
                        self.stop_refused -= 1;
                        return 19;
                    }
                    trb::STOP_ENDPOINT if ep.state == State::Running => {
                        // A transfer under way is reported as stopped.
                        if let Some(t) = self.peek(ep.dequeue, ep.cycle) {
                            let residual = t.length();
                            let at = if t.kind() == trb::SETUP && !self.stop_at_setup {
                                self.peek(t.at + 16, ep.cycle).map_or(t, |d| d)
                            } else {
                                t
                            };
                            let left = if at.kind() == trb::STATUS {
                                0
                            } else if at.kind() == trb::SETUP {
                                8
                            } else if t.kind() == trb::SETUP {
                                at.length()
                            } else {
                                residual
                            };
                            self.transfer_event(slot, dci, at.at, 26, left);
                        }
                        ep.state = State::Stopped;
                    }
                    trb::SET_TR_DEQUEUE if matches!(ep.state, State::Stopped | State::Error) => {
                        // Stopped again, also from Error.
                        ep.state = State::Stopped;
                        ep.dequeue = parameter & !15;
                        ep.cycle = parameter & 1 != 0;
                    }
                    _ => return 19,
                }
                if let Some(s) = self.usb_slots.get_mut(&slot) {
                    s.endpoints.insert(dci, ep);
                }
                1
            }
            _ => 5,
        }
    }

    fn input_word(&self, input: u64, index: u64, word: u64) -> u32 {
        self.dword(input + index * self.context_bytes() + 4 * word)
    }

    fn new_endpoint(&mut self, input: u64, dci: u8) -> Endpoint {
        let at = u64::from(dci) + 1;
        let second = self.input_word(input, at, 1);
        let low = self.input_word(input, at, 2);
        let high = self.input_word(input, at, 3);
        if second >> 1 & 3 != 3 {
            self.wrong("an endpoint context without CErr 3");
        }
        let dequeue = u64::from(high) << 32 | u64::from(low & !15);
        let cycle = low & 1 != 0;
        if self.peek(dequeue, cycle).is_some() {
            self.wrong("a ring that is not new");
        }
        Endpoint {
            state: State::Running,
            dequeue,
            cycle,
            kind: second >> 3 & 7,
            packet: (second >> 16) as u16,
        }
    }

    fn address_device(&mut self, slot: u8, input: u64, control: u32) -> u32 {
        if control & 1 << 9 != 0 {
            self.wrong("block set address");
        }
        let output = self.address(self.dcbaap + 8 * u64::from(slot));
        if output == 0 {
            self.wrong("Address Device with no output context");
            return 5;
        }
        if (0..32 * self.context_bytes() / 4).any(|k| self.dword(output + 4 * k) != 0) {
            self.wrong("an output context that is not zero");
        }
        if self.input_word(input, 0, 0) != 0 || self.input_word(input, 0, 1) != 3 {
            self.wrong("Address Device flags");
            return 17;
        }
        let first = self.input_word(input, 1, 0);
        let port = (self.input_word(input, 1, 1) >> 16) as u8;
        let route = first & 0xfffff;
        if first >> 27 != 1 || first & 1 << 26 != 0 || port == 0 || usize::from(port) > PORTS {
            self.wrong("a bad slot context");
            return 17;
        }
        let n = usize::from(port) - 1;
        let enabled = self.ports[n].sc & crate::regs::PORT_PED != 0 && self.way(port, route);
        let Some(device) = self.at(port, route).map(|d| d.clone()).filter(|_| enabled) else {
            return 4;
        };
        if first >> 20 & 15 != device.speed_id {
            self.wrong("the slot context's speed");
        }
        if self
            .usb_slots
            .iter()
            .any(|(&other, s)| other != slot && s.port == port && s.route == route && !s.detached)
        {
            self.wrong("two slots for one device");
            return 5;
        }
        self.check_translator(input, port, route, device.speed_id);
        let ep0 = self.new_endpoint(input, 1);
        let start = match device.speed_id {
            3 => 64,
            4 => 512,
            _ => 8,
        };
        if ep0.kind != 4 || ep0.packet != start {
            self.wrong("a bad context for endpoint 0");
        }
        let fresh = if route == 0 {
            std::mem::take(&mut self.ports[n].fresh)
        } else {
            self.at(port, route).is_some_and(|d| std::mem::take(&mut d.fresh))
        };
        if !fresh {
            self.wrong("Address Device again without a port reset");
        }
        // USB 2.0 7.1.7.5.
        if route == 0 && !Self::usb3(port) && self.time < self.ports[n].enabled_at + 10_000_000 {
            self.wrong("Address Device within 10 ms of the reset");
        }
        // Another that would take the command too.
        if !Self::usb3(port) && self.others_at_default(port, route) {
            self.wrong("two devices at the default address");
        }
        let device = self.at(port, route).unwrap();
        if device.address_errors > 0 {
            device.address_errors -= 1;
            return 4;
        }
        if device.addressed {
            // It listens at its address, not at 0.
            return 4;
        }
        device.addressed = true;
        // The address the controller gives, in the output slot context.
        self.put(output + 12, ADDRESSES + u32::from(slot));
        let mut new = Slot {
            port,
            route,
            ..Slot::default()
        };
        new.endpoints.insert(1, ep0);
        self.usb_slots.insert(slot, new);
        1
    }

    /// Every hub port on the way is enabled.
    fn way(&mut self, port: u8, mut route: u32) -> bool {
        let Some(mut device) = self.devices[usize::from(port) - 1].as_ref() else {
            return false;
        };
        while route != 0 {
            let number = (route & 15) as usize;
            let next = device.hub.as_ref().and_then(|h| h.ports.get(number.wrapping_sub(1)));
            let Some(next) = next.filter(|p| p.status & ENABLED != 0) else {
                return false;
            };
            let Some(below) = next.device.as_ref() else {
                return false;
            };
            device = below;
            route >>= 4;
        }
        true
    }

    /// Some other device under a USB 2 port of the controller is enabled and
    /// has no address.
    fn others_at_default(&self, port: u8, route: u32) -> bool {
        fn any(device: &Device, here: (u8, u32, u32), target: (u8, u32)) -> bool {
            let (port, route, depth) = here;
            if !device.addressed && (port, route) != target {
                return true;
            }
            let Some(hub) = &device.hub else {
                return false;
            };
            hub.ports.iter().enumerate().any(|(n, p)| {
                p.status & ENABLED != 0
                    && p.device
                        .as_ref()
                        .is_some_and(|d| any(d, (port, route | (n as u32 + 1) << (4 * depth), depth + 1), target))
            })
        }
        (0..PORTS).any(|n| {
            !Self::usb3(n as u8 + 1)
                && self.ports[n].sc & crate::regs::PORT_PED != 0
                && self.devices[n].as_ref().is_some_and(|d| any(d, (n as u8 + 1, 0, 0), (port, route)))
        })
    }

    /// A slow device below a high-speed hub names that hub's slot and port
    /// (4.3.7); every hub above is one the controller was told of.
    fn check_translator(&mut self, input: u64, port: u8, route: u32, speed: u32) {
        let slow = matches!(speed, 1 | 2);
        let mut translator = 0;
        for depth in 0..5 {
            if route >> (4 * depth) == 0 {
                break;
            }
            let above = route & ((1u32 << (4 * depth)) - 1);
            let number = route >> (4 * depth) & 15;
            let high = self.at(port, above).is_some_and(|d| d.speed_id == 3);
            let found = self
                .usb_slots
                .iter()
                .find(|(_, s)| s.port == port && s.route == above && !s.detached)
                .map(|(&slot, s)| (slot, s.hub));
            let Some((slot, told)) = found else {
                return self.wrong("a device below a hub that has no slot");
            };
            if !told {
                self.wrong("a device below a hub the controller was not told of");
            }
            if slow && high {
                translator = u32::from(slot) | number << 8;
            }
        }
        if self.input_word(input, 1, 2) & 0xffff != translator {
            self.wrong("the transaction translator's slot and port");
        }
        if self.input_word(input, 1, 0) & 1 << 25 != 0 {
            self.wrong("multiple transaction translators");
        }
    }

    fn evaluate(&mut self, slot: u8, input: u64) -> u32 {
        if !self.usb_slots.contains_key(&slot) {
            return 19;
        }
        if self.input_word(input, 0, 0) != 0 || self.input_word(input, 0, 1) != 2 {
            self.wrong("Evaluate Context flags");
            return 17;
        }
        let packet = (self.input_word(input, 2, 1) >> 16) as u16;
        if let Some(s) = self.usb_slots.get_mut(&slot) {
            if let Some(ep) = s.endpoints.get_mut(&1) {
                ep.packet = packet;
            }
        }
        1
    }

    fn configure(&mut self, slot: u8, input: u64) -> u32 {
        let Some(mut new) = self.usb_slots.get(&slot).cloned() else {
            return 19;
        };
        let drop = self.input_word(input, 0, 0);
        let add = self.input_word(input, 0, 1);
        if drop & 3 != 0 || add & 3 != 1 {
            self.wrong("Configure Endpoint flags");
            return 17;
        }
        let device = self
            .at(new.port, new.route)
            .map(|d| d.clone())
            .filter(|_| !new.detached);
        if self.input_word(input, 1, 0) & 1 << 26 != 0 {
            let ports = self.input_word(input, 1, 1) >> 24;
            let said = device
                .as_ref()
                .and_then(|d| d.hub.as_ref())
                .map(|h| u32::from(h.said.unwrap_or(h.ports.len() as u8).min(15)));
            if said.is_some_and(|s| s != ports) {
                self.wrong("a hub with another number of ports");
            }
            new.hub = true;
        }
        if new.route != 0 {
            let speed = device.as_ref().map_or(0, |d| d.speed_id);
            self.check_translator(input, new.port, new.route, speed);
        }
        for dci in 2..32u8 {
            if drop & 1 << dci != 0 {
                match new.endpoints.remove(&dci) {
                    None => self.wrong("a drop of an endpoint that is not there"),
                    Some(ep) => {
                        if ep.state == State::Running {
                            self.wrong("a drop of an endpoint that runs");
                        }
                    }
                }
            }
            if add & 1 << dci != 0 {
                if new.endpoints.contains_key(&dci) {
                    self.wrong("an add of an enabled endpoint");
                }
                let ep = self.new_endpoint(input, dci);
                if let Some(device) = &device {
                    let address = address_of(dci);
                    let fits = device.endpoints().iter().any(|&(a, attributes, packet)| {
                        let kind = u32::from(attributes) + if a & 0x80 != 0 { 4 } else { 0 };
                        a == address && kind == ep.kind && packet == ep.packet
                    });
                    if !fits {
                        self.wrong(&format!("a context for no endpoint, index {dci}"));
                    }
                }
                new.endpoints.insert(dci, ep);
            }
        }
        let entries = self.input_word(input, 1, 0) >> 27;
        if new.endpoints.keys().any(|&dci| u32::from(dci) > entries) {
            self.wrong("context entries too few");
        }
        self.usb_slots.insert(slot, new);
        1
    }

    /// The TRB at a dequeue position, if the driver has given it; links are
    /// followed.
    fn peek(&self, at: u64, cycle: bool) -> Option<Trb> {
        let read = |at: u64| Trb {
            at,
            parameter: self.address(at),
            status: self.dword(at + 8),
            control: self.dword(at + 12),
        };
        let mut t = read(at);
        let mut cycle = cycle;
        if (t.control & 1 != 0) != cycle {
            return None;
        }
        if t.kind() == trb::LINK {
            if t.control & trb::TOGGLE != 0 {
                cycle = !cycle;
            }
            t = read(t.parameter);
            if (t.control & 1 != 0) != cycle {
                return None;
            }
        }
        Some(t)
    }

    fn take(&self, ep: &mut Endpoint) -> Option<Trb> {
        let t = self.peek(ep.dequeue, ep.cycle)?;
        ep.cycle = t.control & 1 != 0;
        ep.dequeue = t.at + 16;
        Some(t)
    }

    pub fn transfer_event(&mut self, slot: u8, dci: u8, at: u64, code: u8, residual: u32) {
        self.post([
            at as u32,
            (at >> 32) as u32,
            u32::from(code) << 24 | residual & 0xff_ffff,
            u32::from(slot) << 24 | u32::from(dci) << 16 | trb::TRANSFER_EVENT << trb::TYPE_SHIFT,
        ]);
    }

    pub(super) fn doorbell(&mut self, slot: u8, target: u32) {
        if !self.unreleased.is_empty() {
            self.wrong("a doorbell before the TRBs were released");
        }
        let dci = target as u8;
        let Some(ep) = self
            .usb_slots
            .get_mut(&slot)
            .and_then(|s| s.endpoints.get_mut(&dci))
        else {
            return self.wrong("a doorbell for an endpoint that is not configured");
        };
        if matches!(ep.state, State::Halted | State::Error) {
            return;
        }
        ep.state = State::Running;
        self.run_endpoint(slot, dci);
        self.publish();
    }

    /// Endpoints that waited for their devices.
    pub(super) fn run_endpoints(&mut self) {
        if !self.running() {
            return;
        }
        let waiting: Vec<(u8, u8)> = self
            .usb_slots
            .iter()
            .flat_map(|(&slot, s)| s.endpoints.keys().map(move |&dci| (slot, dci)))
            .collect();
        for (slot, dci) in waiting {
            self.run_endpoint(slot, dci);
        }
        self.publish();
    }

    fn run_endpoint(&mut self, slot: u8, dci: u8) {
        for _ in 0..300 {
            let Some(s) = self.usb_slots.get(&slot) else {
                return;
            };
            let Some(mut ep) = s.endpoints.get(&dci).copied() else {
                return;
            };
            let (port, route) = (s.port, s.route);
            if ep.state != State::Running || s.detached {
                return;
            }
            if self.at(port, route).is_none() {
                return;
            }
            let moved = if dci == 1 {
                self.control_transfer(slot, (port, route), &mut ep)
            } else {
                self.data_transfer(slot, (port, route), dci, &mut ep)
            };
            if let Some(s) = self.usb_slots.get_mut(&slot) {
                s.endpoints.insert(dci, ep);
            }
            if !moved {
                return;
            }
        }
    }

    fn control_transfer(&mut self, slot: u8, (port, route): (u8, u32), ep: &mut Endpoint) -> bool {
        let start = *ep;
        let mut next = *ep;
        let Some(setup) = self.take(&mut next) else {
            return false;
        };
        let mut data = Vec::new();
        let status = loop {
            let Some(t) = self.take(&mut next) else {
                return false;
            };
            if t.kind() == trb::STATUS {
                break t;
            }
            data.push(t);
        };
        if setup.kind() != trb::SETUP || setup.control & IDT == 0 || setup.length() != 8 {
            self.wrong("a bad setup stage");
            return false;
        }
        let packet = setup.parameter.to_le_bytes();
        let length = u16::from_le_bytes([packet[6], packet[7]]);
        let is_in = packet[0] & 0x80 != 0;
        let total: u32 = data.iter().map(|t| t.length()).sum();
        let trt = setup.control >> 16 & 3;
        let want = match (length, is_in) {
            (0, _) => 0,
            (_, false) => 2,
            (_, true) => 3,
        };
        if total != u32::from(length) || trt != want {
            self.wrong("the data stage and the setup packet differ");
        }
        if (status.control & DIR_IN != 0) != (length == 0 || !is_in) || status.control & IOC == 0 {
            self.wrong("a bad status stage");
        }
        for (k, &t) in data.iter().enumerate() {
            self.check_buffer(t);
            let kind = if k == 0 { trb::DATA } else { trb::NORMAL };
            if t.kind() != kind || (k + 1 < data.len()) != (t.control & CHAIN != 0) {
                self.wrong("a bad data stage");
            }
            if k == 0 && (t.control & DIR_IN != 0) != is_in {
                self.wrong("a data stage in the wrong direction");
            }
        }
        let mut out = Vec::new();
        if !is_in {
            for t in &data {
                out.extend(self.bytes(t.parameter, t.length() as usize));
            }
        }
        let device = self.at(port, route).unwrap();
        if length > 8 && ep.packet != device.packet0() {
            self.wrong("endpoint 0 with another packet size than the device's");
        }
        if data.len() == 2 {
            // Packets still to come after the first TRB (4.11.2.4).
            let size = data[0].status >> 17 & 31;
            let packet = u32::from(ep.packet);
            let want = (total.div_ceil(packet) - data[0].length() / packet).min(31);
            if size != want {
                self.wrong("a TD Size that is not so");
            }
        }
        let now = self.time;
        let device = self.at(port, route).unwrap();
        if device.slow > 0 {
            let since = *device.since.get_or_insert(now);
            if now < since + device.slow {
                *ep = start;
                return false;
            }
            device.since = None;
        }
        // An error injected for endpoint 0, under key 0.
        if let Some(code) = self.at(port, route).unwrap().inject.remove(&0) {
            ep.state = State::Halted;
            let at = data.first().copied().unwrap_or(status);
            self.transfer_event(slot, 1, at.at, code, at.length());
            return false;
        }
        let answer = self.at(port, route).unwrap().control(packet, &out);
        match answer {
            Answer::Silent => {
                *ep = start;
                false
            }
            Answer::Stall => {
                let at = data.first().copied().unwrap_or(status);
                ep.state = State::Halted;
                self.transfer_event(slot, 1, at.at, 6, at.length());
                false
            }
            Answer::Data(bytes) => {
                let mut bytes = &bytes[..bytes.len().min(usize::from(length))];
                for &t in &data {
                    let n = bytes.len().min(t.length() as usize);
                    self.write_bytes(t.parameter, &bytes[..n]);
                    bytes = &bytes[n..];
                    if n < t.length() as usize {
                        if t.control & ISP != 0 {
                            let left = t.length() - n as u32;
                            self.transfer_event(slot, 1, t.at, 13, left);
                        }
                        break;
                    }
                }
                *ep = next;
                self.transfer_event(slot, 1, status.at, 1, 0);
                true
            }
            Answer::Ack => {
                *ep = next;
                self.transfer_event(slot, 1, status.at, 1, 0);
                true
            }
        }
    }

    fn data_transfer(&mut self, slot: u8, (port, route): (u8, u32), dci: u8, ep: &mut Endpoint) -> bool {
        let mut next = *ep;
        let mut td = Vec::new();
        loop {
            let Some(t) = self.take(&mut next) else {
                return false;
            };
            if t.kind() != trb::NORMAL {
                self.wrong("a TRB that is not Normal on a bulk or interrupt ring");
                return false;
            }
            td.push(t);
            if t.control & CHAIN == 0 {
                break;
            }
        }
        for &t in &td {
            self.check_buffer(t);
        }
        let address = address_of(dci);
        let last = td[td.len() - 1];
        if last.control & IOC == 0 {
            self.wrong("a TD without an event");
        }
        let device = self.at(port, route).unwrap();
        let error = device
            .inject
            .remove(&address)
            .or_else(|| device.halted.contains(&address).then_some(6));
        if let Some(code) = error {
            if code == 6 {
                device.halted.insert(address);
            }
            // A TRB Error leaves the Error state, the others halt (4.8.3).
            ep.state = if code == 5 {
                State::Error
            } else {
                State::Halted
            };
            self.transfer_event(slot, dci, td[0].at, code, td[0].length());
            return false;
        }
        if dci & 1 == 0 {
            let mut bytes = Vec::new();
            for &t in &td {
                bytes.extend(self.bytes(t.parameter, t.length() as usize));
            }
            let device = self.at(port, route).unwrap();
            device.sent.entry(address).or_default().push(bytes.len());
            device.outbox.entry(address).or_default().extend(bytes);
            *ep = next;
            self.transfer_event(slot, dci, last.at, 1, 0);
            return true;
        }
        // A hub's one IN endpoint says which ports changed, and nothing while
        // none has.
        let chunk = match &device.hub {
            Some(hub) => hub.report(),
            None => device.inbox.get_mut(&address).and_then(VecDeque::pop_front),
        };
        let Some(chunk) = chunk else {
            return false;
        };
        let room: usize = td.iter().map(|t| t.length() as usize).sum();
        if chunk.len() > room {
            ep.state = State::Halted;
            self.transfer_event(slot, dci, last.at, 3, 0);
            return false;
        }
        let mut bytes = &chunk[..];
        let short = chunk.len() < room;
        let mut told = false;
        for &t in &td {
            let have = bytes.len().min(t.length() as usize);
            self.write_bytes(t.parameter, &bytes[..have]);
            bytes = &bytes[have..];
            if have < t.length() as usize && !told && short {
                if t.control & (ISP | IOC) != 0 {
                    self.transfer_event(slot, dci, t.at, 13, t.length() - have as u32);
                    told = true;
                    // The last TRB of the TD says it again (4.10.1.1).
                    if t.at != last.at && last.control & IOC != 0 {
                        self.transfer_event(slot, dci, last.at, 13, last.length());
                    }
                }
                break;
            }
        }
        *ep = next;
        if !told {
            let code = if short { 13 } else { 1 };
            self.transfer_event(slot, dci, last.at, code, 0);
        }
        true
    }
}
