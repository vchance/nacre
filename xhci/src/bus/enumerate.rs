//! From a device at a port to one in the list (`docs/design-usb.md` 2.4), one
//! device at a time.

use nacre_usb::bind::{Bindings, Kind, bind, choose};
use nacre_usb::descriptor::{self, Configuration, Error, kind};
use nacre_usb::filter::Session;
use nacre_usb::request::Setup;
use nacre_usb::{CONFIGURATION_MAX, CONFIGURATIONS_MAX};

use super::device::{
    DATA, Device, Ep0, Life, OUTPUT, Owner, PIPES, Pipe, PipeState, Purpose, RING0, RINGS, at,
};
use super::{Bus, BusEvent, DeviceId, DeviceInfo, Failure, PortState, Sink, Status};
use crate::context;
use crate::controller::{Command, Outcome, code};
use crate::ports::Speed;
use crate::transfer::Ring;
use crate::{Hw, Usb};

const CONFIGS: usize = CONFIGURATIONS_MAX as usize;
/// Times a device is tried again, each from a port reset.
const RETRIES: u8 = 2;
/// How long a port may take to be enabled.
const PORT_NS: u64 = 3_000_000_000;
/// How long to wait before a port that would not be reset is asked again.
const AGAIN_NS: u64 = 10_000_000;
/// After Address Device, for the device to take its address (USB 2.0 9.2.6.3
/// asks for 2 ms).
const SETTLE_NS: u64 = 10_000_000;
/// How long one try may take, from the port reset to the device's listing.
const TRY_NS: u64 = 10_000_000_000;

#[derive(Clone, Copy, Debug)]
enum Phase {
    /// The port is to be reset (`ask`), or is being enabled.
    Port {
        ask: bool,
        deadline: u64,
        again_at: u64,
    },
    /// The 10 ms after a USB 2 reset.
    Recover,
    EnableSlot,
    Address,
    Settle {
        until: u64,
    },
    Device8,
    Evaluate,
    Device18,
    Header,
    Full,
    Configure,
    SetConfiguration,
    SetInterface,
    /// The slot is being disabled, to try again or give up.
    Failing(Failure),
}

#[derive(Clone, Copy)]
struct Current {
    /// The place.
    port: u8,
    device: Option<u8>,
    phase: Phase,
    /// When this try ends.
    deadline: u64,
    speed: nacre_usb::Speed,
    packet: u16,
    first: [u8; 8],
    descriptor: Option<descriptor::Device>,
    /// The configuration being read, or the grant whose setting is selected.
    index: u8,
    total: u16,
    bindings: Option<Bindings>,
    value: u8,
    faults: u16,
    /// Of every descriptor read.
    digest: u64,
}

pub(super) struct Enumeration {
    current: Option<Current>,
    bytes: [u8; CONFIGURATION_MAX],
    parsed: [Option<Result<Configuration, Error>>; CONFIGS],
    /// `bConfigurationValue` as each configuration's header had it.
    values: [u8; CONFIGS],
}

impl Enumeration {
    pub(super) const IDLE: Enumeration = Enumeration {
        current: None,
        bytes: [0; CONFIGURATION_MAX],
        parsed: [None; CONFIGS],
        values: [0; CONFIGS],
    };

    /// The place being enumerated.
    pub(super) fn current_place(&self) -> Option<usize> {
        self.current.map(|c| usize::from(c.port))
    }

    pub(super) fn current_device(&self) -> Option<u8> {
        self.current.and_then(|c| c.device)
    }

    pub(super) fn drop_current(&mut self) {
        self.current = None;
    }

    pub(super) fn deadline(&self, ports: &[PortState]) -> Option<u64> {
        let current = self.current?;
        if matches!(current.phase, Phase::Failing(_)) {
            return None;
        }
        let phase = match current.phase {
            Phase::Port {
                ask,
                deadline,
                again_at,
            } => Some(if ask { again_at } else { deadline }),
            Phase::Recover => ports.get(usize::from(current.port)).map(|p| p.ready_at),
            Phase::Settle { until } => Some(until),
            _ => None,
        };
        Some(phase.map_or(current.deadline, |at| at.min(current.deadline)))
    }
}

impl Bus<'_> {
    /// Moves everything on that does not wait for the controller.
    pub(super) fn pump(&mut self, hw: &mut impl Hw, sink: Sink) {
        if self.controller.dead().is_some() {
            return;
        }
        // Three: a removal frees a port, whose enumeration then begins.
        for _ in 0..3 {
            for device in 0..super::MAX_DEVICES {
                self.step_device(hw, device, sink);
            }
            self.close_sessions(sink);
            self.enumerate(hw, sink);
        }
        // A turn that came free in the last round.
        if self.store.work.current.is_none() && self.wanting().is_some() {
            self.dirty = true;
        }
        if self.controller.slots_in_doubt() {
            // Refused while an Enable Slot is on the ring: asked again later.
            let _ = self.controller.disable_unknown_slots(hw);
        }
    }

    /// The place whose turn it is: the first after the last one's. None while
    /// a hub has a port to disable, behind which a device may still be at the
    /// default address.
    pub(super) fn wanting(&self) -> Option<usize> {
        if self.disable_pending() {
            return None;
        }
        let devices = &self.store.devices;
        let free = |at: usize| {
            !devices
                .iter()
                .any(|d| usize::from(d.place) == at && !matches!(d.life, Life::Free | Life::Quarantined))
        };
        let count = self.store.ports.len();
        let from = usize::from(self.store.turn);
        (0..count).map(|k| (from + k) % count).find(|&at| {
            let p = &self.store.ports[at];
            p.want && p.present && !p.off && p.not_before <= self.store.now && free(at)
        })
    }

    fn pick(&mut self, hw: &mut impl Hw) {
        let now = hw.now();
        let Some(at) = self.wanting() else {
            return;
        };
        self.store.turn = ((at + 1) % super::PLACES) as u8;
        self.store.ports[at].want = false;
        self.begin(now, at as u8);
    }

    fn begin(&mut self, now: u64, port: u8) {
        let root = self.root_of(usize::from(port));
        let two = self
            .controller
            .caps()
            .protocol(root)
            .is_some_and(|p| p.usb == Usb::Two);
        let state = &mut self.store.ports[usize::from(port)];
        // A USB 3 port enables itself; a USB 2 port, and any port again, is
        // reset.
        let ask = state.reset_needed || (two && !state.enabled);
        if ask {
            state.enabled = false;
            state.reset_needed = false;
        }
        self.store.work.parsed = [None; CONFIGS];
        self.store.work.values = [0; CONFIGS];
        self.store.work.current = Some(Current {
            port,
            device: None,
            deadline: now.saturating_add(TRY_NS),
            phase: Phase::Port {
                ask,
                deadline: now.saturating_add(PORT_NS),
                again_at: now,
            },
            speed: nacre_usb::Speed::Full,
            packet: 0,
            first: [0; 8],
            descriptor: None,
            index: 0,
            total: 0,
            bindings: None,
            value: 0,
            faults: 0,
            // FNV-1a.
            digest: 0xcbf2_9ce4_8422_2325,
        });
    }

    fn set_phase(&mut self, phase: Phase) {
        if let Some(current) = &mut self.store.work.current {
            current.phase = phase;
        }
    }

    /// Does what the enumeration's phase asks, if it can now.
    fn enumerate(&mut self, hw: &mut impl Hw, sink: Sink) {
        if self.store.work.current.is_none() {
            self.pick(hw);
        }
        // Each turn either moves to another phase or returns.
        for _ in 0..8 {
            let Some(current) = self.store.work.current else {
                return;
            };
            let now = hw.now();
            let port = current.port;
            let state = self.store.ports[usize::from(port)];
            let device = current.device.map(usize::from);
            if now >= current.deadline && !matches!(current.phase, Phase::Failing(_)) {
                self.fail(hw, Failure::Transfer(Status::Timeout), sink);
                continue;
            }
            match current.phase {
                Phase::Port {
                    ask,
                    deadline,
                    again_at,
                } => {
                    if state.enabled {
                        self.set_phase(Phase::Recover);
                    } else if now >= deadline {
                        self.fail(hw, Failure::Port(crate::PortFault::ResetTimeout), sink);
                    } else if ask && now >= again_at {
                        let taken = if usize::from(port) < super::ROOT_PLACES {
                            self.controller.reset_port(hw, port + 1)
                        } else {
                            self.hub_reset(usize::from(port))
                        };
                        self.set_phase(Phase::Port {
                            ask: !taken,
                            deadline,
                            again_at: now.saturating_add(AGAIN_NS),
                        });
                        return;
                    } else {
                        return;
                    }
                }
                Phase::Recover => {
                    if now < state.ready_at {
                        return;
                    }
                    let speed = match state.speed {
                        Speed::Low => nacre_usb::Speed::Low,
                        Speed::Full => nacre_usb::Speed::Full,
                        Speed::High => nacre_usb::Speed::High,
                        Speed::Super | Speed::SuperPlus => nacre_usb::Speed::Super,
                        Speed::Unknown => {
                            self.fail(hw, Failure::Speed, sink);
                            continue;
                        }
                    };
                    let Some(free) = self.store.devices.iter().position(|d| d.life == Life::Free)
                    else {
                        self.fail(hw, Failure::NoRoom, sink);
                        continue;
                    };
                    let Some(path) = self.place_path(usize::from(port)) else {
                        self.fail(hw, Failure::NoRoom, sink);
                        continue;
                    };
                    // The controller's ports keep places of their own.
                    let behind = self.store.devices.iter().filter(|d| d.life != Life::Free && d.route != 0);
                    if path.route() != 0 && behind.count() >= super::BEHIND_HUBS {
                        self.fail(hw, Failure::NoRoom, sink);
                        continue;
                    }
                    let generation = self.store.next_generation();
                    let dev = &mut self.store.devices[free];
                    *dev = Device::FREE;
                    dev.life = Life::Enumerating;
                    dev.port = path.root_port();
                    dev.route = path.route();
                    dev.place = port;
                    dev.generation = generation;
                    if let Some(current) = &mut self.store.work.current {
                        current.device = Some(free as u8);
                        current.speed = speed;
                        // What endpoint 0 takes until the device has said.
                        current.packet = match speed {
                            nacre_usb::Speed::Low | nacre_usb::Speed::Full => 8,
                            nacre_usb::Speed::High => 64,
                            nacre_usb::Speed::Super => 512,
                        };
                        current.phase = Phase::EnableSlot;
                    }
                }
                Phase::EnableSlot | Phase::Address | Phase::Evaluate | Phase::Configure => {
                    let Some(device) = device else {
                        return;
                    };
                    if self.store.devices[device].waiting.is_none() {
                        self.enumeration_issue(hw, device, current);
                    }
                    return;
                }
                Phase::Settle { until } => {
                    if now < until {
                        return;
                    }
                    self.set_phase(Phase::Device8);
                }
                Phase::Device8
                | Phase::Device18
                | Phase::Header
                | Phase::Full
                | Phase::SetConfiguration
                | Phase::SetInterface => {
                    let Some(device) = device else {
                        return;
                    };
                    let dev = &self.store.devices[device];
                    if dev.life != Life::Enumerating || !matches!(dev.ep0, Ep0::Idle) {
                        return;
                    }
                    let setup = match current.phase {
                        Phase::Device8 => Setup::get_descriptor(kind::DEVICE, 0, 0, 8),
                        Phase::Device18 => Setup::get_descriptor(kind::DEVICE, 0, 0, 18),
                        Phase::Header => {
                            Setup::get_descriptor(kind::CONFIGURATION, current.index, 0, 9)
                        }
                        Phase::Full => Setup::get_descriptor(
                            kind::CONFIGURATION,
                            current.index,
                            0,
                            current.total,
                        ),
                        Phase::SetConfiguration => Setup::set_configuration(current.value),
                        _ => {
                            let grants = dev.grants.iter().enumerate();
                            let next = grants
                                .skip(usize::from(current.index))
                                .filter_map(|(at, g)| Some((at, g.as_ref()?.grant())))
                                .find(|(_, g)| g.alternate() != 0);
                            let Some((at, grant)) = next else {
                                self.ready(hw, device, current, sink);
                                return;
                            };
                            let setup = Setup::set_interface(grant.interface(), grant.alternate());
                            if let Some(current) = &mut self.store.work.current {
                                current.index = at as u8;
                            }
                            setup
                        }
                    };
                    let data = self.address(at(device, DATA));
                    self.start_control(hw, device, Owner::Enumeration, setup, data);
                    return;
                }
                Phase::Failing(_) => return,
            }
        }
    }

    fn enumeration_issue(&mut self, hw: &mut impl Hw, device: usize, current: Current) {
        let memory = self.controller.memory();
        let port = self.store.devices[device].port;
        let slot = self.store.devices[device].slot;
        let input = self.input(device);
        let command = match current.phase {
            Phase::EnableSlot => {
                let protocol = self.controller.caps().protocol(port);
                Command::EnableSlot {
                    slot_type: protocol.map_or(0, |p| p.slot_type),
                }
            }
            Phase::Address => {
                crate::zero(hw, at(device, OUTPUT), 4096);
                let output = self.address(at(device, OUTPUT));
                self.set_context_array(hw, slot, output);
                let ring = Ring::new(hw, memory, at(device, RING0));
                self.store.devices[device].ring0 = Some(ring);
                self.store.devices[device].packet0 = current.packet;
                input.begin(hw, 0, 3);
                input.slot(hw, self.slot_context(device, 1));
                let words = context::control(current.packet, ring.dequeue(memory));
                input.endpoint(hw, 1, words);
                Command::AddressDevice {
                    slot,
                    input: self.input_address(device),
                }
            }
            Phase::Evaluate => {
                let Some(ring) = self.store.devices[device].ring0 else {
                    return;
                };
                self.store.devices[device].packet0 = current.packet;
                input.begin(hw, 0, 2);
                let words = context::control(current.packet, ring.dequeue(memory));
                input.endpoint(hw, 1, words);
                Command::EvaluateContext {
                    slot,
                    input: self.input_address(device),
                }
            }
            Phase::Configure => {
                let mut add = 1;
                let entries = self.store.devices[device].entries();
                input.begin(hw, 0, 0);
                for n in 0..PIPES {
                    let Some(mut pipe) = self.store.devices[device].pipes[n] else {
                        continue;
                    };
                    pipe.ring = Ring::new(hw, memory, at(device, RINGS + n));
                    let dequeue = pipe.ring.dequeue(memory);
                    if let Some(words) = context::transfer(current.speed, &pipe.endpoint, dequeue) {
                        add |= 1 << pipe.dci;
                        input.endpoint(hw, pipe.dci, words);
                        self.store.devices[device].pipes[n] = Some(pipe);
                    }
                }
                hw.store(input.at + 4, add);
                input.slot(hw, self.slot_context(device, entries));
                Command::ConfigureEndpoint {
                    slot,
                    input: self.input_address(device),
                }
            }
            _ => return,
        };
        self.command(hw, device, Purpose::Enumeration, command);
    }

    pub(super) fn enumeration_command(
        &mut self,
        hw: &mut impl Hw,
        device: usize,
        command: Command,
        outcome: Outcome,
        sink: Sink,
    ) {
        if !self.is_current(device) {
            return;
        }
        let code = match outcome {
            Outcome::Done { code, .. } => code,
            _ => 0,
        };
        if code != code::SUCCESS {
            let why = match (command, code) {
                (Command::EnableSlot { .. }, 9) => Failure::NoRoom,
                _ => Failure::Command(code),
            };
            self.fail(hw, why, sink);
            return;
        }
        let now = hw.now();
        match command {
            Command::EnableSlot { .. } => self.set_phase(Phase::Address),
            Command::AddressDevice { .. } => {
                // The port's device is no longer at the default address.
                if let Some(current) = self.store.work.current {
                    self.store.ports[usize::from(current.port)].enabled = false;
                }
                self.set_phase(Phase::Settle {
                    until: now.saturating_add(SETTLE_NS),
                });
            }
            Command::EvaluateContext { .. } => self.set_phase(Phase::Device18),
            Command::ConfigureEndpoint { .. } => self.set_phase(Phase::SetConfiguration),
            _ => {}
        }
    }

    fn is_current(&self, device: usize) -> bool {
        self.store
            .work
            .current
            .is_some_and(|c| c.device.map(usize::from) == Some(device))
    }

    pub(super) fn enumeration_control(
        &mut self,
        hw: &mut impl Hw,
        device: usize,
        status: Status,
        bytes: u32,
        sink: Sink,
    ) {
        if !self.is_current(device) {
            return;
        }
        let Some(mut current) = self.store.work.current else {
            return;
        };
        if status != Status::Ok {
            self.fail(hw, Failure::Transfer(status), sink);
            return;
        }
        let got = (bytes as usize).min(CONFIGURATION_MAX);
        // The one look at what the device wrote.
        hw.acquire();
        let from = at(device, DATA);
        for (k, word) in self.store.work.bytes[..got].chunks_mut(4).enumerate() {
            let value = hw.load(from + 4 * k).to_le_bytes();
            word.copy_from_slice(&value[..word.len()]);
        }
        let read = &self.store.work.bytes[..got];
        // The first eight bytes are read again as part of the eighteen.
        if matches!(current.phase, Phase::Device18 | Phase::Full) {
            for &byte in read {
                current.digest = (current.digest ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
            }
        }
        let speed = current.speed;
        let short = Failure::Transfer(Status::Ok);
        let mut next = None;
        match current.phase {
            Phase::Device8 => {
                let Some(first) = read.first_chunk::<8>() else {
                    self.fail(hw, short, sink);
                    return;
                };
                current.first = *first;
                match descriptor::packet_size0(first, speed) {
                    Ok(packet) if packet != current.packet => {
                        current.packet = packet;
                        next = Some(Phase::Evaluate);
                    }
                    Ok(_) => next = Some(Phase::Device18),
                    Err(error) => {
                        self.fail(hw, Failure::Descriptors(error), sink);
                        return;
                    }
                }
            }
            Phase::Device18 => match descriptor::Device::parse(read, &current.first, speed) {
                Ok(found) => {
                    current.descriptor = Some(found);
                    current.index = 0;
                    next = (found.configurations > 0).then_some(Phase::Header);
                }
                Err(error) => {
                    self.fail(hw, Failure::Descriptors(error), sink);
                    return;
                }
            },
            Phase::Header => {
                let n = usize::from(current.index).min(CONFIGS - 1);
                self.store.work.values[n] = read.get(5).copied().unwrap_or(0);
                match descriptor::total_length(read) {
                    Ok(total) => {
                        current.total = total.min(CONFIGURATION_MAX as u16);
                        next = Some(Phase::Full);
                    }
                    Err(error) => self.store.work.parsed[n] = Some(Err(error)),
                }
            }
            Phase::Full => {
                let n = usize::from(current.index).min(CONFIGS - 1);
                self.store.work.parsed[n] = Some(Configuration::parse(read, speed));
            }
            Phase::SetConfiguration => {
                current.index = 0;
                next = Some(Phase::SetInterface);
            }
            Phase::SetInterface => {
                current.index += 1;
                next = Some(Phase::SetInterface);
            }
            _ => return,
        }
        // After a configuration: the next one, or the choice.
        if next.is_none()
            && let Phase::Header | Phase::Full = current.phase
        {
            let count = current
                .descriptor
                .map_or(0, |d| d.configurations.min(CONFIGURATIONS_MAX));
            current.index += 1;
            next = (current.index < count).then_some(Phase::Header);
        }
        match next {
            Some(phase) => {
                current.phase = phase;
                self.store.work.current = Some(current);
            }
            None => {
                self.store.work.current = Some(current);
                self.configure(hw, device, sink);
            }
        }
    }

    /// Every configuration is read: what is to be served.
    fn configure(&mut self, hw: &mut impl Hw, device: usize, sink: Sink) {
        let Some(mut current) = self.store.work.current else {
            return;
        };
        let (Some(found), Some(path)) = (current.descriptor, self.place_path(usize::from(current.port))) else {
            return;
        };
        // A good configuration with the value of a refused one before it is
        // passed over: SET_CONFIGURATION might select the broken one.
        let work = &mut self.store.work;
        for n in 1..CONFIGS {
            let Some(Ok(config)) = &work.parsed[n] else {
                continue;
            };
            let value = config.value;
            let taken =
                (0..n).any(|k| matches!(work.parsed[k], Some(Err(_))) && work.values[k] == value);
            if taken {
                work.parsed[n] = Some(Err(Error::ConfigurationValue));
            }
        }
        let results = work.parsed.iter().map_while(|p| *p);
        let chosen = match choose(&found, path, &self.named, results) {
            Ok(chosen) => chosen,
            Err(error) => {
                self.fail(hw, Failure::Descriptors(error), sink);
                return;
            }
        };
        let Some(chosen) = chosen else {
            self.ready(hw, device, current, sink);
            return;
        };
        let config = chosen.configuration;
        let bindings = bind(&found, &config, path, &self.named);
        let refused = chosen.refused.iter().flatten().count();
        let settings = config.settings().iter().filter(|s| s.fault().is_some());
        let faults = refused + settings.count() + config.notes().count();
        current.faults = faults.min(usize::from(u16::MAX)) as u16;
        current.bindings = Some(bindings);
        let dev = &mut self.store.devices[device];
        let mut grants = 0;
        // Endpoints there may ever be at once: also a data interface's that
        // is not selected yet.
        let mut reserved = 0;
        for &number in config.numbers() {
            let Some(nacre_usb::bind::Outcome::Bound(grant)) = bindings.get(number) else {
                continue;
            };
            let main = grant.endpoints_in(grant.interface(), grant.alternate());
            let data = grant.data();
            let others = data.map_or(0, |(n, a)| grant.endpoints_in(n, a).count());
            let needs = main.count() + others;
            if reserved + needs > PIPES || grants == dev.grants.len() {
                continue;
            }
            reserved += needs;
            // The grant's own setting, and a data interface in setting 0.
            let settings = [
                Some((grant.interface(), grant.alternate())),
                data.map(|(n, _)| (n, 0)),
            ];
            for (interface, alternate) in settings.into_iter().flatten() {
                for endpoint in grant.endpoints_in(interface, alternate) {
                    let dci = context::dci(endpoint.address);
                    let taken = dev.pipes.iter().flatten().any(|p| p.dci == dci);
                    let Some(free) = dev.pipes.iter().position(Option::is_none) else {
                        break;
                    };
                    if taken || dci < 2 {
                        continue;
                    }
                    let Some(ring) = dev.ring0 else {
                        break;
                    };
                    dev.pipes[free] = Some(Pipe {
                        endpoint: *endpoint,
                        dci,
                        interface,
                        // Its own ring is made as it is configured.
                        ring,
                        state: PipeState::Running,
                    });
                }
            }
            if grant.kind() == Kind::Hub
                && let Some(endpoint) = grant.interrupt_in()
            {
                dev.hub = Some(super::hub::HubState::new(
                    context::dci(endpoint.address),
                    endpoint.packet_size,
                    current.speed == nacre_usb::Speed::Super,
                    current.speed == nacre_usb::Speed::High,
                ));
            }
            dev.grants[grants] = Some(Session::new(grant));
            grants += 1;
        }
        if grants == 0 {
            self.ready(hw, device, current, sink);
            return;
        }
        current.value = config.value;
        current.phase = if dev.pipes.iter().any(Option::is_some) {
            Phase::Configure
        } else {
            Phase::SetConfiguration
        };
        self.store.work.current = Some(current);
    }

    fn ready(&mut self, hw: &mut impl Hw, device: usize, current: Current, sink: Sink) {
        let Some(descriptor) = current.descriptor else {
            return;
        };
        if !self.listing(hw, usize::from(current.port), sink) {
            self.store.work.current = None;
            return;
        }
        let state = &mut self.store.ports[usize::from(current.port)];
        let changed = state.described != 0 && state.described != current.digest;
        state.described = current.digest;
        state.listed_at = hw.now().max(1);
        self.store.devices[device].info = Some(DeviceInfo {
            speed: current.speed,
            descriptor,
            bindings: current.bindings,
            configuration: current.value,
            faults: current.faults,
            changed,
        });
        self.announce(device, sink);
    }

    fn announce(&mut self, device: usize, sink: Sink) {
        let dev = &mut self.store.devices[device];
        dev.life = Life::Ready;
        dev.announced = true;
        let id = DeviceId {
            port: dev.port,
            route: dev.route,
            generation: dev.generation,
        };
        self.store.ports[usize::from(dev.place)].attempts = 0;
        self.store.work.current = None;
        sink(BusEvent::Added(id));
    }

    /// The device being enumerated cannot go on.
    fn fail(&mut self, hw: &mut impl Hw, why: Failure, sink: Sink) {
        let Some(current) = self.store.work.current else {
            return;
        };
        match current.device {
            Some(device) => self.enumeration_failed(usize::from(device), why),
            None => self.retry(hw, current.port, why, sink),
        }
    }

    pub(super) fn enumeration_failed(&mut self, device: usize, why: Failure) {
        if self.is_current(device) {
            self.set_phase(Phase::Failing(why));
            self.store.devices[device].remove(false);
        }
    }

    /// Again from a port reset, after the other ports that wait; or give the
    /// port up. Either way the port is disabled, so that its device does not
    /// answer at the default address beside the next one (a USB 3 device has
    /// its own path, and no such address).
    fn retry(&mut self, hw: &mut impl Hw, port: u8, why: Failure, sink: Sink) {
        self.store.work.current = None;
        let place = usize::from(port);
        let Some(path) = self.place_path(place) else {
            return;
        };
        let state = &mut self.store.ports[place];
        if !state.present || state.off {
            return;
        }
        let again = state.attempts < RETRIES;
        state.attempts = state.attempts.saturating_add(1);
        state.want = again;
        state.reset_needed = true;
        state.enabled = false;
        self.disable_place(hw, place);
        if !again {
            sink(BusEvent::Failed { port: path, why });
        }
        // Every try counts, so that a device that keeps failing is left.
        self.failure(hw, place, sink);
    }

    /// A device's slot is disabled and its sessions have ended.
    pub(super) fn left(&mut self, hw: &mut impl Hw, device: usize, again: bool, sink: Sink) {
        let port = self.store.devices[device].place;
        if again {
            let state = &mut self.store.ports[usize::from(port)];
            state.want = state.present && !state.off;
            state.reset_needed = true;
            state.enabled = false;
        }
        if !self.is_current(device) {
            return;
        }
        match self.store.work.current.map(|c| c.phase) {
            Some(Phase::Failing(why)) => self.retry(hw, port, why, sink),
            _ => self.store.work.current = None,
        }
    }

    /// A port was enabled: whoever was there is in the default state.
    pub(super) fn enabled(&mut self, place: usize) {
        let waiting = self
            .store
            .work
            .current
            .is_some_and(|c| usize::from(c.port) == place && matches!(c.phase, Phase::Port { .. }));
        if waiting {
            return;
        }
        for device in 0..super::MAX_DEVICES {
            let dev = &self.store.devices[device];
            if usize::from(dev.place) != place {
                continue;
            }
            match dev.life {
                // Reset behind our back: what was read is no longer so.
                Life::Ready => {
                    self.store.devices[device].remove(true);
                    // It is at the default address: until it is reset again,
                    // its hub's port is closed to it.
                    if place >= super::ROOT_PLACES {
                        self.hub_disable(place);
                    }
                }
                Life::Enumerating => {
                    self.enumeration_failed(device, Failure::Command(0));
                }
                _ => {}
            }
        }
    }

    /// What was at a port has left it. What was behind a hub there follows
    /// when the hub's device is taken out of service.
    pub(super) fn gone(&mut self, place: usize) {
        self.store.ports[place].listed_at = 0;
        for device in &mut self.store.devices {
            if usize::from(device.place) == place && device.life != Life::Free {
                device.remove(false);
            }
        }
        if self
            .store
            .work
            .current
            .is_some_and(|c| usize::from(c.port) == place && c.device.is_none())
        {
            self.store.work.current = None;
        }
    }
}
