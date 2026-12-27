//! One device: its slot, its endpoints and the work that takes more than one
//! command.

use nacre_usb::descriptor::Endpoint;
use nacre_usb::filter::Session;
use nacre_usb::request::Setup;

use super::{
    Bus, BusEvent, DeviceId, DeviceInfo, MAX_DEVICES, MAX_SESSIONS, SessionId, Sink, Status,
};
use super::hub::HubState;
use crate::context::{self, Input};
use crate::controller::{Command, Outcome, Ticket, code};
use crate::ring::{CONTEXT_ARRAY, trb};
use crate::transfer::{self, CHAIN, DIR_IN, IDT, IOC, ISP, PLACES, Ring, TRT_SHIFT, Trb};
use crate::{Hw, MEMORY_BYTES};

/// Endpoints of one device that are configured at once, but for endpoint 0.
pub(super) const PIPES: usize = 6;
/// Grants of one device.
pub(super) const GRANTS: usize = nacre_usb::INTERFACES_MAX;
/// How long a control transfer may take (`docs/design-usb.md` 6.3).
const CONTROL_NS: u64 = 5_000_000_000;
/// Answers other than success that a stop or a recovery takes before the
/// device is given up.
const TRIES: u8 = 3;

/// Endpoint states of an output endpoint context (6.2.3).
mod state {
    pub const RUNNING: u32 = 1;
    pub const HALTED: u32 = 2;
    pub const STOPPED: u32 = 3;
    pub const ERROR: u32 = 4;
}

/// What makes an endpoint quiet, after a command for that ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    Reset,
    Stop,
    /// It runs no more: it may be moved past what was queued, or dropped.
    Dequeue,
    /// Set TR Dequeue Pointer succeeded.
    Done,
    /// Only Disable Slot can end it.
    GiveUp,
}

/// `state` is what the output context says, read after the command's answer. A
/// refusal (Context State Error) says only that the state was another: a Stop
/// that came before the controller had seen the doorbell finds it running
/// still.
fn after(command: Command, code: u8, state: u32) -> Next {
    match (command, code) {
        (Command::ResetEndpoint { .. } | Command::StopEndpoint { .. }, code::SUCCESS) => {
            Next::Dequeue
        }
        (Command::SetDequeue { .. }, code::SUCCESS) => Next::Done,
        (_, code::CONTEXT_STATE) => match state {
            state::RUNNING => Next::Stop,
            state::HALTED => Next::Reset,
            state::STOPPED | state::ERROR => Next::Dequeue,
            _ => Next::GiveUp,
        },
        _ => Next::GiveUp,
    }
}

/// The pages of a device in the shared memory.
pub(super) const OUTPUT: usize = 0;
pub(super) const INPUT: usize = 1;
pub(super) const DATA: usize = 2;
pub(super) const RING0: usize = 3;
pub(super) const RINGS: usize = 4;

/// Where page `page` of device `device` is in the shared memory.
pub(super) fn at(device: usize, page: usize) -> usize {
    MEMORY_BYTES + (device * super::DEVICE_PAGES + page) * 4096
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Life {
    Free,
    Enumerating,
    Ready,
    /// Its slot is to be disabled; `again`: then its port is reset and it is
    /// enumerated anew.
    Removing {
        again: bool,
    },
    /// Disable Slot failed: the controller may still use its pages, which are
    /// never used again.
    Quarantined,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PipeState {
    Running,
    Halted,
    /// A job is working on it.
    Busy,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Pipe {
    pub endpoint: Endpoint,
    pub dci: u8,
    pub interface: u8,
    pub ring: Ring,
    pub state: PipeState,
}

/// Who a control transfer is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Owner {
    Enumeration,
    Job,
    Request(u16),
    /// A hub's own.
    Hub,
}

/// A control transfer on the ring of endpoint 0.
#[derive(Clone, Copy, Debug)]
pub(super) struct Control {
    pub owner: Owner,
    first: u8,
    trbs: u8,
    /// Bytes asked, and of them in the first data TRB.
    asked: u32,
    len0: u32,
    /// Bytes moved, as far as an event has said.
    got: Option<u32>,
    pub deadline: u64,
}

/// The command that recovers endpoint 0 next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Recover {
    Reset,
    Stop,
    Dequeue,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Ep0 {
    Idle,
    Active(Control),
    /// Stalled or too slow: answered `Status` once the ring is ours again.
    Recover(Control, Status, Recover),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    /// Reset Endpoint, for a halted one.
    Unhalt,
    Stop,
    Dequeue,
    Configure,
    /// The control request: `CLEAR_FEATURE` or `SET_INTERFACE`.
    Control,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Job {
    /// Cancel or time-out: stop, move past what was queued.
    Stop {
        pipe: u8,
        step: Step,
        cancel: Option<u16>,
    },
    Clear {
        pipe: u8,
        request: u16,
        step: Step,
    },
    /// `SET_INTERFACE`: stop the interface's endpoints, configure the new
    /// ones, tell the device.
    Select {
        request: u16,
        grant: u8,
        interface: u8,
        alternate: u8,
        step: Step,
        /// The pipe to stop next.
        next: u8,
    },
}

/// What the command a device waits for is part of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Purpose {
    Enumeration,
    Ep0,
    Job,
    Hub,
    Disable,
}

pub(super) struct Device {
    pub life: Life,
    /// The controller's port it is on or below.
    pub port: u8,
    /// The hubs' ports from there.
    pub route: u32,
    /// The place it is at.
    pub place: u8,
    pub generation: u32,
    /// What a hub's device has beyond others.
    pub hub: Option<HubState>,
    /// 0: none yet.
    pub slot: u8,
    /// [`super::BusEvent::Added`] was said.
    pub announced: bool,
    pub waiting: Option<(Ticket, Purpose)>,
    pub ring0: Option<Ring>,
    pub ep0: Ep0,
    pub pipes: [Option<Pipe>; PIPES],
    pub job: Option<Job>,
    pub grants: [Option<Session>; GRANTS],
    pub info: Option<DeviceInfo>,
    /// Endpoint 0's packet size.
    pub packet0: u16,
    /// Grants whose sessions have asked something: a bit each.
    pub used: u16,
    /// Commands of the present stop or recovery that did not succeed.
    pub tries: u8,
    /// The same, of endpoint 0's recovery.
    pub tries0: u8,
}

impl Device {
    pub(super) const FREE: Device = Device {
        life: Life::Free,
        port: 0,
        route: 0,
        place: 0,
        generation: 0,
        hub: None,
        slot: 0,
        announced: false,
        waiting: None,
        ring0: None,
        ep0: Ep0::Idle,
        pipes: [None; PIPES],
        job: None,
        grants: [const { None }; GRANTS],
        info: None,
        packet0: 8,
        used: 0,
        tries: 0,
        tries0: 0,
    };

    pub(super) fn listed(&self) -> Option<(DeviceId, &DeviceInfo)> {
        let id = DeviceId {
            port: self.port,
            route: self.route,
            generation: self.generation,
        };
        match (self.life, &self.info) {
            (Life::Ready, Some(info)) => Some((id, info)),
            _ => None,
        }
    }

    /// Takes it out of service. Nothing comes back before its slot is
    /// disabled.
    pub(super) fn remove(&mut self, again: bool) {
        match self.life {
            Life::Free | Life::Quarantined => {}
            // A disconnect overrules a wish to enumerate it again.
            Life::Removing { again: was } => {
                self.life = Life::Removing {
                    again: was && again,
                }
            }
            Life::Enumerating | Life::Ready => self.life = Life::Removing { again },
        }
    }

    pub(super) fn deadline(&self) -> Option<u64> {
        match self.ep0 {
            Ep0::Active(control) if matches!(self.life, Life::Ready | Life::Enumerating) => {
                Some(control.deadline)
            }
            _ => None,
        }
    }

    /// Its highest device context index, for the slot context.
    pub(super) fn entries(&self) -> u8 {
        let pipes = self.pipes.iter().flatten();
        pipes.map(|p| p.dci).max().unwrap_or(1)
    }
}

/// A count of bytes moved by a TD of at most two TRBs, from the residual of
/// the TRB at `offset`: never more than was asked.
pub(super) fn moved(offset: usize, asked: u32, len0: u32, residual: u32) -> u32 {
    if offset == 0 {
        len0 - residual.min(len0)
    } else {
        asked - residual.min(asked - len0)
    }
}

/// The part of `length` bytes at `address` that lies before the next 64 KiB
/// line, which no TRB's buffer may cross (`xHCI` 6.4.1).
pub(super) fn before_line(address: u64, length: u32) -> u32 {
    let room = 0x1_0000 - (address & 0xffff) as u32;
    length.min(room)
}

/// The status of a completion code that halts an endpoint.
pub(super) fn status_of(code: u8) -> Status {
    // Codes 224 to 255 are a vendor's information codes. What one says of the
    // transfer it names is not known here, so it is taken for an error.
    match code {
        code::STALL => Status::Stall,
        code::BABBLE => Status::Babble,
        4 | 36 => Status::Transaction,
        other => Status::Failed(other),
    }
}

impl Bus<'_> {
    pub(super) fn ring(&self, hw: &mut impl Hw, slot: u8, dci: u8) {
        hw.release();
        let doorbells = self.controller.caps().doorbells;
        hw.write32(doorbells + 4 * usize::from(slot), u32::from(dci));
    }

    /// Where the controller sees byte `offset` of the shared memory. Below
    /// 4 GiB: [`Bus::new`] saw to it.
    pub(super) fn address(&self, offset: usize) -> u64 {
        self.controller.memory() + offset as u64
    }

    pub(super) fn input(&self, device: usize) -> Input {
        Input {
            at: at(device, INPUT),
            bytes: usize::from(self.controller.caps().context_bytes),
        }
    }

    pub(super) fn input_address(&self, device: usize) -> u32 {
        self.address(at(device, INPUT)) as u32
    }

    /// Puts a command of device `device` on the ring. If it cannot be taken
    /// now, the next poll asks again.
    pub(super) fn command(
        &mut self,
        hw: &mut impl Hw,
        device: usize,
        purpose: Purpose,
        command: Command,
    ) {
        if let Ok(ticket) = self.controller.submit(hw, command) {
            self.store.devices[device].waiting = Some((ticket, purpose));
        }
    }

    /// Sets DCBAA entry `slot` (6.1).
    pub(super) fn set_context_array(&self, hw: &mut impl Hw, slot: u8, address: u64) {
        let entry = CONTEXT_ARRAY.0 + 8 * usize::from(slot);
        hw.store(entry, address as u32);
        hw.store(entry + 4, (address >> 32) as u32);
    }

    /// Starts a control transfer on the idle endpoint 0. `data` is where the
    /// controller sees its buffer.
    pub(super) fn start_control(
        &mut self,
        hw: &mut impl Hw,
        device: usize,
        owner: Owner,
        setup: Setup,
        data: u64,
    ) {
        let memory = self.controller.memory();
        let deadline = hw.now().saturating_add(CONTROL_NS);
        let dev = &mut self.store.devices[device];
        let Some(mut ring) = dev.ring0 else {
            return;
        };
        let length = u32::from(setup.length);
        let is_in = setup.is_in();
        let packet = dev.packet0;
        let mut trbs = [Trb::default(); transfer::TD_MAX];
        let kind = |kind: u32| kind << trb::TYPE_SHIFT;
        let trt = match (length, is_in) {
            (0, _) => 0,
            (_, false) => 2,
            (_, true) => 3,
        };
        trbs[0] = Trb {
            parameter: u64::from_le_bytes(setup.to_bytes()),
            status: 8,
            control: kind(trb::SETUP) | IDT | trt << TRT_SHIFT,
        };
        let mut count = 1;
        let len0 = before_line(data, length);
        if length > 0 {
            let direction = if is_in { DIR_IN } else { 0 };
            let two = len0 < length;
            let size = if two {
                transfer::td_size(length, len0, packet)
            } else {
                0
            };
            trbs[count] = Trb {
                parameter: data,
                status: len0 | size << 17,
                control: kind(trb::DATA) | ISP | direction | if two { CHAIN } else { 0 },
            };
            count += 1;
            if two {
                trbs[count] = Trb {
                    parameter: data + u64::from(len0),
                    status: length - len0,
                    control: kind(trb::NORMAL) | ISP,
                };
                count += 1;
            }
        }
        let back = if length > 0 && is_in { 0 } else { DIR_IN };
        trbs[count] = Trb {
            parameter: 0,
            status: 0,
            control: kind(trb::STATUS) | IOC | back,
        };
        count += 1;
        let first = ring.push(hw, memory, &trbs[..count]);
        dev.ring0 = Some(ring);
        dev.ep0 = Ep0::Active(Control {
            owner,
            first,
            trbs: count as u8,
            asked: length,
            len0,
            got: None,
            deadline,
        });
        let slot = dev.slot;
        self.ring(hw, slot, 1);
    }

    /// A transfer event of endpoint 0.
    pub(super) fn control_event(
        &mut self,
        hw: &mut impl Hw,
        device: usize,
        pointer: u64,
        code: u8,
        residual: u32,
        sink: Sink,
    ) -> bool {
        let memory = self.controller.memory();
        let dev = &mut self.store.devices[device];
        let Some(index) = dev.ring0.and_then(|r| r.index(memory, pointer)) else {
            return false;
        };
        let (mut control, recovering) = match dev.ep0 {
            Ep0::Idle => return false,
            Ep0::Active(control) => (control, None),
            Ep0::Recover(control, status, step) => (control, Some((status, step))),
        };
        let offset = (usize::from(index) + PLACES - usize::from(control.first)) % PLACES;
        if offset >= usize::from(control.trbs) {
            return false;
        }
        let in_data = offset >= 1 && offset + 1 < usize::from(control.trbs);
        let got = in_data.then(|| moved(offset - 1, control.asked, control.len0, residual));
        // An error, but not a stall, which is the device's handshake and ends
        // the transaction.
        let broken = !matches!(
            code,
            code::SUCCESS
                | code::SHORT_PACKET
                | code::STOPPED
                | code::STOPPED_NO_LENGTH
                | code::STOPPED_SHORT
                | code::STALL
        );
        if broken {
            self.clear_translator(hw, device, 1);
        }
        let dev = &mut self.store.devices[device];
        if let Some((status, step)) = recovering {
            // Stopped: what the data stage had moved by then. An event of the
            // setup or the status stage says nothing of that.
            let stopped = match code {
                code::STOPPED => got,
                code::STOPPED_SHORT if in_data => Some(residual.min(control.asked)),
                _ => None,
            };
            if stopped.is_some() {
                control.got = stopped;
                dev.ep0 = Ep0::Recover(control, status, step);
            }
            return true;
        }
        match code {
            code::SUCCESS | code::SHORT_PACKET if in_data => {
                control.got = got;
                dev.ep0 = Ep0::Active(control);
            }
            code::SUCCESS if offset + 1 == usize::from(control.trbs) => {
                dev.ep0 = Ep0::Idle;
                // With no short packet the data stage moved all of it.
                let bytes = control.got.unwrap_or(control.asked);
                self.control_done(hw, device, control.owner, Status::Ok, bytes, sink);
            }
            code::STOPPED | code::STOPPED_NO_LENGTH | code::STOPPED_SHORT => {}
            code::SUCCESS | code::SHORT_PACKET => return false,
            error => {
                control.got = got.or(control.got);
                dev.ep0 = Ep0::Recover(control, status_of(error), Recover::Reset);
                dev.tries0 = 0;
            }
        }
        true
    }

    fn control_done(
        &mut self,
        hw: &mut impl Hw,
        device: usize,
        owner: Owner,
        status: Status,
        bytes: u32,
        sink: Sink,
    ) {
        match owner {
            Owner::Enumeration => self.enumeration_control(hw, device, status, bytes, sink),
            Owner::Job => self.job_control(hw, device, status, sink),
            Owner::Request(index) => self.answer(usize::from(index), status, bytes, sink),
            Owner::Hub => self.hub_control(hw, device, status, bytes, sink),
        }
    }

    /// A command of a device has ended.
    pub(super) fn command_event(
        &mut self,
        hw: &mut impl Hw,
        ticket: Ticket,
        command: Command,
        outcome: Outcome,
        sink: Sink,
    ) {
        let Some((device, purpose)) = (0..MAX_DEVICES).find_map(|at| {
            let (waited, purpose) = self.store.devices[at].waiting?;
            (waited == ticket).then_some((at, purpose))
        }) else {
            // A Disable Slot for a slot nobody was told of.
            return;
        };
        let dev = &mut self.store.devices[device];
        dev.waiting = None;
        let code = match outcome {
            Outcome::Done { code, .. } => code,
            _ => 0,
        };
        if purpose == Purpose::Disable {
            if matches!(code, code::SUCCESS | code::SLOT_NOT_ENABLED) {
                let slot = dev.slot;
                self.set_context_array(hw, slot, 0);
                self.removed(hw, device, sink);
            } else {
                self.quarantine(hw, device, code, sink);
            }
            return;
        }
        // An Enable Slot's slot is taken note of even for a device that has
        // left meanwhile: it is to be disabled.
        if let (Command::EnableSlot { .. }, Outcome::Done { code: 1, slot }) = (command, outcome) {
            dev.slot = slot;
        }
        if matches!(dev.life, Life::Removing { .. }) {
            return;
        }
        match purpose {
            Purpose::Enumeration => self.enumeration_command(hw, device, command, outcome, sink),
            Purpose::Ep0 => self.ep0_command(hw, device, command, code, sink),
            Purpose::Job => self.job_command(hw, device, command, code, sink),
            Purpose::Hub => self.hub_command(hw, device, code, sink),
            Purpose::Disable => {}
        }
    }

    /// What the output context says of an endpoint.
    pub(super) fn endpoint_state(&self, hw: &mut impl Hw, device: usize, dci: u8) -> u32 {
        hw.acquire();
        let context = usize::from(self.controller.caps().context_bytes);
        hw.load(at(device, OUTPUT) + usize::from(dci) * context) & 7
    }

    /// What is next for an endpoint after `command`, and no more than
    /// [`TRIES`] times anything but success.
    fn next_for(
        &mut self,
        hw: &mut impl Hw,
        device: usize,
        dci: u8,
        command: Command,
        code: u8,
    ) -> Next {
        let state = self.endpoint_state(hw, device, dci);
        let dev = &mut self.store.devices[device];
        let tries = if dci == 1 {
            &mut dev.tries0
        } else {
            &mut dev.tries
        };
        if code != code::SUCCESS {
            *tries += 1;
            if *tries > TRIES {
                return Next::GiveUp;
            }
        }
        after(command, code, state)
    }

    fn ep0_command(
        &mut self,
        hw: &mut impl Hw,
        device: usize,
        command: Command,
        code: u8,
        sink: Sink,
    ) {
        let next = self.next_for(hw, device, 1, command, code);
        // It ran until now: what was under way is taken back.
        if matches!(command, Command::StopEndpoint { .. }) && code == code::SUCCESS {
            self.clear_translator(hw, device, 1);
        }
        let dev = &mut self.store.devices[device];
        let Ep0::Recover(control, status, _) = dev.ep0 else {
            return;
        };
        let step = match next {
            Next::Reset => Recover::Reset,
            Next::Stop => Recover::Stop,
            Next::Dequeue => Recover::Dequeue,
            Next::Done => {
                dev.ep0 = Ep0::Idle;
                let bytes = control.got.unwrap_or(0);
                self.control_done(hw, device, control.owner, status, bytes, sink);
                return;
            }
            Next::GiveUp => {
                self.restart_device(hw, device, sink);
                return;
            }
        };
        dev.ep0 = Ep0::Recover(control, status, step);
    }

    /// Takes a device that has stopped answering as it should out of service,
    /// to be enumerated anew.
    pub(super) fn restart_device(&mut self, hw: &mut impl Hw, device: usize, sink: Sink) {
        let dev = &mut self.store.devices[device];
        if dev.life == Life::Enumerating {
            self.enumeration_failed(device, super::Failure::Command(0));
        } else {
            let place = usize::from(dev.place);
            dev.remove(true);
            // Its port is disabled: a hub that is started again must not leave
            // one behind it at the default address.
            self.disable_place(hw, place);
            self.failure(hw, place, sink);
        }
    }

    /// Moves on one device.
    pub(super) fn step_device(&mut self, hw: &mut impl Hw, device: usize, sink: Sink) {
        let now = hw.now();
        let dev = &mut self.store.devices[device];
        match dev.life {
            Life::Free | Life::Quarantined => return,
            Life::Removing { .. } => {
                // A hub takes all behind it along, whatever else it waits for.
                if dev.hub.is_some() {
                    dev.hub = None;
                    let place = usize::from(dev.place);
                    if let Some(path) = self.place_path(place) {
                        self.branch_gone(path);
                    }
                }
                let dev = &mut self.store.devices[device];
                if dev.waiting.is_none() {
                    if dev.slot == 0 {
                        self.removed(hw, device, sink);
                    } else {
                        let slot = dev.slot;
                        let command = Command::DisableSlot { slot };
                        self.command(hw, device, Purpose::Disable, command);
                    }
                }
                return;
            }
            Life::Enumerating | Life::Ready => {}
        }
        if let Ep0::Active(control) = dev.ep0
            && now >= control.deadline
        {
            dev.ep0 = Ep0::Recover(control, Status::Timeout, Recover::Stop);
            dev.tries0 = 0;
        }
        if dev.life == Life::Ready {
            self.pick_job(hw, device, sink);
        }
        self.issue_command(hw, device);
        self.issue_control(hw, device, sink);
        // A job that the control requests began.
        self.issue_command(hw, device);
        if self.store.devices[device].life == Life::Ready {
            self.hub_step(hw, device, sink);
        }
    }

    /// The command that is next, if none is outstanding.
    fn issue_command(&mut self, hw: &mut impl Hw, device: usize) {
        let dev = &self.store.devices[device];
        if dev.waiting.is_some() || !matches!(dev.life, Life::Ready | Life::Enumerating) {
            return;
        }
        let slot = dev.slot;
        // The hub's translator first (`hub`), before the endpoint goes on.
        if self.translator_waits(device, self.store.now) {
            return;
        }
        let dev = &self.store.devices[device];
        if let Ep0::Recover(_, _, step) = dev.ep0 {
            let command = match step {
                Recover::Reset => Command::ResetEndpoint { slot, dci: 1 },
                Recover::Stop => Command::StopEndpoint { slot, dci: 1 },
                Recover::Dequeue => {
                    let memory = self.controller.memory();
                    let Some(ring) = dev.ring0 else {
                        return;
                    };
                    Command::SetDequeue {
                        slot,
                        dci: 1,
                        pointer: ring.dequeue(memory) as u32,
                    }
                }
            };
            self.command(hw, device, Purpose::Ep0, command);
            return;
        }
        let (pipe, step) = match dev.job {
            Some(Job::Stop { pipe, step, .. } | Job::Clear { pipe, step, .. }) => (pipe, step),
            Some(Job::Select { next, step, .. }) => (next, step),
            None => return,
        };
        let memory = self.controller.memory();
        let found = dev.pipes.get(usize::from(pipe)).copied().flatten();
        let command = match (step, found) {
            (Step::Unhalt, Some(p)) => Command::ResetEndpoint { slot, dci: p.dci },
            (Step::Stop, Some(p)) => Command::StopEndpoint { slot, dci: p.dci },
            (Step::Dequeue, Some(p)) => Command::SetDequeue {
                slot,
                dci: p.dci,
                pointer: p.ring.dequeue(memory) as u32,
            },
            (Step::Configure, _) => {
                self.configure_job(hw, device);
                return;
            }
            _ => return,
        };
        self.command(hw, device, Purpose::Job, command);
    }

    /// The control transfer that is next, if endpoint 0 is idle: the job's,
    /// else the oldest a session asked for.
    fn issue_control(&mut self, hw: &mut impl Hw, device: usize, sink: Sink) {
        loop {
            let dev = &self.store.devices[device];
            if !matches!(dev.ep0, Ep0::Idle) || dev.life != Life::Ready {
                return;
            }
            match dev.job {
                Some(Job::Clear {
                    pipe,
                    step: Step::Control,
                    ..
                }) => {
                    if let Some(p) = dev.pipes.get(usize::from(pipe)).copied().flatten() {
                        let setup = Setup::clear_halt(p.endpoint.address);
                        self.start_control(hw, device, Owner::Job, setup, 0);
                    }
                    return;
                }
                Some(Job::Select {
                    interface,
                    alternate,
                    step: Step::Control,
                    ..
                }) => {
                    let setup = Setup::set_interface(interface, alternate);
                    self.start_control(hw, device, Owner::Job, setup, 0);
                    return;
                }
                _ => {}
            }
            if !self.next_control(hw, device, sink) {
                return;
            }
        }
    }

    /// Builds the input context of the job's Configure Endpoint and submits
    /// it. Every endpoint it drops is stopped or halted, so the page of its
    /// ring may be zeroed for a new one. The device's pipes are changed only
    /// once the command is on the ring: a full command ring has this run again.
    fn configure_job(&mut self, hw: &mut impl Hw, device: usize) {
        let memory = self.controller.memory();
        let input = self.input(device);
        let dev = &mut self.store.devices[device];
        let mut pipes = dev.pipes;
        let speed = dev.info.map(|i| i.speed);
        let Some(speed) = speed else {
            return;
        };
        let (mut drop, mut add) = (0u32, 0u32);
        // The new contexts: the pipe, its index and its words.
        let mut new = [None::<(u8, [u32; 5])>; PIPES];
        match dev.job {
            Some(Job::Clear { pipe, .. }) => {
                let n = usize::from(pipe);
                let Some(mut p) = pipes.get(n).copied().flatten() else {
                    return;
                };
                p.ring = Ring::new(hw, memory, at(device, RINGS + n));
                if let Some(words) = context::transfer(speed, &p.endpoint, p.ring.dequeue(memory)) {
                    drop |= 1 << p.dci;
                    add |= 1 << p.dci;
                    new[n] = Some((p.dci, words));
                    pipes[n] = Some(p);
                }
            }
            Some(Job::Select {
                grant,
                interface,
                alternate,
                ..
            }) => {
                let Some(session) = &dev.grants[usize::from(grant)] else {
                    return;
                };
                let mut endpoints = [None::<Endpoint>; 3];
                for (place, endpoint) in endpoints
                    .iter_mut()
                    .zip(session.grant().endpoints_in(interface, alternate))
                {
                    *place = Some(*endpoint);
                }
                for n in 0..PIPES {
                    if let Some(p) = pipes[n].filter(|p| p.interface == interface) {
                        drop |= 1 << p.dci;
                        pipes[n] = None;
                    }
                }
                for endpoint in endpoints.into_iter().flatten() {
                    let dci = context::dci(endpoint.address);
                    let taken = pipes.iter().flatten().any(|p| p.dci == dci);
                    let Some(n) = pipes.iter().position(Option::is_none) else {
                        break;
                    };
                    if taken || dci < 2 {
                        continue;
                    }
                    let ring = Ring::new(hw, memory, at(device, RINGS + n));
                    if let Some(words) = context::transfer(speed, &endpoint, ring.dequeue(memory)) {
                        add |= 1 << dci;
                        new[n] = Some((dci, words));
                        pipes[n] = Some(Pipe {
                            endpoint,
                            dci,
                            interface,
                            ring,
                            state: PipeState::Busy,
                        });
                    }
                }
            }
            _ => return,
        }
        if drop | add == 0 {
            // Nothing changes for the controller.
            if let Some(Job::Select { step, .. }) = &mut dev.job {
                *step = Step::Control;
                self.dirty = true;
            } else {
                // An endpoint to clear that cannot be configured.
                dev.remove(true);
                self.dirty = true;
            }
            return;
        }
        let slot = dev.slot;
        let entries = pipes.iter().flatten().map(|p| p.dci).max().unwrap_or(1);
        input.begin(hw, drop, add | 1);
        let context = self.slot_context(device, entries);
        input.slot(hw, context);
        for (dci, words) in new.into_iter().flatten() {
            input.endpoint(hw, dci, words);
        }
        let command = Command::ConfigureEndpoint {
            slot,
            input: self.input_address(device),
        };
        self.command(hw, device, Purpose::Job, command);
        let dev = &mut self.store.devices[device];
        if dev.waiting.is_some() {
            dev.pipes = pipes;
        }
    }

    fn job_command(
        &mut self,
        hw: &mut impl Hw,
        device: usize,
        command: Command,
        code: u8,
        sink: Sink,
    ) {
        let Some(job) = self.store.devices[device].job else {
            return;
        };
        if let Command::ConfigureEndpoint { .. } = command {
            if code != code::SUCCESS {
                self.restart_device(hw, device, sink);
                return;
            }
            // Only now is what was queued on the old rings gone for good.
            match job {
                Job::Clear { pipe, request, .. } => {
                    self.answer_pipe(device, pipe, None, sink);
                    self.store.devices[device].job = Some(Job::Clear {
                        pipe,
                        request,
                        step: Step::Control,
                    });
                }
                Job::Select { interface, .. } => {
                    for n in 0..PIPES {
                        let pipe = self.store.devices[device].pipes[n];
                        if pipe.is_none_or(|p| p.interface == interface) {
                            self.answer_pipe(device, n as u8, None, sink);
                        }
                    }
                    if let Some(Job::Select { step, .. }) = &mut self.store.devices[device].job {
                        *step = Step::Control;
                    }
                }
                Job::Stop { .. } => {}
            }
            return;
        }
        let pipe = match job {
            Job::Stop { pipe, .. } | Job::Clear { pipe, .. } => pipe,
            Job::Select { next, .. } => next,
        };
        let Some(dci) = self.store.devices[device]
            .pipes
            .get(usize::from(pipe))
            .copied()
            .flatten()
            .map(|p| p.dci)
        else {
            self.restart_device(hw, device, sink);
            return;
        };
        let next = self.next_for(hw, device, dci, command, code);
        if matches!(command, Command::StopEndpoint { .. })
            && code == code::SUCCESS
            && self.bulk(device, usize::from(pipe))
            && self.oldest(|s| super::requests::on_pipe(s, device, pipe)).is_some()
        {
            self.clear_translator(hw, device, dci);
        }
        let dev = &mut self.store.devices[device];
        let step = match next {
            Next::GiveUp => {
                self.restart_device(hw, device, sink);
                return;
            }
            Next::Reset => {
                // The device's side stays halted until a Clear.
                if let Some(p) = &mut dev.pipes[usize::from(pipe)] {
                    p.state = PipeState::Halted;
                }
                Step::Unhalt
            }
            Next::Stop => Step::Stop,
            Next::Dequeue => Step::Dequeue,
            Next::Done => Step::Configure,
        };
        match job {
            Job::Stop { cancel, .. } => {
                if next != Next::Done {
                    dev.job = Some(Job::Stop { pipe, cancel, step });
                    return;
                }
                dev.job = None;
                if let Some(p) = &mut dev.pipes[usize::from(pipe)]
                    && p.state == PipeState::Busy
                {
                    p.state = PipeState::Running;
                }
                let now = hw.now();
                self.answer_pipe(device, pipe, Some(now), sink);
                if let Some(request) = cancel {
                    self.answer(usize::from(request), Status::Ok, 0, sink);
                }
            }
            // Set TR Dequeue goes first here too, though Configure Endpoint
            // brings a new ring: its success is what proves that the endpoint
            // is stopped before a ring page is zeroed. A refused Stop and the
            // output context do not.
            Job::Clear { request, .. } => {
                dev.job = Some(Job::Clear {
                    pipe,
                    request,
                    step,
                });
            }
            Job::Select {
                request,
                grant,
                interface,
                alternate,
                ..
            } => {
                let (step, next) = if step == Step::Configure {
                    dev.tries = 0;
                    match dev.next_pipe(interface, usize::from(pipe) + 1) {
                        Some(after) => (Step::Stop, after),
                        None => (Step::Configure, 0),
                    }
                } else {
                    (step, pipe)
                };
                dev.job = Some(Job::Select {
                    request,
                    grant,
                    interface,
                    alternate,
                    step,
                    next,
                });
            }
        }
    }

    fn job_control(&mut self, hw: &mut impl Hw, device: usize, status: Status, sink: Sink) {
        let dev = &mut self.store.devices[device];
        match dev.job.take() {
            Some(Job::Clear { pipe, request, .. }) => {
                if let Some(Some(p)) = dev.pipes.get_mut(usize::from(pipe)) {
                    p.state = if status == Status::Ok {
                        PipeState::Running
                    } else {
                        PipeState::Halted
                    };
                }
                self.answer(usize::from(request), status, 0, sink);
            }
            Some(Job::Select {
                request,
                grant,
                interface,
                alternate,
                ..
            }) => {
                if status == Status::Ok {
                    if let Some(session) = &mut dev.grants[usize::from(grant)] {
                        session.select(interface, alternate);
                    }
                    for p in dev.pipes.iter_mut().flatten() {
                        if p.interface == interface {
                            p.state = PipeState::Running;
                        }
                    }
                    self.answer(usize::from(request), status, 0, sink);
                } else {
                    // Which setting the device is in is not known.
                    self.answer(usize::from(request), status, 0, sink);
                    self.restart_device(hw, device, sink);
                }
            }
            other => dev.job = other,
        }
    }

    /// Disable Slot failed: the pages and the regions stay the controller's.
    fn quarantine(&mut self, hw: &mut impl Hw, device: usize, code: u8, sink: Sink) {
        let dev = &mut self.store.devices[device];
        // It was to be enumerated anew, which its slot stands in the way of.
        let again = matches!(dev.life, Life::Removing { again: true });
        dev.life = Life::Quarantined;
        let place = usize::from(dev.place);
        let id = DeviceId {
            port: dev.port,
            route: dev.route,
            generation: dev.generation,
        };
        let announced = core::mem::take(&mut dev.announced);
        for at in 0..MAX_SESSIONS {
            if !self.on_device(at, device) {
                continue;
            }
            self.answer_all(at, Status::Gone, sink);
            if let Some(session) = &mut self.store.sessions[at]
                && !session.gone
            {
                session.gone = true;
                let generation = session.generation;
                sink(BusEvent::SessionGone(SessionId {
                    index: at as u8,
                    generation,
                }));
            }
        }
        if announced {
            sink(BusEvent::Removed(id));
        }
        if again && let Some(port) = self.place_path(place) {
            sink(BusEvent::Failed {
                port,
                why: super::Failure::Command(code),
            });
        }
        self.left(hw, device, false, sink);
    }

    pub(super) fn on_device(&self, session: usize, device: usize) -> bool {
        self.store.sessions[session]
            .as_ref()
            .is_some_and(|s| usize::from(s.device) == device)
    }

    /// The slot is disabled: everything of the device ends and its memory is
    /// free again.
    fn removed(&mut self, hw: &mut impl Hw, device: usize, sink: Sink) {
        let dev = &mut self.store.devices[device];
        let again = matches!(dev.life, Life::Removing { again: true });
        let id = DeviceId {
            port: dev.port,
            route: dev.route,
            generation: dev.generation,
        };
        let announced = dev.announced;
        for at in 0..MAX_SESSIONS {
            if !self.on_device(at, device) {
                continue;
            }
            self.answer_all(at, Status::Gone, sink);
            // One of an earlier quarantine keeps its region.
            if let Some(session) = self.store.sessions[at].take() {
                if let Some(region) = session.region {
                    sink(BusEvent::Released(region));
                }
                if !session.gone {
                    sink(BusEvent::SessionGone(SessionId {
                        index: at as u8,
                        generation: session.generation,
                    }));
                }
            }
        }
        if announced {
            sink(BusEvent::Removed(id));
        }
        self.left(hw, device, again, sink);
        self.store.devices[device] = Device::FREE;
    }
}

impl Device {
    /// The first pipe of `interface` from index `from` on: each is to be
    /// stopped, one marked halted too, since Configure Endpoint may have made
    /// it run before the device refused to clear its side.
    pub(super) fn next_pipe(&self, interface: u8, from: usize) -> Option<u8> {
        (from..PIPES)
            .find(|&n| self.pipes[n].is_some_and(|p| p.interface == interface))
            .map(|n| n as u8)
    }
}
