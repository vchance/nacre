//! Devices and their transfers: what the program that serves class drivers
//! uses (`docs/design-usb.md` 2.4, 4.2, stage U3).
//!
//! [`Bus`] takes a started [`Controller`] and a [`Store`] that the caller
//! keeps, enumerates what is plugged in into a list of devices, and moves data
//! for [sessions](Bus::open). A program calls [`Bus::poll`] after each
//! interrupt, and again no later than [`Bus::next_deadline`].
//!
//! # Names that do not return
//!
//! A [`DeviceId`] and a [`SessionId`] carry a generation from one counter of
//! the [`Store`]. A device that is pulled, reset or enumerated again is a new
//! device: its sessions end, and nothing that names the old one reaches it.
//!
//! # Every request is answered once
//!
//! A request that [`Bus::submit`] took ends in exactly one
//! [`BusEvent::Done`], also when the device is pulled, which a controller need
//! not answer (QEMU's never does).
//!
//! # Buffers
//!
//! A session's data is in a [`Region`], DMA memory of the program's that it
//! gives to [`Bus::open`]. It comes back only in a [`BusEvent::Released`],
//! after the controller can no longer write to it: its endpoints are stopped,
//! its slot is disabled or the controller is halted. A region is not `Copy`,
//! so a program cannot use one that it has given away.
//!
//! # The order of commands
//!
//! One command at a time for a device, so that its one input context is free
//! when the next is written; Disable Slot only when nothing else of the slot is
//! outstanding (4.6.4). Only one device is between a port reset and its address
//! at a time: at the default address two would both answer.

mod device;
mod enumerate;
mod hub;
mod requests;

use nacre_usb::bind::{Bindings, Grant, Kind, Named, PortPath};
use nacre_usb::filter::Session;
use nacre_usb::request::Setup;

use crate::controller::{Controller, Dead, Event};
use crate::ports::{MAX_PORTS, PortEvent, PortFault, Speed};
use crate::{Failed, Halted, Hw, MEMORY_BYTES};

use device::Device;
use enumerate::Enumeration;
pub use hub::{BEHIND_HUBS, HubFault, HubNote};

/// Devices at once (`docs/design-usb.md` 6.2).
pub const MAX_DEVICES: usize = 16;
/// Sessions at once; the program allows fewer.
pub const MAX_SESSIONS: usize = 8;
/// Requests of one session that may be unanswered (6.2).
pub const SESSION_REQUESTS: usize = 32;
/// Ports of hubs that are known at once, at most.
const HUB_PLACES: usize = 64;
/// The places a device may be: the controller's ports, then the ports of hubs.
const ROOT_PLACES: usize = MAX_PORTS as usize;
const PLACES: usize = ROOT_PLACES + HUB_PLACES;
/// Requests of all sessions.
const REQUESTS: usize = MAX_SESSIONS * SESSION_REQUESTS;
/// Pages of one device: its context, the input context, the buffer of
/// enumeration's control transfers, the ring of endpoint 0 and those of its
/// endpoints.
const DEVICE_PAGES: usize = 4 + device::PIPES;
/// The shared memory a [`Bus`] needs: the controller's, then 40 KiB a device.
pub const BUS_MEMORY_BYTES: usize = MEMORY_BYTES + MAX_DEVICES * DEVICE_PAGES * 4096;
/// Events of the ring taken in one look, and what such a look reports at most.
const BATCH_RING: usize = 64;
const BATCH: usize = BATCH_RING + crate::ring::MAX_COMMANDS + 2 * MAX_PORTS as usize;
/// Failures and returns of one port that turn it off, and the time in which
/// (6.3).
const FAILURES: usize = 5;
const FAILURE_NS: u64 = 60_000_000_000;
/// A device that was listed for this long and then left was taken out, not
/// failing: that departure is not counted.
const HELD_NS: u64 = 2_000_000_000;
/// A port that is off and was empty for this long is taken up again by the
/// next connection. A device that drops off and returns by itself is back
/// sooner, and so is one that was there all along on a port turned off just
/// after the bus started, after up to three warm resets.
pub const EMPTY_NS: u64 = 3_000_000_000;
/// A device that stays long enough to be no failure may still come and go for
/// ever: one port lists this many connections in this time, and no more.
pub const LISTINGS: u8 = 30;
pub const LISTINGS_NS: u64 = 600_000_000_000;
/// Resets that [`Bus::open`] starts at one port, at most, and the time in
/// which.
pub const REOPENS: usize = 5;
pub const REOPEN_NS: u64 = FAILURE_NS;

/// A device: where it is, and which of the devices that were there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceId {
    /// The controller's port, from 1.
    pub port: u8,
    /// The hubs' ports from there, as a route string; 0 on the port itself.
    pub route: u32,
    /// Never used twice.
    pub generation: u32,
}

/// An open session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionId {
    index: u8,
    generation: u32,
}

/// Memory for a session's data: below 4 GiB, mapped for the controller.
#[derive(Debug, PartialEq, Eq)]
pub struct Region {
    base: u64,
    bytes: u32,
}

impl Region {
    /// `bytes` of memory that the controller sees at `base`. `None` if empty
    /// or not below 4 GiB.
    pub fn new(base: u64, bytes: u32) -> Option<Region> {
        let end = base.checked_add(u64::from(bytes))?;
        (bytes > 0 && base > 0 && end <= 1 << 32).then_some(Region { base, bytes })
    }

    /// Where the controller sees it.
    pub fn base(&self) -> u64 {
        self.base
    }

    /// How long it is.
    pub fn bytes(&self) -> u32 {
        self.bytes
    }
}

/// What a class driver asks. `offset` and `length` are in the session's
/// region, a length at most 64 KiB. `limit_ns` is how long it may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    /// A control transfer, if the filter allows it, its data at `offset`; it
    /// may take 5 s from when it is put on endpoint 0, which is after those
    /// asked before it. `SET_INTERFACE` moves the endpoints with it.
    Control {
        /// The setup packet.
        setup: Setup,
        /// Where its data stage is.
        offset: u32,
    },
    /// Device to host, on a bulk or interrupt endpoint.
    In {
        /// Endpoint address.
        endpoint: u8,
        /// Where the data goes.
        offset: u32,
        /// How much at most.
        length: u32,
        /// `None`: for as long as it takes; it can be cancelled.
        limit_ns: Option<u64>,
    },
    /// Host to device.
    Out {
        /// Endpoint address.
        endpoint: u8,
        /// Where the data is.
        offset: u32,
        /// How much.
        length: u32,
        /// How long it may take.
        limit_ns: u64,
    },
    /// Clears a halt on both sides: the controller's endpoint and the
    /// device's. What is queued on the endpoint is cancelled.
    Clear {
        /// Endpoint address.
        endpoint: u8,
    },
    /// Cancels what is queued on an endpoint, 0 for the session's control
    /// transfers.
    Cancel {
        /// Endpoint address.
        endpoint: u8,
    },
}

/// How a request ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Done. A transfer may have moved less than was asked.
    Ok,
    /// The device stalled. A bulk or interrupt endpoint is halted until a
    /// [`Request::Clear`].
    Stall,
    /// The device sent more than there was room for; halted.
    Babble,
    /// The bus failed: no answer, bad CRC; halted.
    Transaction,
    /// Another completion code; halted.
    Failed(u8),
    /// Cancelled, or queued behind one that failed.
    Cancelled,
    /// Its time ran out.
    Timeout,
    /// The device or the session is gone.
    Gone,
    /// The controller was given up.
    Lost,
}

/// Why [`Bus::submit`] or [`Bus::open`] did not take something.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// No such session or device: it may have gone.
    NoSession,
    /// Not of this grant, or the filter does not allow it.
    NotAllowed,
    /// The endpoint is halted.
    Halted,
    /// The endpoint is being stopped, cleared or selected: ask again.
    Busy,
    /// 32 requests are unanswered, or there is no room for a session.
    Full,
    /// Outside the region, or longer than 64 KiB.
    Range,
    /// The controller was given up.
    Dead,
}

/// Why a port's device is not in the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The port itself.
    Port(PortFault),
    /// A speed there is no rule for.
    Speed,
    /// No device slot, or no place in the store.
    NoRoom,
    /// A command failed or was not answered; its completion code, 0 if none.
    Command(u8),
    /// A transfer of enumeration failed.
    Transfer(Status),
    /// Its descriptors were refused.
    Descriptors(nacre_usb::descriptor::Error),
}

/// What happened.
#[derive(Debug, PartialEq, Eq)]
pub enum BusEvent {
    /// A device was enumerated and is configured. [`Bus::device`] has it.
    Added(DeviceId),
    /// It is gone, or is being enumerated anew.
    Removed(DeviceId),
    /// A port's device could not be enumerated, after the retries.
    Failed {
        /// The port.
        port: PortPath,
        /// Why, the last time.
        why: Failure,
    },
    /// Five failures or returns in 60 s: the port is left alone until
    /// [`Bus::allow_port`], or until it has been empty for 3 s and something
    /// is connected again.
    PortOff(PortPath),
    /// A port that was off has a new connection and is taken up again.
    PortOn(PortPath),
    /// Something of a hub.
    Hub {
        /// Where the hub is.
        at: PortPath,
        /// What.
        note: HubNote,
    },
    /// A request's one answer.
    Done {
        /// Whose.
        session: SessionId,
        /// The caller's name for it.
        tag: u64,
        /// How it ended.
        status: Status,
        /// Bytes moved, never more than were asked.
        bytes: u32,
    },
    /// The session has ended; its requests were answered before.
    SessionGone(SessionId),
    /// The controller can no longer write to a session's region.
    Released(Region),
}

/// What enumeration found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Its speed.
    pub speed: nacre_usb::Speed,
    /// The device descriptor.
    pub descriptor: nacre_usb::descriptor::Device,
    /// What is made of each interface of the configuration that was set.
    pub bindings: Option<Bindings>,
    /// The value of that configuration; 0 if none was set.
    pub configuration: u8,
    /// Refused configurations, settings with a fault and rules it breaks, in
    /// one count: a device can have hundreds, which are not a line of a log
    /// each.
    pub faults: u16,
    /// The port was reset, and the device then described itself otherwise
    /// than before. The grants of before have ended either way.
    pub changed: bool,
}

/// What happened to sessions when the controller was stopped.
pub struct Stopped<'s> {
    store: &'s mut Store,
}

impl Stopped<'_> {
    /// Gives every region back: a halted controller writes nowhere.
    pub fn release(self, _proof: &Halted, mut sink: impl FnMut(BusEvent)) {
        self.store.release_all(&mut sink);
    }
}

#[derive(Debug)]
struct SessionState {
    generation: u32,
    /// The device's place in the store.
    device: u8,
    /// Which of its grants.
    grant: u8,
    region: Option<Region>,
    /// Being ended: answered, then released.
    closing: bool,
    /// Its device is gone.
    gone: bool,
}

#[derive(Clone, Copy)]
struct PortState {
    /// A device is there; `Some(true)` once the port is enabled.
    present: bool,
    enabled: bool,
    speed: Speed,
    speed_id: u8,
    /// When the port was enabled: USB 2 gives the device 10 ms (USB 2.0
    /// 7.1.7.5).
    ready_at: u64,
    /// Waits for its turn to be enumerated.
    want: bool,
    /// Reset it first, whatever its bus: it was used.
    reset_needed: bool,
    attempts: u8,
    off: bool,
    failures: [u64; FAILURES],
    /// Connections since the bus started.
    connections: u32,
    /// The connection last listed, those listed since `listings_from`, and
    /// that time.
    listed: u32,
    listings: u8,
    listings_from: u64,
    /// The program reset the device, which the next poll counts.
    reset: bool,
    /// When the port's device was listed; 0: none is.
    listed_at: u64,
    /// Since when a port that is off has had nothing connected; 0: not seen
    /// empty.
    empty_since: u64,
    /// When [`Bus::open`] reset the port's device, the latest last.
    reopens: [u64; REOPENS],
    /// One whose time the next poll is to note.
    reopened: bool,
    /// `REOPENS` within `REOPEN_NS`: `open` starts no more for now.
    limited: bool,
    /// A digest of what the device at the port said of itself when it was
    /// last listed; 0: none.
    described: u64,
    /// A port of a hub: its [`PortPath::word`]; 0 for a port of the
    /// controller, whose number is its place, and for a place nobody has.
    word: u32,
    /// Not to be enumerated before: a connection on a hub settles.
    not_before: u64,
}

impl PortState {
    const NONE: PortState = PortState {
        present: false,
        enabled: false,
        speed: Speed::Unknown,
        speed_id: 0,
        ready_at: 0,
        want: false,
        reset_needed: false,
        attempts: 0,
        off: false,
        failures: [0; FAILURES],
        connections: 0,
        listed: 0,
        listings: 0,
        listings_from: 0,
        reset: false,
        listed_at: 0,
        empty_since: 0,
        reopens: [0; REOPENS],
        reopened: false,
        limited: false,
        described: 0,
        word: 0,
        not_before: 0,
    };
}

/// The state of a [`Bus`], which the caller keeps: about 57 KiB, too much for a
/// stack. [`Store::new`] is `const`, so it can be a static.
pub struct Store {
    generation: u32,
    sequence: u64,
    devices: [Device; MAX_DEVICES],
    sessions: [Option<SessionState>; MAX_SESSIONS],
    requests: [Option<requests::Slot>; REQUESTS],
    ports: [PortState; PLACES],
    /// The time of the last poll.
    now: u64,
    /// The place enumerated last: the next one after it has its turn.
    turn: u8,
    work: Enumeration,
    batch: [Option<Event>; BATCH],
}

impl Default for Store {
    fn default() -> Self {
        Store::new()
    }
}

impl Store {
    /// An empty store.
    pub const fn new() -> Store {
        Store {
            generation: 0,
            sequence: 0,
            devices: [const { Device::FREE }; MAX_DEVICES],
            sessions: [const { None }; MAX_SESSIONS],
            requests: [const { None }; REQUESTS],
            ports: [PortState::NONE; PLACES],
            now: 0,
            turn: 0,
            work: Enumeration::IDLE,
            batch: [None; BATCH],
        }
    }

    fn next_generation(&mut self) -> u32 {
        // 2^32 devices and sessions: not in this boot.
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    /// Everything but the generation counter.
    fn clear(&mut self) {
        for device in &mut self.devices {
            *device = Device::FREE;
        }
        self.sessions = [const { None }; MAX_SESSIONS];
        self.requests = [const { None }; REQUESTS];
        self.ports = [PortState::NONE; PLACES];
        self.now = 0;
        self.work = Enumeration::IDLE;
    }

    fn release_all(&mut self, sink: &mut dyn FnMut(BusEvent)) {
        for session in &mut self.sessions {
            if let Some(region) = session.take().and_then(|s| s.region) {
                sink(BusEvent::Released(region));
            }
        }
    }
}

/// The driver over a started controller. See the module.
pub struct Bus<'s> {
    controller: Controller,
    store: &'s mut Store,
    named: Named,
    /// Something was asked that the next poll is to start.
    dirty: bool,
    /// The ports have been looked at: there has been a poll.
    looked: bool,
}

type Sink<'a> = &'a mut dyn FnMut(BusEvent);

impl<'s> Bus<'s> {
    /// `controller` was started with [`BUS_MEMORY_BYTES`] of memory, which must
    /// lie below 4 GiB (else the controller comes back), as must the
    /// scratchpads. `named` are the ports of the boot options.
    ///
    /// A store that still holds regions of an earlier bus forgets them: they
    /// are lost, not reused.
    // The controller is large and comes back whole.
    #[allow(clippy::result_large_err)]
    pub fn new(
        controller: Controller,
        store: &'s mut Store,
        named: Named,
    ) -> Result<Bus<'s>, Controller> {
        if controller
            .memory()
            .checked_add(BUS_MEMORY_BYTES as u64)
            .is_none_or(|end| end > 1 << 32)
        {
            return Err(controller);
        }
        store.clear();
        Ok(Bus {
            controller,
            store,
            named,
            dirty: true,
            looked: false,
        })
    }

    /// The controller, to read its counts and ports.
    pub fn controller(&self) -> &Controller {
        &self.controller
    }

    /// The devices that are enumerated.
    pub fn devices(&self) -> impl Iterator<Item = (DeviceId, &DeviceInfo)> {
        self.store.devices.iter().filter_map(Device::listed)
    }

    /// One of them.
    pub fn device(&self, id: DeviceId) -> Option<&DeviceInfo> {
        self.devices().find(|&(d, _)| d == id).map(|(_, info)| info)
    }

    /// The grant of `interface` of a device, if it has one that can be opened.
    pub fn grant(&self, id: DeviceId, interface: u8) -> Option<&Grant> {
        let at = self.find(id)?;
        let sessions = &self.store.devices[at].grants;
        sessions
            .iter()
            .flatten()
            .map(Session::grant)
            .find(|g| g.interface() == interface)
    }

    fn find(&self, id: DeviceId) -> Option<usize> {
        self.store
            .devices
            .iter()
            .position(|d| d.listed().is_some_and(|(have, _)| have == id))
    }

    /// Opens a session on the grant of `interface`. The region comes back if it
    /// is refused.
    ///
    /// A grant whose earlier session asked anything opens only after a port
    /// reset, so that nothing of that session reaches the new one: such a call
    /// is refused [`Refused::NoSession`] and resets the device, which comes
    /// back as [`BusEvent::Added`] under a new name. A call that would fail
    /// for another reason resets nothing.
    ///
    /// The reset would end every session of the device, so while another of
    /// them is open such a call is refused [`Refused::Busy`] instead. And a
    /// port is reset for this 5 times in 60 s at most; then the call is
    /// refused `Busy` until the first of those is 60 s old.
    ///
    /// The program passes `Busy` on: whoever starts class drivers asks again
    /// later, backing off as for a driver that fails. A driver that has to be
    /// restarted beside one that keeps running gets its grant again only when
    /// that one's session ends too, which root can bring about by restarting
    /// both.
    pub fn open(
        &mut self,
        id: DeviceId,
        interface: u8,
        region: Region,
    ) -> Result<SessionId, (Refused, Region)> {
        if self.controller.dead().is_some() {
            return Err((Refused::Dead, region));
        }
        let Some(device) = self.find(id) else {
            return Err((Refused::NoSession, region));
        };
        let Some(grant) = self.store.devices[device].grants.iter().position(|g| {
            g.as_ref()
                .is_some_and(|g| g.grant().interface() == interface)
        }) else {
            return Err((Refused::NotAllowed, region));
        };
        // A hub is nobody's but the bus's.
        if self.store.devices[device].grants[grant]
            .as_ref()
            .is_some_and(|g| g.grant().kind() == Kind::Hub)
        {
            return Err((Refused::NotAllowed, region));
        }
        let held =
            self.store.sessions.iter().flatten().any(|s| {
                usize::from(s.device) == device && usize::from(s.grant) == grant && !s.gone
            });
        if held {
            return Err((Refused::Busy, region));
        }
        let Some(index) = self.store.sessions.iter().position(Option::is_none) else {
            return Err((Refused::Full, region));
        };
        // What an earlier session left in the device is not handed on.
        if self.store.devices[device].used & 1 << grant != 0 {
            let others = self
                .store
                .sessions
                .iter()
                .flatten()
                .any(|s| usize::from(s.device) == device && !s.gone);
            let place = usize::from(self.store.devices[device].place);
            if others || self.store.ports[place].limited {
                return Err((Refused::Busy, region));
            }
            self.store.ports[place].reopened = true;
            self.again(id);
            return Err((Refused::NoSession, region));
        }
        let generation = self.store.next_generation();
        self.store.sessions[index] = Some(SessionState {
            generation,
            device: device as u8,
            grant: grant as u8,
            region: Some(region),
            closing: false,
            gone: false,
        });
        Ok(SessionId {
            index: index as u8,
            generation,
        })
    }

    /// The session's place, if it is open and not ending.
    fn session(&self, id: SessionId) -> Option<usize> {
        let at = usize::from(id.index);
        let state = self.store.sessions.get(at)?.as_ref()?;
        (state.generation == id.generation && !state.closing && !state.gone).then_some(at)
    }

    /// Ends a session: what it asked is answered [`Status::Cancelled`], then
    /// [`BusEvent::Released`] and [`BusEvent::SessionGone`] come, from
    /// [`Bus::poll`]. With the controller answering commands, both come within
    /// 30 s, whatever the device does. If the controller will not disable the
    /// device's slot, only `SessionGone` comes, and the region is kept until
    /// the controller is halted.
    pub fn close(&mut self, id: SessionId) {
        if let Some(at) = self.session(id)
            && let Some(state) = &mut self.store.sessions[at]
        {
            state.closing = true;
            self.dirty = true;
        }
    }

    /// Resets a device's port, which counts as a failure of the port: it goes,
    /// its sessions end, and it is enumerated anew under a new name.
    pub fn reset_device(&mut self, id: DeviceId) -> bool {
        let place = self.find(id).map(|at| usize::from(self.store.devices[at].place));
        let found = self.again(id);
        if found && let Some(place) = place {
            self.store.ports[place].reset = true;
        }
        found
    }

    /// [`Bus::reset_device`] that counts nothing.
    fn again(&mut self, id: DeviceId) -> bool {
        let Some(at) = self.find(id) else {
            return false;
        };
        self.store.devices[at].remove(true);
        self.dirty = true;
        true
    }

    /// The port path `usb-net=` named, for a program that learns it only
    /// after [`Bus::new`]. It holds for the listings that follow, so a program
    /// calls this before its first [`Bus::poll`].
    pub fn name_net(&mut self, path: Option<PortPath>) {
        self.named.net = path;
    }

    /// The same for the port path `usb-mouse=` named.
    pub fn name_mouse(&mut self, path: Option<PortPath>) {
        self.named.mouse = path;
    }

    /// The same for the port path of the keyboard, which may change while the
    /// bus runs ([`Bus::look_again_at`]).
    pub fn name_keyboard(&mut self, path: Option<PortPath>) {
        self.named.keyboard = path;
    }

    /// Enumerates the device at the place of `word` anew, so that what is
    /// named now holds for it. It goes under a new name on the same
    /// connection, its sessions end, and nothing is counted against its port.
    pub fn look_again_at(&mut self, word: u32) {
        let found = self.devices().map(|(id, _)| id).find(|id| u32::from(id.port) | id.route << 8 == word);
        if let Some(id) = found {
            self.again(id);
        }
    }

    /// The place of a port path's word: a controller's port is its number.
    fn place_of(&self, word: u32) -> Option<usize> {
        if word == 0 {
            None
        } else if word <= ROOT_PLACES as u32 {
            Some(word as usize - 1)
        } else {
            (ROOT_PLACES..PLACES).find(|&n| self.store.ports[n].word == word)
        }
    }

    /// Where a place is.
    fn place_path(&self, place: usize) -> Option<PortPath> {
        if place < ROOT_PLACES {
            PortPath::root(place as u8 + 1)
        } else {
            PortPath::from_word(self.store.ports.get(place)?.word)
        }
    }

    /// The controller's port above a place.
    fn root_of(&self, place: usize) -> u8 {
        self.place_path(place).map_or(0, |p| p.root_port())
    }

    /// How many connections a port has had, from 1: a device under a new name
    /// on the same connection is the one that was there. The port is named by
    /// its number or, behind a hub, by [`PortPath::word`].
    pub fn connections(&self, port: impl Into<u32>) -> u32 {
        self.place_of(port.into())
            .map_or(0, |at| self.store.ports[at].connections)
    }

    /// The ports of the devices whose slot the controller would not disable,
    /// port 1 in bit 0. Such a device's memory is the controller's until it is
    /// halted, so end the program and have it reset.
    pub fn quarantined(&self) -> u64 {
        let held = self.store.devices.iter().filter(|d| d.life == device::Life::Quarantined);
        held.filter(|d| (1..=64).contains(&d.port)).fold(0, |ports, d| ports | 1 << (d.port - 1))
    }

    /// Takes up a port that was turned off.
    pub fn allow_port(&mut self, port: impl Into<u32>) {
        let Some(place) = self.place_of(port.into()) else {
            return;
        };
        let state = &mut self.store.ports[place];
        if state.off {
            state.empty_since = 0;
            state.off = false;
            state.attempts = 0;
            state.failures = [0; FAILURES];
            state.listings = 0;
            state.want = state.present;
            state.reset_needed = true;
            state.enabled = false;
            self.dirty = true;
        }
    }

    /// Turns a port off: its device goes, with all behind it if it is a hub,
    /// and nothing at it is enumerated until [`Bus::allow_port`], or a new
    /// connection after the port has been empty. The port is named as for
    /// [`Bus::connections`]; one of a hub that is not there yet may be named.
    /// `false`: there is no such port.
    pub fn port_off(&mut self, hw: &mut impl Hw, port: impl Into<u32>) -> bool {
        let now = hw.now();
        let word = port.into();
        let place = self.place_of(word).or_else(|| {
            let path = PortPath::from_word(word)?;
            path.parent()?;
            self.place_for(path)
        });
        let Some(place) = place else {
            return false;
        };
        let state = &mut self.store.ports[place];
        state.off = true;
        state.want = false;
        state.enabled = false;
        // A hub's port is empty when its hub has said so: not one whose hub is
        // away or has not read it. One of the controller's says nothing before
        // the first look, which starts its time (`Bus::poll`).
        let present = state.present;
        let empty = !present && if place < ROOT_PLACES { self.looked } else { self.seen_empty(place) };
        self.store.ports[place].empty_since = if empty { now.max(1) } else { 0 };
        self.disable_place(hw, place);
        self.gone(place);
        self.dirty = true;
        true
    }

    pub(super) fn disable_place(&mut self, hw: &mut impl Hw, place: usize) {
        if place < ROOT_PLACES {
            self.controller.disable_port(hw, place as u8 + 1);
        } else {
            self.hub_disable(place);
        }
    }

    /// The controller's port under which a device is being listed or waits to
    /// be, or a hub's ports are still being looked at; `None` when nothing is
    /// left to list.
    pub fn listing_port(&self) -> Option<u8> {
        if let Some(place) = self.store.work.current_place().or_else(|| self.wanting()) {
            return Some(self.root_of(place));
        }
        // Also one that waits for a port to be disabled, or for its time.
        let waiting = self.store.ports.iter().position(|p| p.want && p.present && !p.off);
        if let Some(place) = waiting {
            return Some(self.root_of(place));
        }
        self.store
            .devices
            .iter()
            .find(|d| d.life == device::Life::Ready && d.hub.is_some_and(|h| h.busy()))
            .map(|d| d.port)
    }

    /// Whether a port is off, named as for [`Bus::connections`].
    pub fn port_is_off(&self, port: impl Into<u32>) -> bool {
        self.place_of(port.into())
            .is_some_and(|at| self.store.ports[at].off)
    }

    /// Takes the controller's events, keeps the time limits and moves on what
    /// waits. `Ok(true)`: call again. After an `Err`, [`Bus::abandon`].
    pub fn poll(&mut self, hw: &mut impl Hw, mut sink: impl FnMut(BusEvent)) -> Result<bool, Dead> {
        self.dirty = false;
        self.store.now = hw.now();
        self.count_reopens(self.store.now);
        if !core::mem::replace(&mut self.looked, true) {
            // Turned off before anything was looked at: what is there is told
            // within the time an empty port takes to be taken up again.
            for state in &mut self.store.ports[..ROOT_PLACES] {
                if state.off && state.empty_since == 0 {
                    state.empty_since = self.store.now.max(1);
                }
            }
        }
        for place in 0..PLACES {
            if core::mem::take(&mut self.store.ports[place].reset) {
                self.failure(hw, place, &mut sink);
            }
        }
        // The controller's sink cannot reach the rest of the bus: its events
        // are taken a batch at a time, which holds all that one look reports.
        let mut more = true;
        let mut rounds = 0;
        while more && rounds < 16 {
            rounds += 1;
            let mut count = 0;
            let batch = &mut self.store.batch;
            more = self.controller.poll_up_to(hw, BATCH_RING, |event| {
                if let Some(place) = batch.get_mut(count) {
                    *place = Some(event);
                    count += 1;
                }
            })?;
            for at in 0..count {
                if let Some(event) = self.store.batch[at].take() {
                    self.event(hw, event, &mut sink);
                }
            }
        }
        self.pump(hw, &mut sink);
        match self.controller.dead() {
            Some(dead) => Err(dead),
            None => Ok(more),
        }
    }

    /// Notes the resets that [`Bus::open`] has started, and lifts a limit
    /// whose time is over.
    fn count_reopens(&mut self, now: u64) {
        for state in &mut self.store.ports {
            if core::mem::take(&mut state.reopened) {
                state.reopens.rotate_left(1);
                state.reopens[REOPENS - 1] = now.max(1);
            }
            let oldest = state.reopens[0];
            state.limited = oldest != 0 && now.saturating_sub(oldest) < REOPEN_NS;
        }
    }

    fn event(&mut self, hw: &mut impl Hw, event: Event, sink: Sink) {
        match event {
            Event::Transfer(words) => self.transfer_event(hw, words, sink),
            Event::Command {
                ticket,
                command,
                outcome,
            } => self.command_event(hw, ticket, command, outcome, sink),
            Event::Port(event) => self.port_event(hw, event, sink),
        }
    }

    fn port_event(&mut self, hw: &mut impl Hw, event: PortEvent, sink: Sink) {
        let number = match event {
            PortEvent::Connected { port, .. }
            | PortEvent::Enabled { port, .. }
            | PortEvent::Disconnected { port }
            | PortEvent::Failed { port, .. } => port,
        };
        if number == 0 || number > MAX_PORTS {
            return;
        }
        let place = usize::from(number) - 1;
        match event {
            PortEvent::Connected { again, .. } => self.place_connected(hw, place, again, sink),
            PortEvent::Enabled {
                speed, speed_id, ..
            } => self.place_enabled(hw, place, speed, speed_id),
            PortEvent::Disconnected { .. } => self.place_disconnected(hw, place, sink),
            PortEvent::Failed { fault, .. } => self.place_failed(hw, place, fault, sink),
        }
    }

    /// Something is connected at a port, of the controller or of a hub.
    fn place_connected(&mut self, hw: &mut impl Hw, place: usize, again: bool, sink: Sink) {
        let now = hw.now();
        let Some(path) = self.place_path(place) else {
            return;
        };
        let state = &mut self.store.ports[place];
        if again && state.connections != 0 {
            // The same connection, listed once more: the listing is counted,
            // so that a link that never holds is bounded.
            state.listed = 0;
        } else {
            state.connections = state.connections.wrapping_add(1);
        }
        if !again && state.off && state.empty_since != 0 && now.saturating_sub(state.empty_since) >= EMPTY_NS {
            state.off = false;
            state.failures = [0; FAILURES];
            state.listings = 0;
            state.reset_needed = false;
            sink(BusEvent::PortOn(path));
        }
        state.empty_since = 0;
        state.present = true;
        state.enabled = false;
        state.attempts = 0;
        state.described = 0;
        state.want = !state.off;
        state.not_before = 0;
        // Another device, perhaps: it starts anew.
        state.reopens = [0; REOPENS];
        state.limited = false;
    }

    /// A port's device is in the default state, at this speed.
    fn place_enabled(&mut self, hw: &mut impl Hw, place: usize, speed: Speed, speed_id: u8) {
        let now = hw.now();
        let state = &mut self.store.ports[place];
        state.present = true;
        state.enabled = true;
        state.speed = speed;
        state.speed_id = speed_id;
        let two = matches!(speed, Speed::Low | Speed::Full | Speed::High);
        state.ready_at = now.saturating_add(if two { RECOVERY_NS } else { 0 });
        self.enabled(place);
    }

    fn place_disconnected(&mut self, hw: &mut impl Hw, place: usize, sink: Sink) {
        let now = hw.now();
        let state = &mut self.store.ports[place];
        let held = state.listed_at != 0 && now.saturating_sub(state.listed_at) >= HELD_NS;
        if state.off {
            state.empty_since = now.max(1);
        }
        state.present = false;
        state.enabled = false;
        state.want = false;
        state.described = 0;
        self.gone(place);
        if !held {
            self.failure(hw, place, sink);
        }
    }

    fn place_failed(&mut self, hw: &mut impl Hw, place: usize, fault: PortFault, sink: Sink) {
        let Some(path) = self.place_path(place) else {
            return;
        };
        let state = &mut self.store.ports[place];
        state.want = false;
        state.enabled = false;
        // One that is off already has been said to be.
        if !state.off {
            sink(BusEvent::Failed {
                port: path,
                why: Failure::Port(fault),
            });
        }
        // A hub's port that is given up is left disabled.
        if place >= ROOT_PLACES {
            self.disable_place(hw, place);
        }
        self.gone(place);
        self.failure(hw, place, sink);
    }

    /// Counts a failure or a return of a port; five in 60 s turn it off.
    fn failure(&mut self, hw: &mut impl Hw, place: usize, sink: Sink) {
        let now = hw.now();
        let state = &mut self.store.ports[place];
        if state.off {
            return;
        }
        state.failures.rotate_left(1);
        state.failures[FAILURES - 1] = now.max(1);
        let oldest = state.failures[0];
        if oldest != 0 && now.saturating_sub(oldest) < FAILURE_NS {
            self.off_by_itself(hw, place, sink);
        }
    }

    /// A port that misbehaved: off, and said so. One that is empty already may
    /// take what is connected later.
    fn off_by_itself(&mut self, hw: &mut impl Hw, place: usize, sink: Sink) {
        let now = hw.now();
        let Some(path) = self.place_path(place) else {
            return;
        };
        let state = &mut self.store.ports[place];
        state.off = true;
        state.want = false;
        state.enabled = false;
        if !state.present {
            state.empty_since = now.max(1);
        }
        self.disable_place(hw, place);
        sink(BusEvent::PortOff(path));
        self.gone(place);
    }

    /// Counts a listing of a connection that was not listed before. `false`:
    /// too many, and the port is off.
    pub(super) fn listing(&mut self, hw: &mut impl Hw, place: usize, sink: Sink) -> bool {
        let now = hw.now();
        let state = &mut self.store.ports[place];
        if state.listed == state.connections {
            return true;
        }
        state.listed = state.connections;
        if state.listings == 0 || now.saturating_sub(state.listings_from) >= LISTINGS_NS {
            state.listings = 0;
            state.listings_from = now;
        }
        state.listings += 1;
        if state.listings > LISTINGS {
            self.off_by_itself(hw, place, sink);
            return false;
        }
        true
    }

    /// The next time [`Bus::poll`] has something to do without an interrupt; 0
    /// if something waits to be started.
    pub fn next_deadline(&self) -> Option<u64> {
        if self.controller.dead().is_some() {
            return None;
        }
        if self.dirty {
            return Some(0);
        }
        let requests = self.store.requests.iter().flatten();
        let devices = self.store.devices.iter();
        let limits = self.store.ports.iter().filter(|p| p.limited);
        let settling = self.store.ports.iter().filter(|p| p.want && p.present && !p.off && p.not_before > self.store.now);
        let hubs = self.store.devices.iter().filter(|d| d.life == device::Life::Ready);
        requests
            .filter_map(|s| s.deadline(&self.store.devices))
            .chain(limits.map(|p| p.reopens[0].saturating_add(REOPEN_NS)))
            .chain(settling.map(|p| p.not_before))
            .chain(hubs.filter_map(|d| d.hub.and_then(|h| h.deadline())))
            .chain(devices.filter_map(Device::deadline))
            .chain(self.store.work.deadline(&self.store.ports))
            .chain(self.controller.next_deadline())
            .min()
    }

    /// After the controller was given up: answers every request
    /// [`Status::Lost`] and ends every session. The regions stay with what is
    /// returned until the controller is halted.
    pub fn abandon(mut self, mut sink: impl FnMut(BusEvent)) -> Stopped<'s> {
        self.controller.abandon(|_| {});
        self.end_all(Status::Lost, &mut sink);
        Stopped { store: self.store }
    }

    /// Ends everything and halts the controller. If it halts, the regions
    /// come back here; if not, they are kept, and [`Stopped::release`] waits
    /// for a later [`crate::halt`].
    pub fn stop(
        mut self,
        hw: &mut impl Hw,
        mut sink: impl FnMut(BusEvent),
    ) -> Result<Halted, (Failed, Stopped<'s>)> {
        self.end_all(Status::Cancelled, &mut sink);
        let result = self.controller.stop(hw, |_| {});
        match result {
            Ok(halted) => {
                self.store.release_all(&mut sink);
                Ok(halted)
            }
            Err(failed) => Err((failed, Stopped { store: self.store })),
        }
    }

    fn end_all(&mut self, status: Status, sink: Sink) {
        for at in 0..MAX_SESSIONS {
            self.answer_all(at, status, sink);
            let generation = self.store.sessions[at]
                .as_mut()
                .filter(|s| !s.gone)
                .map(|s| {
                    s.gone = true;
                    s.generation
                });
            if let Some(generation) = generation {
                sink(BusEvent::SessionGone(SessionId {
                    index: at as u8,
                    generation,
                }));
            }
        }
        for device in &self.store.devices {
            if let Some((id, _)) = device.listed() {
                sink(BusEvent::Removed(id));
            }
        }
        for device in &mut self.store.devices {
            *device = Device::FREE;
        }
    }
}

/// What a USB 2 device is given after its port reset (USB 2.0 7.1.7.5).
const RECOVERY_NS: u64 = 10_000_000;
