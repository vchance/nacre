//! The running controller: commands with time limits, the events, and through
//! them the ports.

use crate::caps::Caps;
use crate::ports::{PortEvent, PortStatus, Ports};
use crate::regs::*;
use crate::ring::{CommandRing, EVENT_TRBS, EventRing, MAX_COMMANDS, trb};
use crate::start::{Failed, Halted, halt};
use crate::{Hw, write_address};

/// How long a command may take (`docs/design-usb.md` 6.3).
pub const COMMAND_NS: u64 = 1_000_000_000;
/// How long Address Device may take: it waits for the device.
pub const ADDRESS_NS: u64 = 5_000_000_000;
/// How long the command ring may take to stop after an abort, before the
/// controller is to be reset (`xHCI` 4.6.1.2 suggests 5 s).
pub const ABORT_NS: u64 = 5_000_000_000;
/// The most device slots [`crate::start`] enables.
pub const MAX_SLOTS: u8 = 32;

/// The completion codes used (`xHCI` 6.4.5).
pub mod code {
    /// Success.
    pub const SUCCESS: u8 = 1;
    /// Enable Slot found no free slot.
    pub const NO_SLOTS: u8 = 9;
    /// The slot is not enabled.
    pub const SLOT_NOT_ENABLED: u8 = 11;
    /// The event ring was full.
    pub const EVENT_RING_FULL: u8 = 21;
    /// A packet came that was larger than what was left of the buffer.
    pub const BABBLE: u8 = 3;
    /// The device stalled.
    pub const STALL: u8 = 6;
    /// Fewer bytes came than asked for.
    pub const SHORT_PACKET: u8 = 13;
    /// A context was not in a state the command allows.
    pub const CONTEXT_STATE: u8 = 19;
    /// A transfer was stopped.
    pub const STOPPED: u8 = 26;
    /// The same, with no length.
    pub const STOPPED_NO_LENGTH: u8 = 27;
    /// The same, after a short packet: the length is of what was moved.
    pub const STOPPED_SHORT: u8 = 28;
    /// The command ring has stopped.
    pub const RING_STOPPED: u8 = 24;
    /// This command was aborted.
    pub const ABORTED: u8 = 25;
    /// An event was lost inside the controller.
    pub const EVENT_LOST: u8 = 32;
}

/// The commands used (`xHCI` 4.6). An `input` is the address of an input
/// context, below 4 GiB, which stays as it is until the command has ended: it
/// may be put on the ring again. A `dci` is a device context index, 1 to 31.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    /// Does nothing: shows that the rings work.
    NoOp,
    /// Asks for a device slot, of the port's [`crate::Protocol::slot_type`].
    EnableSlot {
        /// The slot type, 0 to 31.
        slot_type: u8,
    },
    /// Gives a slot back.
    DisableSlot {
        /// The slot, from 1.
        slot: u8,
    },
    /// Gives the device an address (4.6.5). The only command that is never
    /// put on the ring again: after an abort the device may or may not have
    /// its address ([`Outcome::Aborted`]).
    AddressDevice {
        /// The slot.
        slot: u8,
        /// The input context.
        input: u32,
    },
    /// Adds and drops endpoints (4.6.6).
    ConfigureEndpoint {
        /// The slot.
        slot: u8,
        /// The input context.
        input: u32,
    },
    /// Changes the packet size of endpoint 0 (4.6.7).
    EvaluateContext {
        /// The slot.
        slot: u8,
        /// The input context.
        input: u32,
    },
    /// Takes a halted endpoint to the stopped state (4.6.8).
    ResetEndpoint {
        /// The slot.
        slot: u8,
        /// The endpoint.
        dci: u8,
    },
    /// Stops a running endpoint (4.6.9).
    StopEndpoint {
        /// The slot.
        slot: u8,
        /// The endpoint.
        dci: u8,
    },
    /// Moves a stopped endpoint's dequeue pointer (4.6.10).
    SetDequeue {
        /// The slot.
        slot: u8,
        /// The endpoint.
        dci: u8,
        /// The ring address, below 4 GiB, with the cycle state in bit 0.
        pointer: u32,
    },
}

impl Command {
    /// How long it may take once it is the oldest on the ring.
    fn limit_ns(self) -> u64 {
        match self {
            Command::AddressDevice { .. } => ADDRESS_NS,
            _ => COMMAND_NS,
        }
    }

    /// The TRB's parameter and its fourth word without the cycle bit (6.4.3).
    /// No command here has a status word.
    fn trb(self) -> (u64, u32) {
        let slot_only = |slot: u8| u32::from(slot) << 24;
        let endpoint = |slot: u8, dci: u8| u32::from(slot) << 24 | u32::from(dci & 31) << 16;
        let (kind, parameter, rest) = match self {
            Command::NoOp => (trb::NO_OP, 0, 0),
            Command::EnableSlot { slot_type } => {
                (trb::ENABLE_SLOT, 0, u32::from(slot_type & 31) << 16)
            }
            Command::DisableSlot { slot } => (trb::DISABLE_SLOT, 0, slot_only(slot)),
            Command::AddressDevice { slot, input } => {
                (trb::ADDRESS_DEVICE, u64::from(input), slot_only(slot))
            }
            Command::ConfigureEndpoint { slot, input } => {
                (trb::CONFIGURE_ENDPOINT, u64::from(input), slot_only(slot))
            }
            Command::EvaluateContext { slot, input } => {
                (trb::EVALUATE_CONTEXT, u64::from(input), slot_only(slot))
            }
            Command::ResetEndpoint { slot, dci } => (trb::RESET_ENDPOINT, 0, endpoint(slot, dci)),
            Command::StopEndpoint { slot, dci } => (trb::STOP_ENDPOINT, 0, endpoint(slot, dci)),
            Command::SetDequeue { slot, dci, pointer } => {
                (trb::SET_TR_DEQUEUE, u64::from(pointer), endpoint(slot, dci))
            }
        };
        (parameter, kind << trb::TYPE_SHIFT | rest)
    }

    /// The slot the command names, 0 for one that names none.
    fn slot(self) -> u8 {
        match self {
            Command::NoOp | Command::EnableSlot { .. } => 0,
            Command::DisableSlot { slot }
            | Command::AddressDevice { slot, .. }
            | Command::ConfigureEndpoint { slot, .. }
            | Command::EvaluateContext { slot, .. }
            | Command::ResetEndpoint { slot, .. }
            | Command::StopEndpoint { slot, .. }
            | Command::SetDequeue { slot, .. } => slot,
        }
    }
}

/// Names one submitted command. Not reused by one [`Controller`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Ticket(u64);

/// How a command ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The controller answered.
    Done {
        /// The completion code, [`code`].
        code: u8,
        /// The slot: for Enable Slot the new one, 0 unless it succeeded.
        slot: u8,
    },
    /// It was not answered in time and has been aborted. Whether it took
    /// effect is not known.
    TimedOut,
    /// An Address Device that an abort hit, its own or another command's. The
    /// device may or may not have its address: the slot is to be disabled and
    /// the port reset before any device is addressed (4.6.5).
    Aborted,
    /// Enable Slot "succeeded" with a slot that is not one of those enabled,
    /// or that is already held.
    Nonsense {
        /// What it said. A caller that does not hold this slot may disable
        /// it: QEMU's model gives out slots past those enabled.
        slot: u8,
    },
    /// The driver gave the controller up ([`Controller::abandon`]).
    Lost,
}

/// Something that happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// A command ended. Each submitted command does so once.
    Command {
        /// Which.
        ticket: Ticket,
        /// What it was.
        command: Command,
        /// How.
        outcome: Outcome,
    },
    /// A root port changed.
    Port(PortEvent),
    /// A transfer event, as it came. Nothing here asks for transfers yet.
    Transfer([u32; 4]),
}

/// The controller cannot be used any further: reset it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dead {
    /// Its registers read all ones.
    Gone,
    /// Host Controller Error (`xHCI` 4.24.1).
    ControllerError,
    /// Host System Error: a DMA failed (4.10.2.6).
    HostSystemError,
    /// It halted by itself.
    Halted,
    /// A command timed out and the ring would not stop.
    AbortFailed,
    /// The event ring overflowed or the controller lost an event, so what is
    /// in flight is not known.
    EventsLost,
}

/// Why a command was not taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitError {
    /// [`MAX_COMMANDS`] are on the ring.
    Full,
    /// An Enable Slot is still on the ring, so which slots are unknown cannot
    /// be told ([`Controller::disable_unknown_slots`]).
    Busy,
    /// The controller is dead.
    Dead(Dead),
}

/// What was ignored, for a log.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Completions that answered no command of ours.
    pub spurious_completions: u32,
    /// Port events that named no port.
    pub bad_ports: u32,
    /// Events of a kind the driver does not ask for.
    pub other_events: u32,
}

#[derive(Clone, Copy, Debug)]
struct Pending {
    ticket: Ticket,
    command: Command,
    /// Where it is on the command ring.
    place: u16,
    /// A later command was answered: this one has run, and its completion is
    /// lost.
    passed: bool,
}

#[derive(Clone, Copy, Debug)]
enum Abort {
    No,
    /// Asked for `ticket`; the ring must have stopped by `deadline`.
    Asked {
        ticket: Ticket,
        deadline: u64,
        stopped: bool,
    },
}

/// A running controller. [`crate::start`] makes it.
#[derive(Debug)]
pub struct Controller {
    caps: Caps,
    slots: u8,
    /// The shared memory's device address.
    memory: u64,
    commands: CommandRing,
    events: EventRing,
    /// The commands on the ring, oldest first from `head`, `used` of them;
    /// `None` once answered.
    pending: [Option<Pending>; MAX_COMMANDS],
    head: usize,
    used: usize,
    /// Bit n: slot n was given out and not given back.
    held: u64,
    /// A slot may be enabled that nobody was told of.
    doubt: bool,
    /// When the oldest command must have been answered. Commands run one after
    /// the other (4.6.1), so only the oldest has a clock.
    head_deadline: u64,
    abort: Abort,
    next_ticket: u64,
    ports: Ports,
    dead: Option<Dead>,
    counts: Counts,
}

impl Controller {
    pub(crate) fn new(
        caps: Caps,
        slots: u8,
        memory: u64,
        commands: CommandRing,
        events: EventRing,
    ) -> Self {
        let ports = Ports::new(&caps);
        Controller {
            caps,
            slots,
            memory,
            commands,
            events,
            pending: [None; MAX_COMMANDS],
            head: 0,
            used: 0,
            held: 0,
            doubt: false,
            head_deadline: 0,
            abort: Abort::No,
            next_ticket: 0,
            ports,
            dead: None,
            counts: Counts::default(),
        }
    }

    /// Where the shared memory is, as the controller sees it.
    pub(crate) fn memory(&self) -> u64 {
        self.memory
    }

    /// What it said of itself.
    pub(crate) fn caps(&self) -> &Caps {
        &self.caps
    }

    /// Device slots enabled.
    pub fn slots(&self) -> u8 {
        self.slots
    }

    /// What was ignored so far.
    pub fn counts(&self) -> Counts {
        self.counts
    }

    /// Why the controller was given up, if it was.
    pub fn dead(&self) -> Option<Dead> {
        self.dead
    }

    /// Puts a command on the ring. It ends in exactly one [`Event::Command`].
    pub fn submit(&mut self, hw: &mut impl Hw, command: Command) -> Result<Ticket, SubmitError> {
        if let Some(dead) = self.dead {
            return Err(SubmitError::Dead(dead));
        }
        if self.used >= MAX_COMMANDS {
            return Err(SubmitError::Full);
        }
        let ticket = Ticket(self.next_ticket);
        self.next_ticket += 1;
        let (parameter, control) = command.trb();
        let place = self.commands.push(hw, parameter, 0, control);
        self.pending[(self.head + self.used) % MAX_COMMANDS] = Some(Pending {
            ticket,
            command,
            place: place as u16,
            passed: false,
        });
        if self.used == 0 {
            self.head_deadline = hw.now().saturating_add(command.limit_ns());
        }
        self.used += 1;
        // While the ring is being stopped the doorbell must not ring (4.6.1.2,
        // 5.4.5): the restart rings it.
        if matches!(self.abort, Abort::No) {
            self.ring_doorbell(hw);
        }
        Ok(ticket)
    }

    /// Whether a slot may be enabled that the caller was not told of: an
    /// Enable Slot timed out or made no sense. The rule: the caller then calls
    /// [`Controller::disable_unknown_slots`], or resets the controller.
    pub fn slots_in_doubt(&self) -> bool {
        self.doubt
    }

    /// Submits Disable Slot for every enabled slot that the caller does not
    /// hold, if [`Controller::slots_in_doubt`]; returns how many. Most are
    /// answered [`code::SLOT_NOT_ENABLED`]. All of them or none are submitted.
    pub fn disable_unknown_slots(&mut self, hw: &mut impl Hw) -> Result<u8, SubmitError> {
        if let Some(dead) = self.dead {
            return Err(SubmitError::Dead(dead));
        }
        if !self.doubt {
            return Ok(0);
        }
        // One on the ring would take its slot before these run, and be told
        // only after they were chosen.
        let enabling = self
            .pending
            .iter()
            .flatten()
            .any(|p| matches!(p.command, Command::EnableSlot { .. }));
        if enabling {
            return Err(SubmitError::Busy);
        }
        let held = self.held;
        let unknown = (1..=self.slots).filter(|slot| held & 1 << slot == 0);
        let count = unknown.clone().count();
        if self.used + count > MAX_COMMANDS {
            return Err(SubmitError::Full);
        }
        self.doubt = false;
        for slot in unknown {
            self.submit(hw, Command::DisableSlot { slot })?;
        }
        Ok(count as u8)
    }

    /// Doorbell 0, target 0: the command ring (5.6).
    fn ring_doorbell(&self, hw: &mut impl Hw) {
        hw.release();
        hw.write32(self.caps.doorbells, 0);
    }

    /// Takes the events there are, at most one ring's worth, keeps the time
    /// limits and looks after the ports. `Ok(true)`: there may be more events,
    /// call again.
    ///
    /// After an `Err` the controller is not to be used: [`Controller::abandon`],
    /// then reset it.
    pub fn poll(&mut self, hw: &mut impl Hw, sink: impl FnMut(Event)) -> Result<bool, Dead> {
        self.poll_up_to(hw, EVENT_TRBS, sink)
    }

    /// [`Controller::poll`], taking at most `limit` events of the ring. One
    /// look then reports at most `limit`, [`MAX_COMMANDS`] ends of commands
    /// and two events a port.
    pub(crate) fn poll_up_to(
        &mut self,
        hw: &mut impl Hw,
        limit: usize,
        mut sink: impl FnMut(Event),
    ) -> Result<bool, Dead> {
        if let Some(dead) = self.dead {
            return Err(dead);
        }
        let result = self.run(hw, limit, &mut sink);
        if let Err(dead) = result {
            self.dead = Some(dead);
        }
        result
    }

    fn check(&self, hw: &mut impl Hw) -> Result<u32, Dead> {
        let status = hw.read32(self.caps.operational + USBSTS);
        if status == u32::MAX {
            Err(Dead::Gone)
        } else if status & STS_HSE != 0 {
            Err(Dead::HostSystemError)
        } else if status & STS_HCE != 0 {
            Err(Dead::ControllerError)
        } else if status & STS_HCH != 0 {
            Err(Dead::Halted)
        } else {
            Ok(status)
        }
    }

    fn run(
        &mut self,
        hw: &mut impl Hw,
        limit: usize,
        sink: &mut impl FnMut(Event),
    ) -> Result<bool, Dead> {
        let status = self.check(hw)?;
        // Before the ring is read, so that what comes after raises them anew;
        // `EINT` before `IP` (5.4.2).
        if status & STS_EINT != 0 {
            hw.write32(self.caps.operational + USBSTS, STS_EINT);
        }
        let interrupter = hw.read32(self.caps.runtime + IMAN);
        if interrupter & IMAN_IP != 0 {
            hw.write32(self.caps.runtime + IMAN, interrupter | IMAN_IE | IMAN_IP);
        }
        let mut taken = 0;
        while taken < limit {
            let Some(event) = self.events.next(hw) else {
                break;
            };
            taken += 1;
            self.event(hw, event, sink)?;
        }
        // The same value is not written twice (4.9.4), except to clear "busy",
        // without which no further interrupt comes (4.17.2).
        if taken > 0 || hw.read32(self.caps.runtime + ERDP) & ERDP_EHB != 0 {
            hw.release();
            write_address(
                hw,
                &self.caps,
                self.caps.runtime + ERDP,
                self.events.done_value(),
            );
        }
        self.time_limits(hw, sink)?;
        self.ports
            .service(hw, &self.caps, &mut |event| sink(Event::Port(event)));
        // A port register of all ones reads as anything: ask the status again.
        self.check(hw)?;
        Ok(taken == limit)
    }

    fn event(
        &mut self,
        hw: &mut impl Hw,
        event: [u32; 4],
        sink: &mut impl FnMut(Event),
    ) -> Result<(), Dead> {
        let code = (event[2] >> 24) as u8;
        match event[3] >> trb::TYPE_SHIFT & 63 {
            trb::COMMAND_EVENT => {
                let pointer = u64::from(event[0]) | u64::from(event[1]) << 32;
                self.completion(hw, pointer, code, (event[3] >> 24) as u8, sink);
            }
            trb::PORT_EVENT => {
                if !self.ports.changed((event[0] >> 24) as u8) {
                    self.counts.bad_ports = self.counts.bad_ports.saturating_add(1);
                }
            }
            trb::TRANSFER_EVENT => sink(Event::Transfer(event)),
            trb::HOST_EVENT if code == code::EVENT_RING_FULL || code == code::EVENT_LOST => {
                return Err(Dead::EventsLost);
            }
            _ => self.counts.other_events = self.counts.other_events.saturating_add(1),
        }
        Ok(())
    }

    fn completion(
        &mut self,
        hw: &mut impl Hw,
        pointer: u64,
        code: u8,
        slot: u8,
        sink: &mut impl FnMut(Event),
    ) {
        // "Ring stopped" answers no command. Its pointer is not used: QEMU's
        // model leaves it 0.
        if code == code::RING_STOPPED {
            match &mut self.abort {
                Abort::Asked { stopped, .. } => *stopped = true,
                Abort::No => self.spurious(),
            }
            return;
        }
        let Some(place) = self.commands.index(pointer) else {
            return self.spurious();
        };
        let found = (0..self.used)
            .map(|offset| (self.head + offset) % MAX_COMMANDS)
            .find_map(|at| {
                self.pending[at]
                    .filter(|p| usize::from(p.place) == place)
                    .map(|p| (at, p))
            });
        let Some((at, pending)) = found else {
            return self.spurious();
        };
        // Commands run one after the other: the older ones have run.
        for offset in 0..self.used {
            let older = (self.head + offset) % MAX_COMMANDS;
            if older == at {
                break;
            }
            if let Some(older) = &mut self.pending[older] {
                older.passed = true;
                // A Disable Slot that has run gave its slot back, which may
                // be given out again. If it failed, the doubt mark set when
                // it ends has the slot disabled.
                if let Command::DisableSlot { slot } = older.command {
                    if slot <= self.slots {
                        self.held &= !(1 << slot);
                    }
                }
            }
        }
        let outcome = if code == code::ABORTED {
            match self.abort {
                Abort::Asked { .. } if matches!(pending.command, Command::AddressDevice { .. }) => {
                    Outcome::Aborted
                }
                Abort::Asked { ticket, .. } if ticket == pending.ticket => Outcome::TimedOut,
                // The slow one finished as the abort came, and the next one
                // was hit (4.6.1.2). The controller has undone it: it stays
                // and is put on the ring again. An Enable Slot may not have
                // given its slot back.
                Abort::Asked { .. } => {
                    if matches!(pending.command, Command::EnableSlot { .. }) {
                        self.doubt = true;
                    }
                    return;
                }
                Abort::No => return self.spurious(),
            }
        } else {
            match pending.command {
                Command::EnableSlot { .. } if code == code::SUCCESS => {
                    if slot >= 1 && slot <= self.slots && self.held & 1 << slot == 0 {
                        self.held |= 1 << slot;
                        Outcome::Done { code, slot }
                    } else {
                        Outcome::Nonsense { slot }
                    }
                }
                Command::EnableSlot { .. } | Command::NoOp => Outcome::Done { code, slot: 0 },
                // The slot is the command's, not what the event says.
                Command::AddressDevice { .. }
                | Command::ConfigureEndpoint { .. }
                | Command::EvaluateContext { .. }
                | Command::ResetEndpoint { .. }
                | Command::StopEndpoint { .. }
                | Command::SetDequeue { .. } => Outcome::Done {
                    code,
                    slot: pending.command.slot(),
                },
                Command::DisableSlot { slot } => {
                    if slot <= self.slots && matches!(code, code::SUCCESS | code::SLOT_NOT_ENABLED)
                    {
                        self.held &= !(1 << slot);
                    }
                    Outcome::Done { code, slot }
                }
            }
        };
        self.finish(hw, at, outcome, sink);
    }

    fn spurious(&mut self) {
        self.counts.spurious_completions = self.counts.spurious_completions.saturating_add(1);
    }

    /// Reports the command at `at` of the queue and gives back the places at
    /// its head.
    fn finish(
        &mut self,
        hw: &mut impl Hw,
        at: usize,
        outcome: Outcome,
        sink: &mut impl FnMut(Event),
    ) {
        let Some(Pending {
            ticket, command, ..
        }) = self.pending[at].take()
        else {
            return;
        };
        if matches!(outcome, Outcome::TimedOut | Outcome::Nonsense { .. }) {
            self.doubts(command);
        }
        sink(Event::Command {
            ticket,
            command,
            outcome,
        });
        if at != self.head {
            return;
        }
        while self.used > 0 && self.pending[self.head].is_none() {
            self.head = (self.head + 1) % MAX_COMMANDS;
            self.used -= 1;
        }
        self.restart_clock(hw);
    }

    /// A command whose end is not known may have left a slot enabled that
    /// nobody holds.
    fn doubts(&mut self, command: Command) {
        match command {
            Command::EnableSlot { .. } => self.doubt = true,
            Command::DisableSlot { slot } if slot <= self.slots && self.held & 1 << slot == 0 => {
                self.doubt = true;
            }
            _ => {}
        }
    }

    /// The oldest command's time starts now.
    fn restart_clock(&mut self, hw: &mut impl Hw) {
        if let Some(pending) = self.pending[self.head] {
            self.head_deadline = hw.now().saturating_add(pending.command.limit_ns());
        }
    }

    /// A command that is not answered is aborted; then the ring goes on with
    /// the next (4.6.1.2).
    fn time_limits(&mut self, hw: &mut impl Hw, sink: &mut impl FnMut(Event)) -> Result<(), Dead> {
        let crcr = self.caps.operational + CRCR;
        let now = hw.now();
        match self.abort {
            Abort::No => {
                if self.used == 0 || now < self.head_deadline {
                    return Ok(());
                }
                let Some(pending) = self.pending[self.head] else {
                    return Ok(());
                };
                // Ignored by a ring that is not running (5.4.5), and its
                // address bits would be taken for a pointer: then nothing is
                // written, and the deadline below gives the controller up.
                // QEMU's models never set "running", so there that is how
                // every time-out ends.
                if hw.read32(crcr) & CRCR_CRR != 0 {
                    write_address(hw, &self.caps, crcr, u64::from(CRCR_CA));
                }
                self.abort = Abort::Asked {
                    ticket: pending.ticket,
                    deadline: now.saturating_add(ABORT_NS),
                    stopped: false,
                };
            }
            Abort::Asked {
                ticket,
                deadline,
                stopped,
            } => {
                if !stopped || hw.read32(crcr) & CRCR_CRR != 0 {
                    return if now < deadline {
                        Ok(())
                    } else {
                        Err(Dead::AbortFailed)
                    };
                }
                self.abort = Abort::No;
                // No "aborted" answer need come (4.6.1.2).
                if self.used > 0 && self.pending[self.head].is_some_and(|p| p.ticket == ticket) {
                    // One that timed out may have reached the device too.
                    let outcome = match self.pending[self.head] {
                        Some(Pending {
                            command: Command::AddressDevice { .. },
                            ..
                        }) => Outcome::Aborted,
                        _ => Outcome::TimedOut,
                    };
                    self.finish(hw, self.head, outcome, sink);
                }
                self.restart(hw, sink);
            }
        }
        Ok(())
    }

    /// Starts the stopped command ring anew with the commands still waiting.
    /// The ring is the driver's while it is stopped (4.6.1.1), so nothing is
    /// left to what the controller remembers, nor to what writing `CA` may
    /// have done to its pointer.
    fn restart(&mut self, hw: &mut impl Hw, sink: &mut impl FnMut(Event)) {
        // Those that have run are not run again.
        for offset in 0..self.used {
            let at = (self.head + offset) % MAX_COMMANDS;
            if self.pending[at].is_some_and(|p| p.passed)
                && let Some(Pending {
                    ticket, command, ..
                }) = self.pending[at].take()
            {
                self.doubts(command);
                sink(Event::Command {
                    ticket,
                    command,
                    outcome: Outcome::TimedOut,
                });
            }
        }
        self.commands = CommandRing::new(hw, self.memory);
        // Closed up in place: a command only moves towards the head.
        let mut count = 0;
        for offset in 0..self.used {
            if let Some(mut pending) = self.pending[(self.head + offset) % MAX_COMMANDS].take() {
                let (parameter, control) = pending.command.trb();
                // Below 256.
                pending.place = self.commands.push(hw, parameter, 0, control) as u16;
                self.pending[(self.head + count) % MAX_COMMANDS] = Some(pending);
                count += 1;
            }
        }
        self.used = count;
        hw.release();
        let crcr = self.caps.operational + CRCR;
        write_address(hw, &self.caps, crcr, self.commands.start_value());
        if count > 0 {
            self.restart_clock(hw);
            self.ring_doorbell(hw);
        }
    }

    /// Reports every command still pending as [`Outcome::Lost`] and takes no
    /// more. To be called before the controller is reset, so that each command
    /// ends once.
    pub fn abandon(&mut self, mut sink: impl FnMut(Event)) {
        self.dead.get_or_insert(Dead::Halted);
        for offset in 0..self.used {
            let place = (self.head + offset) % MAX_COMMANDS;
            if let Some(Pending {
                ticket, command, ..
            }) = self.pending[place].take()
            {
                sink(Event::Command {
                    ticket,
                    command,
                    outcome: Outcome::Lost,
                });
            }
        }
        self.used = 0;
    }

    /// Stops the controller for good: [`Controller::abandon`], then
    /// [`crate::halt`]. After an error the memory is not free: it is so once a
    /// later `halt` succeeds.
    pub fn stop(mut self, hw: &mut impl Hw, sink: impl FnMut(Event)) -> Result<Halted, Failed> {
        self.abandon(sink);
        halt(hw, &self.caps)
    }

    /// What port `port` reads now. `None` for a port no protocol names.
    pub fn port(&self, hw: &mut impl Hw, port: u8) -> Option<PortStatus> {
        self.ports.status(hw, &self.caps, port)
    }

    /// Resets a port with a device on it: a USB 2 port is enabled by this only
    /// (4.3). [`PortEvent::Enabled`] or [`PortEvent::Failed`] follows. False
    /// if there is no device that was announced, or a reset is under way.
    ///
    /// Only one device may be in the default state at a time (4.5.3): that is
    /// for the caller to keep.
    pub fn reset_port(&mut self, hw: &mut impl Hw, port: u8) -> bool {
        self.dead.is_none() && self.ports.reset(hw, &self.caps, port)
    }

    /// Disables a USB 2 port; nothing for another. [`Controller::reset_port`]
    /// enables it again.
    pub fn disable_port(&mut self, hw: &mut impl Hw, port: u8) {
        if self.dead.is_none() {
            self.ports.disable(hw, &self.caps, port);
        }
    }

    /// The next time [`Controller::poll`] has something to do without an
    /// interrupt.
    pub fn next_deadline(&self) -> Option<u64> {
        if self.dead.is_some() {
            return None;
        }
        let command = match self.abort {
            Abort::Asked { deadline, .. } => Some(deadline),
            Abort::No => (self.used > 0).then_some(self.head_deadline),
        };
        [command, self.ports.next_deadline()]
            .into_iter()
            .flatten()
            .min()
    }
}
