//! What sessions ask, from [`Bus::submit`] to the one answer.

use nacre_usb::descriptor::Transfer;
use nacre_usb::filter::Permit;

use super::device::{
    Device, Ep0, Job, Life, Owner, PIPES, PipeState, Recover, Step, before_line, moved, status_of,
};
use super::{Bus, BusEvent, REQUESTS, Refused, Request, SESSION_REQUESTS, SessionId, Sink, Status};
use crate::Hw;
use crate::context;
use crate::controller::code;
use crate::ring::trb;
use crate::transfer::{self, CHAIN, IOC, ISP, PLACES, Trb};

/// No pipe: a control request.
const CONTROL: u8 = u8::MAX;
/// The longest transfer (`docs/design-usb.md` 6.2).
const LONGEST: u32 = 0x1_0000;

/// A request that is not answered yet.
#[derive(Clone, Copy)]
pub(super) struct Slot {
    session: u8,
    tag: u64,
    order: u64,
    request: Request,
    run: Option<Run>,
}

/// One that has been taken up.
#[derive(Clone, Copy)]
struct Run {
    device: u8,
    /// Its pipe, or [`CONTROL`].
    pipe: u8,
    first: u8,
    trbs: u8,
    asked: u32,
    len0: u32,
    /// What a stopped transfer had moved.
    partial: u32,
    /// `u64::MAX`: none.
    deadline: u64,
    expired: bool,
}

impl Slot {
    /// Only of a device in service: one that is being removed answers it
    /// when its slot is disabled.
    pub(super) fn deadline(&self, devices: &[Device]) -> Option<u64> {
        self.run
            .filter(|r| !r.expired && r.deadline != u64::MAX)
            .filter(|r| devices[usize::from(r.device)].life == Life::Ready)
            .map(|r| r.deadline)
    }
}

impl Bus<'_> {
    /// Takes a request. It is answered by one [`BusEvent::Done`] with `tag`.
    pub fn submit(
        &mut self,
        hw: &mut impl Hw,
        id: SessionId,
        tag: u64,
        request: Request,
    ) -> Result<(), Refused> {
        if self.controller.dead().is_some() {
            return Err(Refused::Dead);
        }
        let at = self.session(id).ok_or(Refused::NoSession)?;
        let Some(state) = &self.store.sessions[at] else {
            return Err(Refused::NoSession);
        };
        let Some(region) = &state.region else {
            return Err(Refused::NoSession);
        };
        let (base, room) = (region.base(), region.bytes());
        let (device, grant) = (usize::from(state.device), usize::from(state.grant));
        let dev = &self.store.devices[device];
        if dev.life != Life::Ready {
            return Err(Refused::NoSession);
        }
        let Some(session) = &dev.grants[grant] else {
            return Err(Refused::NoSession);
        };
        let mine = self.store.requests.iter().flatten();
        if mine.filter(|s| usize::from(s.session) == at).count() >= SESSION_REQUESTS {
            return Err(Refused::Full);
        }
        let Some(free) = self.store.requests.iter().position(Option::is_none) else {
            return Err(Refused::Full);
        };
        // The pipe of an endpoint of the session's.
        let pipe = |address: u8| {
            session.endpoint(address).ok_or(Refused::NotAllowed)?;
            let dci = context::dci(address);
            dev.pipes
                .iter()
                .position(|p| p.is_some_and(|p| p.dci == dci))
                .ok_or(Refused::NotAllowed)
        };
        let mut transfer = None;
        match request {
            Request::Control { setup, offset } => {
                let space = room.checked_sub(offset).ok_or(Refused::Range)?;
                session
                    .permit(setup, space as usize)
                    .map_err(|_| Refused::NotAllowed)?;
                if u32::from(setup.length) > space {
                    return Err(Refused::Range);
                }
            }
            Request::In {
                endpoint,
                offset,
                length,
                limit_ns,
            } => {
                if endpoint & 0x80 == 0 {
                    return Err(Refused::NotAllowed);
                }
                transfer = Some((pipe(endpoint)?, offset, length, limit_ns));
            }
            Request::Out {
                endpoint,
                offset,
                length,
                limit_ns,
            } => {
                if endpoint & 0x80 != 0 {
                    return Err(Refused::NotAllowed);
                }
                transfer = Some((pipe(endpoint)?, offset, length, Some(limit_ns)));
            }
            Request::Clear { endpoint } => {
                pipe(endpoint)?;
            }
            Request::Cancel { endpoint } => {
                if endpoint != 0 {
                    pipe(endpoint)?;
                }
            }
        }
        let mut slot = Slot {
            session: at as u8,
            tag,
            order: self.store.sequence,
            request,
            run: None,
        };
        if let Some((n, offset, length, limit)) = transfer {
            if length > LONGEST || offset.checked_add(length).is_none_or(|end| end > room) {
                return Err(Refused::Range);
            }
            let memory = self.controller.memory();
            let now = hw.now();
            let dev = &mut self.store.devices[device];
            let slot_id = dev.slot;
            let Some(mut p) = dev.pipes[n] else {
                return Err(Refused::NotAllowed);
            };
            match p.state {
                PipeState::Running => {}
                PipeState::Halted => return Err(Refused::Halted),
                PipeState::Busy => return Err(Refused::Busy),
            }
            let address = base + u64::from(offset);
            let len0 = before_line(address, length);
            let two = len0 < length;
            let normal = trb::NORMAL << trb::TYPE_SHIFT | ISP;
            let size = if two {
                transfer::td_size(length, len0, p.endpoint.packet_size)
            } else {
                0
            };
            let trbs = [
                Trb {
                    parameter: address,
                    status: len0 | size << 17,
                    control: normal | if two { CHAIN } else { IOC },
                },
                Trb {
                    parameter: address + u64::from(len0),
                    status: length - len0,
                    control: normal | IOC,
                },
            ];
            let count = if two { 2 } else { 1 };
            let first = p.ring.push(hw, memory, &trbs[..count]);
            let dci = p.dci;
            dev.pipes[n] = Some(p);
            slot.run = Some(Run {
                device: device as u8,
                pipe: n as u8,
                first,
                trbs: count as u8,
                asked: length,
                len0,
                partial: 0,
                deadline: limit.map_or(u64::MAX, |ns| now.saturating_add(ns)),
                expired: false,
            });
            self.ring(hw, slot_id, dci);
            self.store.devices[device].used |= 1 << grant;
        } else {
            self.store.devices[device].used |= 1 << grant;
            self.dirty = true;
        }
        self.store.sequence += 1;
        self.store.requests[free] = Some(slot);
        Ok(())
    }

    /// Gives a request its answer.
    pub(super) fn answer(&mut self, index: usize, status: Status, bytes: u32, sink: Sink) {
        let Some(slot) = self.store.requests.get_mut(index).and_then(Option::take) else {
            return;
        };
        let Some(state) = &self.store.sessions[usize::from(slot.session)] else {
            return;
        };
        sink(BusEvent::Done {
            session: SessionId {
                index: slot.session,
                generation: state.generation,
            },
            tag: slot.tag,
            status,
            bytes: bytes.min(slot.run.map_or(0, |r| r.asked)),
        });
    }

    /// Answers everything of a session.
    pub(super) fn answer_all(&mut self, session: usize, status: Status, sink: Sink) {
        while let Some(index) = self.oldest(|s| usize::from(s.session) == session) {
            let bytes = self.store.requests[index]
                .and_then(|s| s.run)
                .map_or(0, |r| r.partial);
            self.answer(index, status, bytes, sink);
        }
    }

    /// Answers what was on a pipe that the controller has stopped.
    pub(super) fn answer_pipe(&mut self, device: usize, pipe: u8, now: Option<u64>, sink: Sink) {
        while let Some(index) = self.oldest(|s| on_pipe(s, device, pipe)) {
            let Some(run) = self.store.requests[index].and_then(|s| s.run) else {
                return;
            };
            let late = run.expired || now.is_some_and(|now| run.deadline <= now);
            let status = if late {
                Status::Timeout
            } else {
                Status::Cancelled
            };
            self.answer(index, status, run.partial, sink);
        }
    }

    /// The oldest request that `wanted` accepts.
    pub(super) fn oldest(&self, mut wanted: impl FnMut(&Slot) -> bool) -> Option<usize> {
        (0..REQUESTS)
            .filter_map(|at| self.store.requests[at].as_ref().map(|s| (at, s)))
            .filter(|(_, s)| wanted(s))
            .min_by_key(|(_, s)| s.order)
            .map(|(at, _)| at)
    }

    fn closing(&self, session: u8) -> bool {
        self.store.sessions[usize::from(session)]
            .as_ref()
            .is_some_and(|s| s.closing)
    }

    /// The session whose control request is on endpoint 0.
    fn controlling(&self, device: usize) -> Option<u8> {
        match self.store.devices[device].ep0 {
            Ep0::Active(control) | Ep0::Recover(control, _, _) => match control.owner {
                Owner::Request(index) => self.store.requests[usize::from(index)].map(|s| s.session),
                _ => None,
            },
            Ep0::Idle => None,
        }
    }

    /// Takes the control transfer that is on the ring off it.
    fn stop_control(&mut self, device: usize) {
        let dev = &mut self.store.devices[device];
        if let Ep0::Active(control) = dev.ep0 {
            dev.ep0 = Ep0::Recover(control, Status::Cancelled, Recover::Stop);
            dev.tries0 = 0;
        }
    }

    /// Looks what is to be done to a device's endpoints, and begins one job.
    pub(super) fn pick_job(&mut self, hw: &mut impl Hw, device: usize, sink: Sink) {
        let now = hw.now();
        for slot in self.store.requests.iter_mut().flatten() {
            if let Some(run) = &mut slot.run
                && usize::from(run.device) == device
                && run.deadline <= now
            {
                run.expired = true;
            }
        }
        // What a closing session has not begun is answered at once.
        while let Some(index) = self.oldest(|s| {
            s.run.is_none()
                && self.closing(s.session)
                && self.on_device(usize::from(s.session), device)
        }) {
            self.answer(index, Status::Cancelled, 0, sink);
        }
        if self.controlling(device).is_some_and(|s| self.closing(s)) {
            self.stop_control(device);
        }
        if self.store.devices[device].job.is_some() {
            return;
        }
        // A pipe with a transfer that is late, or whose session ends.
        let stale = self.oldest(|s| {
            s.run.is_some_and(|r| {
                usize::from(r.device) == device
                    && r.pipe != CONTROL
                    && (r.expired || self.closing(s.session))
            })
        });
        if let Some(run) = stale.and_then(|at| self.store.requests[at]?.run) {
            self.begin_stop(device, run.pipe, None);
            return;
        }
        // Until one needs the controller or none is left: what is answered
        // here brings no event to come back for the next.
        for _ in 0..REQUESTS {
            let Some(index) = self.oldest(|s| {
                s.run.is_none()
                    && self.on_device(usize::from(s.session), device)
                    && matches!(s.request, Request::Clear { .. } | Request::Cancel { .. })
            }) else {
                return;
            };
            let Some(slot) = self.store.requests[index] else {
                return;
            };
            let find = |bus: &Self, address: u8| {
                let dci = context::dci(address);
                let pipes = &bus.store.devices[device].pipes;
                (0..PIPES).find(|&n| pipes[n].is_some_and(|p| p.dci == dci))
            };
            match slot.request {
                Request::Cancel { endpoint: 0 } => {
                    if self.controlling(device) == Some(slot.session) {
                        // Answered once the transfer is off the ring.
                        self.stop_control(device);
                        return;
                    }
                    while let Some(other) = self.oldest(|s| {
                        s.run.is_none()
                            && s.session == slot.session
                            && matches!(s.request, Request::Control { .. })
                    }) {
                        self.answer(other, Status::Cancelled, 0, sink);
                    }
                    self.answer(index, Status::Ok, 0, sink);
                }
                Request::Cancel { endpoint } => match find(self, endpoint) {
                    Some(n) if self.oldest(|s| on_pipe(s, device, n as u8)).is_some() => {
                        self.begin_stop(device, n as u8, Some(index as u16));
                        return;
                    }
                    _ => self.answer(index, Status::Ok, 0, sink),
                },
                Request::Clear { endpoint } => {
                    let Some(n) = find(self, endpoint) else {
                        self.answer(index, Status::Cancelled, 0, sink);
                        continue;
                    };
                    self.mark_taken(index, device);
                    let dev = &mut self.store.devices[device];
                    if let Some(p) = &mut dev.pipes[n] {
                        let step = if p.state == PipeState::Halted {
                            Step::Unhalt
                        } else {
                            Step::Stop
                        };
                        p.state = PipeState::Busy;
                        dev.tries = 0;
                        dev.job = Some(Job::Clear {
                            pipe: n as u8,
                            request: index as u16,
                            step,
                        });
                    }
                    return;
                }
                _ => return,
            }
        }
    }

    fn begin_stop(&mut self, device: usize, pipe: u8, cancel: Option<u16>) {
        if let Some(index) = cancel {
            self.mark_taken(usize::from(index), device);
        }
        let dev = &mut self.store.devices[device];
        if let Some(Some(p)) = dev.pipes.get_mut(usize::from(pipe)) {
            p.state = PipeState::Busy;
            dev.tries = 0;
            dev.job = Some(Job::Stop {
                pipe,
                step: Step::Stop,
                cancel,
            });
        }
    }

    /// A request that a job or a control transfer carries out: not to be
    /// picked up again.
    fn mark_taken(&mut self, index: usize, device: usize) {
        if let Some(slot) = &mut self.store.requests[index] {
            slot.run = Some(Run {
                device: device as u8,
                pipe: CONTROL,
                first: 0,
                trbs: 0,
                asked: match slot.request {
                    Request::Control { setup, .. } => u32::from(setup.length),
                    _ => 0,
                },
                len0: 0,
                partial: 0,
                deadline: u64::MAX,
                expired: false,
            });
        }
    }

    /// Begins the oldest control request of a device. False: there is nothing
    /// to do now.
    pub(super) fn next_control(&mut self, hw: &mut impl Hw, device: usize, sink: Sink) -> bool {
        let Some(index) = self.oldest(|s| {
            s.run.is_none()
                && matches!(s.request, Request::Control { .. })
                && self.on_device(usize::from(s.session), device)
                && !self.closing(s.session)
        }) else {
            return false;
        };
        let Some(slot) = self.store.requests[index] else {
            return false;
        };
        let Request::Control { setup, offset } = slot.request else {
            return false;
        };
        let Some(state) = &self.store.sessions[usize::from(slot.session)] else {
            return false;
        };
        let Some(region) = &state.region else {
            return false;
        };
        let data = region.base() + u64::from(offset);
        let room = (region.bytes() - offset.min(region.bytes())) as usize;
        let grant = state.grant;
        // Asked again: the setting may have changed since it was submitted.
        let permit = self.store.devices[device].grants[usize::from(grant)]
            .as_ref()
            .and_then(|session| session.permit(setup, room).ok());
        match permit {
            None => {
                self.answer(index, Status::Cancelled, 0, sink);
                true
            }
            Some(Permit::Send) => {
                self.mark_taken(index, device);
                let owner = Owner::Request(index as u16);
                self.start_control(hw, device, owner, setup, data);
                false
            }
            Some(Permit::Select {
                interface,
                alternate,
            }) => {
                if self.store.devices[device].job.is_some() {
                    return false;
                }
                self.mark_taken(index, device);
                let dev = &mut self.store.devices[device];
                let first = dev.next_pipe(interface, 0);
                for p in dev.pipes.iter_mut().flatten() {
                    if p.interface == interface && p.state == PipeState::Running {
                        p.state = PipeState::Busy;
                    }
                }
                dev.tries = 0;
                dev.job = Some(Job::Select {
                    request: index as u16,
                    grant,
                    interface,
                    alternate,
                    step: if first.is_some() {
                        Step::Stop
                    } else {
                        Step::Configure
                    },
                    next: first.unwrap_or(0),
                });
                // The pipes to stop are found by their state.
                false
            }
        }
    }

    /// Ends the sessions that are closing and have nothing left to answer.
    pub(super) fn close_sessions(&mut self, sink: Sink) {
        for at in 0..self.store.sessions.len() {
            let done = self.store.sessions[at]
                .as_ref()
                .is_some_and(|s| s.closing && !s.gone)
                && !self
                    .store
                    .requests
                    .iter()
                    .flatten()
                    .any(|s| usize::from(s.session) == at);
            if !done {
                continue;
            }
            if let Some(state) = self.store.sessions[at].take() {
                if let Some(region) = state.region {
                    sink(BusEvent::Released(region));
                }
                sink(BusEvent::SessionGone(SessionId {
                    index: at as u8,
                    generation: state.generation,
                }));
            }
        }
    }

    /// Whether pipe `n` of a device is a bulk endpoint.
    pub(super) fn bulk(&self, device: usize, n: usize) -> bool {
        self.store.devices[device]
            .pipes
            .get(n)
            .copied()
            .flatten()
            .is_some_and(|p| p.endpoint.transfer == Transfer::Bulk)
    }

    pub(super) fn transfer_event(&mut self, hw: &mut impl Hw, words: [u32; 4], sink: Sink) {
        let pointer = u64::from(words[0]) | u64::from(words[1]) << 32;
        let code = (words[2] >> 24) as u8;
        let residual = words[2] & 0x00ff_ffff;
        let slot = (words[3] >> 24) as u8;
        let dci = (words[3] >> 16 & 31) as u8;
        // Event data TRBs are never put on a ring.
        if words[3] & 4 != 0 || slot == 0 {
            return;
        }
        let Some(device) = self
            .store
            .devices
            .iter()
            .position(|d| d.slot == slot && matches!(d.life, Life::Ready | Life::Enumerating))
        else {
            return;
        };
        if dci == 1 {
            self.control_event(hw, device, pointer, code, residual, sink);
            return;
        }
        if self.store.devices[device].hub.is_some_and(|h| h.dci == dci) {
            self.hub_report(hw, device, code, residual, sink);
            return;
        }
        let memory = self.controller.memory();
        let dev = &self.store.devices[device];
        let Some(n) = (0..PIPES).find(|&n| dev.pipes[n].is_some_and(|p| p.dci == dci)) else {
            return;
        };
        let Some(place) = dev.pipes[n].and_then(|p| p.ring.index(memory, pointer)) else {
            return;
        };
        let found = (0..REQUESTS).find_map(|at| {
            let slot = self.store.requests[at].as_ref()?;
            let run = slot.run.filter(|_| on_pipe(slot, device, n as u8))?;
            let offset = (usize::from(place) + PLACES - usize::from(run.first)) % PLACES;
            (offset < usize::from(run.trbs)).then_some((at, run, offset))
        });
        let Some((index, run, offset)) = found else {
            return;
        };
        let bytes = moved(offset, run.asked, run.len0, residual);
        let mut partial = |bytes: u32| {
            if let Some(Slot { run: Some(run), .. }) = &mut self.store.requests[index] {
                run.partial = bytes;
            }
        };
        match code {
            code::SUCCESS | code::SHORT_PACKET => self.answer(index, Status::Ok, bytes, sink),
            code::STOPPED => partial(bytes),
            code::STOPPED_SHORT => partial(residual.min(run.asked)),
            code::STOPPED_NO_LENGTH => {}
            error => {
                // A stall too: clearing is part of the processing of a halt
                // (`USB2` 11.17.5), and one not needed does nothing.
                if self.bulk(device, n) {
                    self.clear_translator(hw, device, dci);
                }
                // A stall, a babble and the two bus errors halt the endpoint
                // (4.10.2). For any other the output context must say that it
                // runs no more, or only Disable Slot makes sure of it.
                if !matches!(error, code::STALL | code::BABBLE | 4 | 36)
                    && !matches!(self.endpoint_state(hw, device, dci), 2 | 4)
                {
                    self.restart_device(hw, device, sink);
                    return;
                }
                self.answer(index, status_of(error), bytes, sink);
                // The controller has halted the endpoint and writes no more.
                self.answer_pipe(device, n as u8, None, sink);
                if let Some(p) = &mut self.store.devices[device].pipes[n] {
                    p.state = PipeState::Halted;
                }
            }
        }
    }
}

pub(super) fn on_pipe(slot: &Slot, device: usize, pipe: u8) -> bool {
    slot.run
        .is_some_and(|r| usize::from(r.device) == device && r.pipe == pipe)
}
