//! Hubs (`docs/design-usb.md` 2.4, stage U9): a hub is a device of the bus
//! whose work is this module's, not a session's. It is asked about itself on
//! endpoint 0, its ports are places like the controller's (the same counts,
//! the same turning off), and its interrupt endpoint says which of them
//! changed (`USB2` chapter 11, `USB3` chapter 10).
//!
//! # A hostile hub
//!
//! It costs its own port and no other. Every request has the control
//! transfer's limit; one that is not answered, or [`ERRORS`] that fail,
//! restart the hub, which counts
//! against the port it is on. So do reports without end ([`REPORTS`]). A
//! change bit that will not clear fails its own port. A number of ports over
//! 15 is cut, hubs are walked five deep, and the devices behind all hubs are
//! [`BEHIND_HUBS`] at most, so that the controller's ports always have places.

use nacre_usb::bind::{HUB_DEPTH_MAX, PortPath};
use nacre_usb::hub::{self, Hub, PortSpeed, PortStatus, feature};
use nacre_usb::request::Setup;

use super::device::{DATA, Ep0, Life, OUTPUT, Owner, Purpose, at};
use super::{Bus, BusEvent, MAX_DEVICES, PLACES, PortState, ROOT_PLACES, Sink, Status};
use crate::Hw;
use crate::context;
use crate::controller::{Command, code};
use crate::ports::{PortFault, Speed};
use crate::ring::trb;
use crate::transfer::{IOC, ISP, Trb};

/// Devices behind hubs at once, at most.
pub const BEHIND_HUBS: usize = MAX_DEVICES - 4;
/// Requests of a hub that may fail in a row.
const ERRORS: u8 = 3;
/// Reads of one port that may still show a change, before it is taken for one
/// that never clears.
const DIRTY: u8 = 6;
/// Reports of the interrupt endpoint in [`WINDOW_NS`], at most.
const REPORTS: u16 = 300;
const WINDOW_NS: u64 = 10_000_000_000;
/// The next report is asked for no sooner than this after the last.
const QUIET_NS: u64 = 20_000_000;
/// A connection is steady after this (`USB2` 7.1.7.3).
const DEBOUNCE_NS: u64 = 100_000_000;
/// A port reset ends within this, and is looked at this often.
const RESET_NS: u64 = 500_000_000;
const POLL_NS: u64 = 10_000_000;
/// Buffers of a hub's translator that wait to be cleared, at most. One more is
/// not asked for, which leaves it as it is.
const TT_CLEARS: usize = 4;
/// What a `CLEAR_TT_BUFFER` costs at most: the request's limit, and how long
/// the recovery of the endpoint it is for waits.
pub(super) const TT_NS: u64 = 500_000_000;

/// A buffer of the translator's to clear (`USB2` 11.17.5).
#[derive(Clone, Copy, Debug)]
pub(super) struct TtClear {
    /// The device whose transaction it was, and which of its lives.
    device: u8,
    generation: u32,
    value: u16,
    /// A control endpoint's other direction is still to be named.
    other: bool,
    until: u64,
}
/// Where in a hub's data page its interrupt endpoint writes.
const REPORT: usize = 2048;

/// Why a hub was restarted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HubFault {
    /// Its class descriptor was refused.
    Descriptor,
    /// Its requests failed, or an answer was too short.
    Request(Status),
    /// The controller would not take its context.
    Command(u8),
    /// Its status endpoint failed.
    Interrupt(u8),
    /// It reported changes without end.
    Restless,
}

/// What is said of a hub.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HubNote {
    /// Its ports are used: `used` of the `said` it has.
    Ports {
        /// Ports that are walked.
        used: u8,
        /// Ports it says it has.
        said: u8,
    },
    /// It is below five hubs: a route string names none of its ports.
    TooDeep,
    /// Some ports are not used: the store has no place for them.
    NoPlaces,
    /// The hub's own over-current.
    OverCurrent,
    /// It is restarted, which counts against its port.
    Failed(HubFault),
}

impl core::fmt::Display for HubNote {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            HubNote::Ports { used, said } => {
                write!(f, "a hub; {used} of its {said} ports are used")
            }
            HubNote::TooDeep => f.write_str("a hub below five hubs; nothing behind it is seen"),
            HubNote::NoPlaces => {
                f.write_str("too many ports of hubs; some of this hub's are not used")
            }
            HubNote::OverCurrent => f.write_str("the hub reports an over-current"),
            HubNote::Failed(why) => write!(f, "the hub is started again: {why:?}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// The descriptor is to be read.
    Start,
    /// The controller is to be told that the slot is a hub's.
    Update,
    /// USB 3: `SET_HUB_DEPTH`.
    Depth,
    /// Ports are powered, this one next.
    Power(u8),
    /// Power and connections settle until then.
    Settling(u64),
    Running,
    /// Listed, and nothing behind it.
    Off,
}

/// The control transfer under way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Descriptor,
    Depth,
    PowerUp(u8),
    Status(u8),
    Clear(u8, u16),
    Power(u8),
    Reset(u8),
    Disable(u8),
    Warm(u8),
    HubStatus,
    /// `CLEAR_TT_BUFFER` with this `wValue`.
    ClearTt(u16),
}

/// The state of a hub's device.
#[derive(Clone, Copy, Debug)]
pub(super) struct HubState {
    /// Its interrupt endpoint.
    pub dci: u8,
    pub ports: u8,
    super_speed: bool,
    /// A high-speed hub: it translates for the slow devices below it.
    pub high: bool,
    pub think_time: u8,
    power_good_ns: u64,
    stage: Stage,
    op: Option<Op>,
    /// Bit 0 the hub, bit `p` port `p`: to be read.
    changed: u16,
    /// Ports not read since the hub was powered.
    unscanned: u16,
    power_wanted: u16,
    reset_wanted: u16,
    /// USB 3 ports whose link needs a warm reset.
    warm_wanted: u16,
    pub disable_wanted: u16,
    /// Reset and not yet enabled.
    resetting: u16,
    reset_deadline: u64,
    poll_at: u64,
    /// Ports whose change bits would not clear: not read again.
    stuck: u16,
    /// The port being read and cleared, what of its changes was seen, and the
    /// reads that still showed one.
    servicing: u8,
    seen: u8,
    dirty: u8,
    clears: [u16; 6],
    errors: u8,
    /// A transfer is on the interrupt ring.
    queued: bool,
    tt: [Option<TtClear>; TT_CLEARS],
    /// `CLEAR_TT_BUFFER` was refused or not answered: it is not sent again.
    tt_off: bool,
    /// The last request was one: the next is the ports', if they want one.
    tt_sent: bool,
    quiet_until: u64,
    reports_from: u64,
    reports: u16,
    report_bytes: u16,
}

const SEEN_CONNECTION: u8 = 1;
const SEEN_ENABLE: u8 = 2;
const SEEN_OVER_CURRENT: u8 = 4;
const SEEN_RESET: u8 = 8;

impl HubState {
    pub(super) fn new(dci: u8, packet: u16, super_speed: bool, high: bool) -> HubState {
        HubState {
            dci,
            ports: 0,
            super_speed,
            high,
            think_time: 0,
            power_good_ns: 0,
            stage: Stage::Start,
            op: None,
            changed: 0,
            unscanned: 0,
            power_wanted: 0,
            reset_wanted: 0,
            warm_wanted: 0,
            disable_wanted: 0,
            resetting: 0,
            reset_deadline: 0,
            poll_at: 0,
            stuck: 0,
            servicing: 0,
            seen: 0,
            dirty: 0,
            clears: [0; 6],
            errors: 0,
            queued: false,
            tt: [None; TT_CLEARS],
            tt_off: false,
            tt_sent: false,
            quiet_until: 0,
            reports_from: 0,
            reports: 0,
            report_bytes: packet.clamp(1, REPORT as u16),
        }
    }

    /// Its ports are not all known yet, or one is being reset.
    pub(super) fn busy(&self) -> bool {
        !matches!(self.stage, Stage::Running | Stage::Off)
            || self.unscanned | self.resetting | self.reset_wanted != 0
    }

    pub(super) fn deadline(&self) -> Option<u64> {
        match self.stage {
            Stage::Settling(until) => Some(until),
            Stage::Running => {
                let report = (!self.queued).then_some(self.quiet_until);
                // While a request is under way, its end is what moves a reset
                // on, or its limit.
                let next = if self.op.is_some() {
                    self.reset_deadline
                } else {
                    self.poll_at.min(self.reset_deadline)
                };
                let reset = (self.resetting != 0).then_some(next);
                let clear = self.tt.iter().flatten().map(|c| c.until).min();
                report.into_iter().chain(reset).chain(clear).min()
            }
            _ => None,
        }
    }
}

/// Takes the lowest port of `mask`.
fn lowest(mask: &mut u16) -> Option<u8> {
    let port = (*mask != 0).then(|| mask.trailing_zeros() as u8)?;
    *mask &= !(1 << port);
    Some(port)
}

impl Bus<'_> {
    /// The hub at `path`: its device's place in the store.
    pub(super) fn hub_at(&self, path: PortPath) -> Option<usize> {
        self.store.devices.iter().position(|d| {
            d.life == Life::Ready
                && d.hub.is_some()
                && self.place_path(usize::from(d.place)) == Some(path)
        })
    }

    /// The hub a place is a port of, and the port.
    fn upstream(&self, place: usize) -> Option<(usize, u8)> {
        let path = self.place_path(place)?;
        Some((self.hub_at(path.parent()?)?, *path.hub_ports().last()?))
    }

    /// Asks a hub to reset the port that is `place`. `false`: there is no
    /// hub, or it has something else to reset.
    pub(super) fn hub_reset(&mut self, place: usize) -> bool {
        let Some((device, port)) = self.upstream(place) else {
            return false;
        };
        let Some(hub) = &mut self.store.devices[device].hub else {
            return false;
        };
        hub.reset_wanted |= 1 << port;
        self.dirty = true;
        true
    }

    /// Asks a hub to disable the port that is `place`, before anything else
    /// is reset.
    pub(super) fn hub_disable(&mut self, place: usize) {
        let Some((device, port)) = self.upstream(place) else {
            return;
        };
        if let Some(hub) = &mut self.store.devices[device].hub
            && !hub.super_speed
        {
            hub.disable_wanted |= 1 << port;
            hub.reset_wanted &= !(1 << port);
            hub.resetting &= !(1 << port);
            self.dirty = true;
        }
    }

    /// A port of some hub is still to be disabled, or is being disabled: a
    /// device may be at the default address behind it, so no other is reset.
    pub(super) fn disable_pending(&self) -> bool {
        let hubs = self.store.devices.iter().filter(|d| d.life == Life::Ready);
        hubs.filter_map(|d| d.hub.as_ref())
            .any(|h| h.disable_wanted != 0 || matches!(h.op, Some(Op::Disable(_))))
    }

    /// Everything below the hub at `path` has left with it. Nothing of that is
    /// counted against its own place.
    pub(super) fn branch_gone(&mut self, path: PortPath) {
        for place in ROOT_PLACES..PLACES {
            if !self.place_path(place).is_some_and(|p| p.is_under(&path)) {
                continue;
            }
            let state = &mut self.store.ports[place];
            state.present = false;
            state.enabled = false;
            state.want = false;
            state.listed_at = 0;
            state.described = 0;
            // Nobody has taken anything out of this port: only the hub,
            // when it is back, can say that it is empty.
            state.empty_since = 0;
            for device in &mut self.store.devices {
                if usize::from(device.place) == place {
                    device.remove(false);
                }
            }
            if self.store.work.current_place() == Some(place)
                && self.store.work.current_device().is_none()
            {
                self.store.work.drop_current();
            }
        }
        self.dirty = true;
    }

    /// The hub of this place has read the port, and nothing is there.
    pub(super) fn seen_empty(&self, place: usize) -> bool {
        let Some((device, port)) = self.upstream(place) else {
            return false;
        };
        self.store.devices[device]
            .hub
            .is_some_and(|h| h.stage == Stage::Running && h.unscanned & 1 << port == 0)
    }

    /// A place for the port at `path`: its own if it had one, a free one, or
    /// one that nothing is at and that is not off.
    pub(super) fn place_for(&mut self, path: PortPath) -> Option<usize> {
        let word = path.word();
        let ports = &self.store.ports;
        if let Some(place) = (ROOT_PLACES..PLACES).find(|&n| ports[n].word == word) {
            return Some(place);
        }
        let devices = &self.store.devices;
        let idle = |n: usize| {
            !devices
                .iter()
                .any(|d| d.life != Life::Free && usize::from(d.place) == n)
        };
        let place = (ROOT_PLACES..PLACES)
            .find(|&n| ports[n].word == 0)
            .or_else(|| {
                (ROOT_PLACES..PLACES).find(|&n| !ports[n].present && !ports[n].off && idle(n))
            })
            .or_else(|| {
                // Last: one that is off and whose hub is not there, so that
                // places turned off do not end by leaving later hubs none.
                // The keyboard's is never given away.
                (ROOT_PLACES..PLACES).find(|&n| {
                    let at = self.place_path(n);
                    !ports[n].present
                        && idle(n)
                        && at != self.named.keyboard
                        && at.and_then(|p| p.parent()).is_some_and(|hub| self.hub_at(hub).is_none())
                })
            })?;
        self.store.ports[place] = PortState {
            word,
            ..PortState::NONE
        };
        Some(place)
    }

    /// The hub's slot context, now that its ports are known.
    fn update_hub(&mut self, hw: &mut impl Hw, device: usize) {
        let input = self.input(device);
        let slot = self.slot_context(device, self.store.devices[device].entries());
        input.begin(hw, 0, 1);
        input.slot(hw, slot);
        let command = Command::ConfigureEndpoint {
            slot: self.store.devices[device].slot,
            input: self.input_address(device),
        };
        self.command(hw, device, Purpose::Hub, command);
    }

    /// A transaction of a control or bulk endpoint of `device` ended without
    /// the handshake that ends it: a transfer error, or a transfer taken back.
    /// Behind a high-speed hub a slow device's is held in the hub's
    /// translator until `CLEAR_TT_BUFFER` names it (`USB2` 11.17.5), which the
    /// hub is asked here. Nothing for a device with no translator.
    pub(super) fn clear_translator(&mut self, hw: &mut impl Hw, device: usize, dci: u8) {
        let Some((slot, _)) = self.slot_context(device, 1).translator else {
            return;
        };
        let Some(translator) = self
            .store
            .devices
            .iter()
            .position(|d| d.life == Life::Ready && d.slot == slot && d.hub.is_some())
        else {
            return;
        };
        // The address the controller gave it (6.2.2): the output slot
        // context's fourth word.
        hw.acquire();
        let address = hw.load(at(device, OUTPUT) + 12) as u8;
        let control = dci == 1;
        let value = hub::tt_buffer(address, dci / 2, control, !control && dci & 1 != 0);
        let until = hw.now().saturating_add(TT_NS);
        let generation = self.store.devices[device].generation;
        let Some(hub) = &mut self.store.devices[translator].hub else {
            return;
        };
        let named = |c: &TtClear| {
            usize::from(c.device) == device && c.value & !hub::TT_IN == value & !hub::TT_IN
                && (control || c.value == value)
        };
        if hub.tt_off || hub.tt.iter().flatten().any(named) {
            return;
        }
        if let Some(free) = hub.tt.iter_mut().find(|c| c.is_none()) {
            *free = Some(TtClear {
                device: device as u8,
                generation,
                value,
                other: control,
                until,
            });
            self.dirty = true;
        }
    }

    /// Whether a hub still has a buffer of `device`'s translator to clear: no
    /// recovery command of the device's goes on until then.
    pub(super) fn translator_waits(&self, device: usize, now: u64) -> bool {
        let generation = self.store.devices[device].generation;
        self.store.devices.iter().filter_map(|d| d.hub.as_ref()).any(|hub| {
            hub.tt.iter().flatten().any(|c| {
                usize::from(c.device) == device && c.generation == generation && now < c.until
            })
        })
    }

    /// What the slot context of a device says of it and of what is above it.
    pub(super) fn slot_context(&self, device: usize, entries: u8) -> context::Slot {
        let dev = &self.store.devices[device];
        let place = usize::from(dev.place);
        let state = &self.store.ports[place];
        let mut slot = context::Slot {
            route: dev.route,
            speed_id: state.speed_id,
            root_port: dev.port,
            entries,
            hub: dev
                .hub
                .filter(|h| h.ports != 0)
                .map(|h| (h.ports, h.think_time)),
            translator: None,
        };
        if !matches!(state.speed, Speed::Low | Speed::Full) {
            return slot;
        }
        // The nearest high-speed hub above translates (4.3.7).
        let mut below = self.place_path(place);
        while let Some((path, above)) = below.and_then(|p| Some((p, p.parent()?))) {
            if let Some(found) = self.hub_at(above)
                && self.store.devices[found].hub.is_some_and(|h| h.high)
                && let Some(&port) = path.hub_ports().last()
            {
                slot.translator = Some((self.store.devices[found].slot, port));
                break;
            }
            below = Some(above);
        }
        slot
    }

    pub(super) fn hub_command(
        &mut self,
        hw: &mut impl Hw,
        device: usize,
        command_code: u8,
        sink: Sink,
    ) {
        if command_code != code::SUCCESS {
            self.hub_failed(hw, device, HubFault::Command(command_code), sink);
            return;
        }
        if let Some(hub) = &mut self.store.devices[device].hub
            && hub.stage == Stage::Update
        {
            hub.stage = if hub.super_speed {
                Stage::Depth
            } else {
                Stage::Power(1)
            };
        }
    }

    fn hub_failed(&mut self, hw: &mut impl Hw, device: usize, fault: HubFault, sink: Sink) {
        let Some(path) = self.place_path(usize::from(self.store.devices[device].place)) else {
            return;
        };
        sink(BusEvent::Hub {
            at: path,
            note: HubNote::Failed(fault),
        });
        self.restart_device(hw, device, sink);
        self.dirty = true;
    }

    /// The next thing a hub in service needs.
    pub(super) fn hub_step(&mut self, hw: &mut impl Hw, device: usize, sink: Sink) {
        let now = hw.now();
        let dev = &self.store.devices[device];
        let Some(mut hub) = dev.hub else {
            return;
        };
        let Some(path) = self.place_path(usize::from(dev.place)) else {
            return;
        };
        // One that could not be sent in its time is not sent late: the
        // endpoint is in use again by then.
        for clear in &mut hub.tt {
            if clear.is_some_and(|c| now >= c.until) {
                *clear = None;
            }
        }
        let free = dev.waiting.is_none()
            && matches!(dev.ep0, Ep0::Idle)
            && hub.op.is_none();
        // A port whose reset takes too long.
        if hub.resetting != 0 && now >= hub.reset_deadline {
            let mut late = hub.resetting;
            hub.resetting = 0;
            self.store.devices[device].hub = Some(hub);
            while let Some(port) = lowest(&mut late) {
                if let Some(place) = path.child(port).and_then(|p| self.place_for(p)) {
                    self.place_failed(hw, place, PortFault::ResetTimeout, sink);
                }
            }
            return;
        }
        if let Stage::Settling(until) = hub.stage
            && now >= until
        {
            hub.stage = Stage::Running;
            let all = ((1u32 << (hub.ports + 1)) - 2) as u16;
            hub.changed = all;
            hub.unscanned = all;
        }
        if hub.stage == Stage::Running && !hub.queued && now >= hub.quiet_until {
            self.queue_report(hw, device, &mut hub);
        }
        if !free {
            self.store.devices[device].hub = Some(hub);
            return;
        }
        let next = match hub.stage {
            Stage::Start if path.hub_ports().len() >= HUB_DEPTH_MAX => {
                hub.stage = Stage::Off;
                sink(BusEvent::Hub {
                    at: path,
                    note: HubNote::TooDeep,
                });
                None
            }
            Stage::Start => Some((Op::Descriptor, hub::get_descriptor(hub.super_speed))),
            Stage::Update => {
                self.store.devices[device].hub = Some(hub);
                self.update_hub(hw, device);
                return;
            }
            Stage::Depth => Some((Op::Depth, hub::set_depth(path.hub_ports().len() as u8))),
            Stage::Power(port) => Some((
                Op::PowerUp(port),
                hub::set_port_feature(port, feature::PORT_POWER),
            )),
            Stage::Running => Self::running(&mut hub, now),
            Stage::Settling(_) | Stage::Off => None,
        };
        let Some((op, setup)) = next else {
            self.store.devices[device].hub = Some(hub);
            return;
        };
        hub.op = Some(op);
        self.store.devices[device].hub = Some(hub);
        let data = self.address(at(device, DATA));
        self.start_control(hw, device, Owner::Hub, setup, data);
        if let Op::ClearTt(_) = op {
            let dev = &mut self.store.devices[device];
            if let Ep0::Active(control) = &mut dev.ep0 {
                control.deadline = now.saturating_add(TT_NS);
            }
        }
    }

    /// The request a running hub is sent next. A buffer to clear goes before
    /// the ports' work, since an endpoint's recovery waits for it, but takes
    /// every other turn at most: devices that keep failing do not hold up the
    /// ports of their hub.
    fn running(hub: &mut HubState, now: u64) -> Option<(Op, Setup)> {
        // One translator for all ports (`MTT` 0): `wIndex` 1.
        let clear = hub
            .tt
            .iter()
            .flatten()
            .next()
            .map(|c| (Op::ClearTt(c.value), hub::clear_tt_buffer(c.value, 1)));
        if !hub.tt_sent && clear.is_some() {
            hub.tt_sent = true;
            return clear;
        }
        let port = Self::port_work(hub, now);
        hub.tt_sent = port.is_none() && clear.is_some();
        port.or(clear)
    }

    /// The next request for the hub's ports or itself.
    fn port_work(hub: &mut HubState, now: u64) -> Option<(Op, Setup)> {
        let port = hub.servicing;
        if let Some(at) = hub.clears.iter().position(|&f| f != 0) {
            let selector = core::mem::take(&mut hub.clears[at]);
            return Some((
                Op::Clear(port, selector),
                hub::clear_feature(port, selector),
            ));
        }
        if let Some(port) = lowest(&mut hub.disable_wanted) {
            return Some((
                Op::Disable(port),
                hub::clear_feature(port, feature::PORT_ENABLE),
            ));
        }
        if let Some(port) = lowest(&mut hub.warm_wanted) {
            return Some((
                Op::Warm(port),
                hub::set_port_feature(port, feature::BH_PORT_RESET),
            ));
        }
        if let Some(port) = lowest(&mut hub.power_wanted) {
            return Some((
                Op::Power(port),
                hub::set_port_feature(port, feature::PORT_POWER),
            ));
        }
        if let Some(port) = lowest(&mut hub.reset_wanted) {
            return Some((
                Op::Reset(port),
                hub::set_port_feature(port, feature::PORT_RESET),
            ));
        }
        // A port that is half read is read to its end first.
        if port != 0 && hub.dirty != 0 {
            return Some((Op::Status(port), hub::get_status(port)));
        }
        if hub.resetting != 0 && now >= hub.poll_at {
            hub.poll_at = now.saturating_add(POLL_NS);
            let port = hub.resetting.trailing_zeros() as u8;
            hub.servicing = port;
            return Some((Op::Status(port), hub::get_status(port)));
        }
        if hub.changed & 1 != 0 {
            return Some((Op::HubStatus, hub::get_status(0)));
        }
        if hub.changed != 0 {
            let port = hub.changed.trailing_zeros() as u8;
            hub.servicing = port;
            hub.seen = 0;
            return Some((Op::Status(port), hub::get_status(port)));
        }
        None
    }

    /// Puts a transfer on the hub's interrupt endpoint.
    fn queue_report(&mut self, hw: &mut impl Hw, device: usize, hub: &mut HubState) {
        let memory = self.controller.memory();
        let data = self.address(at(device, DATA) + REPORT);
        let dev = &mut self.store.devices[device];
        let Some(pipe) = dev.pipes.iter_mut().flatten().find(|p| p.dci == hub.dci) else {
            return;
        };
        let transfer = Trb {
            parameter: data,
            status: u32::from(hub.report_bytes),
            control: trb::NORMAL << trb::TYPE_SHIFT | IOC | ISP,
        };
        pipe.ring.push(hw, memory, &[transfer]);
        hub.queued = true;
        let slot = dev.slot;
        self.ring(hw, slot, hub.dci);
    }

    /// A transfer event of a hub's interrupt endpoint.
    pub(super) fn hub_report(
        &mut self,
        hw: &mut impl Hw,
        device: usize,
        event: u8,
        residual: u32,
        sink: Sink,
    ) {
        let now = hw.now();
        let Some(mut hub) = self.store.devices[device].hub else {
            return;
        };
        if !hub.queued {
            return;
        }
        if !matches!(event, code::SUCCESS | code::SHORT_PACKET) {
            self.hub_failed(hw, device, HubFault::Interrupt(event), sink);
            return;
        }
        hub.queued = false;
        hub.quiet_until = now.saturating_add(QUIET_NS);
        if hub.reports == 0 || now.saturating_sub(hub.reports_from) >= WINDOW_NS {
            hub.reports_from = now;
            hub.reports = 0;
        }
        hub.reports += 1;
        if hub.reports > REPORTS {
            self.hub_failed(hw, device, HubFault::Restless, sink);
            return;
        }
        let got = u32::from(hub.report_bytes).saturating_sub(residual);
        hw.acquire();
        let word = hw.load(at(device, DATA) + REPORT).to_le_bytes();
        let report = &word[..got.min(2) as usize];
        hub.changed |= hub::changed(report, hub.ports) & !hub.stuck;
        self.store.devices[device].hub = Some(hub);
    }

    /// A control transfer of a hub has ended.
    pub(super) fn hub_control(
        &mut self,
        hw: &mut impl Hw,
        device: usize,
        status: Status,
        bytes: u32,
        sink: Sink,
    ) {
        let Some(mut hub) = self.store.devices[device].hub else {
            return;
        };
        let Some(op) = hub.op.take() else {
            return;
        };
        if let Op::ClearTt(value) = op {
            // Not one of the failures that restart the hub: a hub that will
            // not do it is as it was before it was asked.
            if status != Status::Ok {
                hub.tt = [None; TT_CLEARS];
                hub.tt_off = true;
            } else if let Some(at) = hub.tt.iter().position(|c| c.is_some_and(|c| c.value == value))
                && let Some(clear) = &mut hub.tt[at]
            {
                if clear.other {
                    clear.other = false;
                    clear.value ^= hub::TT_IN;
                } else {
                    hub.tt[at] = None;
                }
            }
            self.store.devices[device].hub = Some(hub);
            // What waited for it goes on.
            self.dirty = true;
            return;
        }
        hw.acquire();
        let mut read = [0u8; 12];
        for (k, word) in read.chunks_mut(4).enumerate() {
            word.copy_from_slice(&hw.load(at(device, DATA) + 4 * k).to_le_bytes());
        }
        let got = &read[..(bytes as usize).min(read.len())];
        let needed = match op {
            Op::Descriptor => 7,
            Op::Status(_) | Op::HubStatus => 4,
            _ => 0,
        };
        if status != Status::Ok || got.len() < needed {
            hub.errors += 1;
            let errors = hub.errors;
            // What was to be done is asked again.
            match op {
                Op::Clear(_, selector) => {
                    if let Some(free) = hub.clears.iter_mut().find(|f| **f == 0) {
                        *free = selector;
                    }
                }
                Op::Disable(port) => hub.disable_wanted |= 1 << port,
                Op::Power(port) => hub.power_wanted |= 1 << port,
                Op::Warm(port) => hub.warm_wanted |= 1 << port,
                Op::Reset(port) => hub.reset_wanted |= 1 << port,
                _ => {}
            }
            self.store.devices[device].hub = Some(hub);
            // One that is not answered has taken 5 s: three of those a try
            // would never add up to the port's five in 60 s.
            if errors >= ERRORS || status == Status::Timeout {
                self.hub_failed(hw, device, HubFault::Request(status), sink);
            }
            return;
        }
        hub.errors = 0;
        let now = hw.now();
        let Some(path) = self.place_path(usize::from(self.store.devices[device].place)) else {
            return;
        };
        let mut over_current = false;
        match op {
            Op::Descriptor => {
                let Some(found) = Hub::parse(got, hub.super_speed) else {
                    self.store.devices[device].hub = Some(hub);
                    self.hub_failed(hw, device, HubFault::Descriptor, sink);
                    return;
                };
                hub.ports = found.ports;
                hub.think_time = if hub.high { found.think_time } else { 0 };
                hub.power_good_ns = u64::from(found.power_good_ms) * 1_000_000;
                hub.stage = Stage::Update;
                self.store.devices[device].hub = Some(hub);
                sink(BusEvent::Hub {
                    at: path,
                    note: HubNote::Ports {
                        used: found.ports,
                        said: found.said,
                    },
                });
                let lacking = (1..=found.ports)
                    .filter(|&port| path.child(port).and_then(|p| self.place_for(p)).is_none())
                    .count();
                if lacking > 0 {
                    sink(BusEvent::Hub {
                        at: path,
                        note: HubNote::NoPlaces,
                    });
                }
                return;
            }
            Op::Depth => hub.stage = Stage::Power(1),
            Op::PowerUp(port) => {
                hub.stage = if port < hub.ports {
                    Stage::Power(port + 1)
                } else {
                    Stage::Settling(now.saturating_add(hub.power_good_ns.max(DEBOUNCE_NS)))
                };
            }
            Op::Clear(..) | Op::Power(_) | Op::Disable(_) | Op::Warm(_) | Op::ClearTt(_) => {}
            Op::Reset(port) => {
                hub.resetting |= 1 << port;
                hub.reset_deadline = now.saturating_add(RESET_NS);
                hub.poll_at = now.saturating_add(POLL_NS);
            }
            Op::HubStatus => {
                hub.changed &= !1;
                if let Some((power, over, changed)) = hub::hub_status(got) {
                    for (set, selector) in [
                        (power, feature::C_HUB_LOCAL_POWER),
                        (changed, feature::C_HUB_OVER_CURRENT),
                    ] {
                        if set && let Some(free) = hub.clears.iter_mut().find(|f| **f == 0) {
                            *free = selector;
                            hub.servicing = 0;
                        }
                    }
                    if changed {
                        over_current = true;
                        sink(BusEvent::Hub {
                            at: path,
                            note: HubNote::OverCurrent,
                        });
                        if !over {
                            // It has taken the ports' power.
                            hub.power_wanted |= ((1u32 << (hub.ports + 1)) - 2) as u16;
                        }
                    }
                }
            }
            Op::Status(port) => {
                let Some(found) = PortStatus::parse(got, hub.super_speed) else {
                    self.store.devices[device].hub = Some(hub);
                    return;
                };
                let bit = 1u16 << port;
                for (set, flag) in [
                    (found.connection_changed(), SEEN_CONNECTION),
                    (found.enable_changed(), SEEN_ENABLE),
                    (found.over_current_changed(), SEEN_OVER_CURRENT),
                    (found.reset_done(), SEEN_RESET),
                ] {
                    hub.seen |= if set { flag } else { 0 };
                }
                if found.changes().next().is_some() {
                    hub.dirty += 1;
                    if hub.dirty > DIRTY {
                        // It will not clear: the port is given up.
                        hub.stuck |= bit;
                        hub.changed &= !bit;
                        hub.unscanned &= !bit;
                        hub.resetting &= !bit;
                        (hub.dirty, hub.seen) = (0, 0);
                        self.store.devices[device].hub = Some(hub);
                        if let Some(place) = path.child(port).and_then(|p| self.place_for(p)) {
                            self.place_failed(hw, place, PortFault::Stuck, sink);
                        }
                        return;
                    }
                    for (free, selector) in hub.clears.iter_mut().zip(found.changes()) {
                        *free = selector;
                    }
                } else {
                    let seen = core::mem::take(&mut hub.seen);
                    hub.dirty = 0;
                    hub.changed &= !bit;
                    hub.unscanned &= !bit;
                    self.store.devices[device].hub = Some(hub);
                    if hub.stuck & bit == 0 {
                        self.apply_status(hw, device, port, found, seen, sink);
                    }
                    return;
                }
            }
        }
        self.store.devices[device].hub = Some(hub);
        if over_current {
            // It counts against the hub's port, so that a hub that says it
            // without end is turned off.
            let place = usize::from(self.store.devices[device].place);
            self.failure(hw, place, sink);
        }
    }

    /// What a port of a hub says, with what changed, becomes what a port of
    /// the controller's would report.
    fn apply_status(
        &mut self,
        hw: &mut impl Hw,
        device: usize,
        port: u8,
        status: PortStatus,
        seen: u8,
        sink: Sink,
    ) {
        let bit = 1u16 << port;
        let parent = usize::from(self.store.devices[device].place);
        let Some(place) = self
            .place_path(parent)
            .and_then(|p| p.child(port))
            .and_then(|p| self.place_for(p))
        else {
            return;
        };
        let state = self.store.ports[place];
        let hub_super = self.store.devices[device].hub.is_some_and(|h| h.super_speed);
        if status.over_current() || seen & SEEN_OVER_CURRENT != 0 {
            if status.over_current() {
                if let Some(hub) = &mut self.store.devices[device].hub {
                    hub.resetting &= !bit;
                }
                self.place_failed(hw, place, PortFault::OverCurrent, sink);
                return;
            }
            // Over: the hub has taken the port's power.
            if !state.off
                && let Some(hub) = &mut self.store.devices[device].hub
            {
                hub.power_wanted |= bit;
            }
        }
        if hub_super && status.inactive() {
            // A reset of ours that left the link so is over.
            if let Some(hub) = &mut self.store.devices[device].hub {
                hub.resetting &= !bit;
            }
            // The warm reset is under way: nothing new to count.
            if status.resetting() {
                return;
            }
            // Only a warm reset leaves this link state (`USB3` 10.2); what
            // was there is gone, and comes back as new. Each counts, so that
            // a link that keeps falling is turned off.
            if state.present {
                self.place_disconnected(hw, place, sink);
            } else {
                self.failure(hw, place, sink);
            }
            if !self.store.ports[place].off
                && let Some(hub) = &mut self.store.devices[device].hub
            {
                hub.warm_wanted |= bit;
            }
            return;
        }
        if !status.connected() {
            if let Some(hub) = &mut self.store.devices[device].hub {
                hub.resetting &= !bit;
            }
            if state.present {
                self.place_disconnected(hw, place, sink);
            } else if state.off && state.empty_since == 0 {
                // The hub says the port is empty: the time it has to stay so
                // before the next device turns it on starts here.
                self.store.ports[place].empty_since = hw.now().max(1);
            }
            return;
        }
        let new = !state.present || seen & SEEN_CONNECTION != 0;
        if new {
            if state.present {
                self.place_disconnected(hw, place, sink);
            }
            self.place_connected(hw, place, false, sink);
            self.store.ports[place].not_before = hw.now().saturating_add(DEBOUNCE_NS);
        }
        let Some(hub) = self.store.devices[device].hub else {
            return;
        };
        let asked = hub.resetting & bit != 0;
        if status.resetting() || (asked && !status.enabled()) {
            return;
        }
        // A USB 2 port that is enabled without a reset being waited for, and
        // is not one that was: a reset that ended after it was given up. The
        // device is at the default address, so the port is disabled again.
        // A device that is listed, or being listed, was enabled by a reset
        // that was waited for, whatever changes its port shows.
        let live = self.store.devices.iter().any(|d| {
            matches!(d.life, Life::Ready | Life::Enumerating) && usize::from(d.place) == place
        });
        if !hub.super_speed
            && status.enabled()
            && !asked
            && !live
            && !self.store.ports[place].enabled
        {
            self.hub_disable(place);
            return;
        }
        let speed = match status.speed() {
            PortSpeed::Low => Speed::Low,
            PortSpeed::Full => Speed::Full,
            PortSpeed::High => Speed::High,
            PortSpeed::Super => Speed::Super,
        };
        // A USB 3 port enables itself; a USB 2 port only by a reset, which is
        // `xhci`'s to ask for.
        let enabled =
            status.enabled() && (asked || seen & SEEN_RESET != 0 || (hub.super_speed && new));
        if enabled {
            if let Some(hub) = &mut self.store.devices[device].hub {
                hub.resetting &= !bit;
            }
            let root = self.store.devices[device].port;
            let speed_id = self
                .controller
                .caps()
                .protocol(root)
                .map_or(0, |p| speed.id_in(p));
            self.place_enabled(hw, place, speed, speed_id);
        } else if seen & SEEN_ENABLE != 0 && !status.enabled() && state.listed_at != 0 {
            self.place_failed(hw, place, PortFault::Disabled, sink);
        }
    }
}
