//! The running controller: commands with time limits, the events, and through
//! them the ports.

use crate::caps::Caps;
use crate::ports::{PortEvent, PortStatus, Ports};
use crate::regs::*;
use crate::ring::{CommandRing, EVENT_TRBS, EventRing, MAX_COMMANDS, trb};
use crate::start::{Failed, Halted, halt};
use crate::{Hw, write_address};

/// How long a command may take (`docs/design-usb.md` 6.3; Address Device,
/// which waits for the device, will have longer: each command has its own).
pub const COMMAND_NS: u64 = 1_000_000_000;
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
    /// The command ring has stopped.
    pub const RING_STOPPED: u8 = 24;
    /// This command was aborted.
    pub const ABORTED: u8 = 25;
    /// An event was lost inside the controller.
    pub const EVENT_LOST: u8 = 32;
}

/// The commands that need no context (`xHCI` 4.6).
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
}

impl Command {
    /// How long it may take once it is the oldest on the ring.
    fn limit_ns(self) -> u64 {
        match self {
            Command::NoOp | Command::EnableSlot { .. } | Command::DisableSlot { .. } => COMMAND_NS,
        }
    }

    /// The TRB's fourth word without the cycle bit (6.4.3). These commands
    /// have no parameter and no status word.
    fn control(self) -> u32 {
        let (kind, rest) = match self {
            Command::NoOp => (trb::NO_OP, 0),
            Command::EnableSlot { slot_type } => {
                (trb::ENABLE_SLOT, u32::from(slot_type & 31) << 16)
            }
            Command::DisableSlot { slot } => (trb::DISABLE_SLOT, u32::from(slot) << 24),
        };
        kind << trb::TYPE_SHIFT | rest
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
    place: usize,
    /// How long it may take.
    limit: u64,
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
        let place = self.commands.push(hw, 0, 0, command.control());
        let limit = command.limit_ns();
        self.pending[(self.head + self.used) % MAX_COMMANDS] = Some(Pending {
            ticket,
            command,
            place,
            limit,
        });
        if self.used == 0 {
            self.head_deadline = hw.now().saturating_add(limit);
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
    pub fn poll(&mut self, hw: &mut impl Hw, mut sink: impl FnMut(Event)) -> Result<bool, Dead> {
        if let Some(dead) = self.dead {
            return Err(dead);
        }
        let result = self.run(hw, &mut sink);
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

    fn run(&mut self, hw: &mut impl Hw, sink: &mut impl FnMut(Event)) -> Result<bool, Dead> {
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
        while taken < EVENT_TRBS {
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
        Ok(taken == EVENT_TRBS)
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
                    .filter(|p| p.place == place)
                    .map(|p| (at, p))
            });
        let Some((at, pending)) = found else {
            return self.spurious();
        };
        let outcome = if code == code::ABORTED {
            match self.abort {
                Abort::Asked { ticket, .. } if ticket == pending.ticket => Outcome::TimedOut,
                // The slow one finished as the abort came, and the next one
                // was hit (4.6.1.2). The controller has undone it: it stays
                // and is put on the ring again. (An Address Device may have
                // reached the device all the same; asking again then fails,
                // and says so.)
                Abort::Asked { .. } => return,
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
            match command {
                Command::EnableSlot { .. } => self.doubt = true,
                Command::DisableSlot { slot }
                    if slot <= self.slots && self.held & 1 << slot == 0 =>
                {
                    self.doubt = true;
                }
                _ => {}
            }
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

    /// The oldest command's time starts now.
    fn restart_clock(&mut self, hw: &mut impl Hw) {
        if let Some(pending) = self.pending[self.head] {
            self.head_deadline = hw.now().saturating_add(pending.limit);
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
                    self.finish(hw, self.head, Outcome::TimedOut, sink);
                }
                self.restart(hw);
            }
        }
        Ok(())
    }

    /// Starts the stopped command ring anew with the commands still waiting.
    /// The ring is the driver's while it is stopped (4.6.1.1), so nothing is
    /// left to what the controller remembers, nor to what writing `CA` may
    /// have done to its pointer.
    fn restart(&mut self, hw: &mut impl Hw) {
        self.commands = CommandRing::new(hw, self.memory);
        // Closed up in place: a command only moves towards the head.
        let mut count = 0;
        for offset in 0..self.used {
            if let Some(mut pending) = self.pending[(self.head + offset) % MAX_COMMANDS].take() {
                pending.place = self.commands.push(hw, 0, 0, pending.command.control());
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
