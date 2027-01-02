//! A stick as a disk: the start, reads, writes and what ends them.

use crate::bot::{self, Broken, Carried, Data, Fault, Residue};
use crate::pipe::{Pipe, PipeError};
use crate::scsi::{self, Cdb, Inquiry, Sense, asc, key, opcode};
use crate::{
    ATTENTIONS, CALL_BUDGET_NS, COMMAND_MAX, COMMAND_PATIENCE_NS, OVERRUN_NS, PROBE_PATIENCE_NS, READY_PATIENCE_NS,
    READY_PAUSE_NS, RECOVERY_RESERVE_NS, TRIES, UNITS_MAX,
};

#[cfg(feature = "write")]
use crate::FLUSH_PATIENCE_NS;

/// The largest block this crate takes.
const BLOCK_MAX: usize = 4096;
/// Looks at a unit that is not ready, at most, whatever the clock says.
const LOOKS: u32 = 200;

/// Why a request was not done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// [`Disk::start`] has not succeeded.
    NotStarted,
    /// The stick left. Ends the disk.
    Removed,
    /// The medium may be another one, or the device reset itself. Ends the
    /// disk.
    Changed,
    /// No medium. Ends the disk.
    NoMedium,
    /// Recovery failed, or two commands in a row were not answered. Ends the
    /// disk.
    Failed,
    /// No unit is a disk that can be used.
    NoDisk,
    /// The pipe takes less than one block.
    Pipe,
    /// The blocks are not all on the disk.
    OutOfRange,
    /// The buffer is not a whole number of blocks.
    BadBuffer,
    /// The stick is write protected.
    WriteProtected,
    /// The medium failed, at or after this block.
    Medium(u64),
    /// The command failed, with this sense.
    Command(Sense),
    /// Less data moved than the command asked for.
    Short,
    /// The transport got out of step, and was recovered.
    Transport,
    /// The time for this call ran out.
    TimedOut,
    /// Writes that were reported done may not be on the medium. No flush says
    /// otherwise before the mark is taken and the disk started again.
    WritesLost,
}

impl Error {
    /// Of a read: whether the stick said that the medium does not read there.
    /// Any other error may be gone the next time.
    pub const fn unread(self) -> bool {
        matches!(self, Error::Medium(_))
    }
}

/// What a unit turned out to be at the start.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Unit {
    /// The device has no such unit, or an earlier one was taken: nothing was
    /// sent to it.
    #[default]
    NotTried,
    /// The disk.
    Chosen,
    /// Not a direct access device.
    NotDisk,
    /// No medium: an empty slot.
    NoMedium,
    /// Did not become ready in time.
    NotReady,
    /// A block size or capacity this crate does not take.
    Unsupported,
    /// Its commands failed.
    Broken,
}

/// Whether the stick says it may be written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protect {
    /// It is not write protected.
    No,
    /// It is.
    Yes,
    /// It did not answer `MODE SENSE`.
    Unknown,
}

/// What was put right at the start.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Notes {
    /// `GET_MAX_LUN` was not answered.
    pub no_max_lun: bool,
    /// The capacity was one block too large.
    pub one_too_many: bool,
    /// `READ CAPACITY (10)` passed, all there, with a residue: a read whose
    /// bytes all arrive is taken as whole whatever its residue says.
    pub wrong_residue: bool,
}

/// The disk that was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    /// Its unit number.
    pub lun: u8,
    /// Units the device has.
    pub units: u8,
    /// Bytes of a block: 512 or 4096.
    pub block_size: u32,
    /// Blocks.
    pub blocks: u64,
    /// The medium can be taken out.
    pub removable: bool,
    /// Write protection.
    pub protect: Protect,
    /// Whether the stick takes `SYNCHRONIZE CACHE`: `None` until it was
    /// asked, before the first write.
    #[cfg(feature = "write")]
    pub flush: Option<bool>,
    /// Printable ASCII.
    pub vendor: [u8; 8],
    /// Printable ASCII.
    pub product: [u8; 16],
    /// Printable ASCII.
    pub revision: [u8; 4],
    /// What was put right.
    pub notes: Notes,
}

/// What became of the blocks a failed write did not report as done.
#[cfg(feature = "write")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// They were not changed.
    NotDone,
    /// Those of the command that failed may hold the old data, the new, or
    /// part of each. Those after it were not sent.
    Unknown,
}

/// In every image that holds code that can send a `WRITE`, and in no other:
/// what the boot scripts look for to tell the write build apart.
#[cfg(feature = "write")]
static WRITE_MARK: &str = "nacre-usbstor: this image can send WRITE(10) to a stick";

/// Why [`Disk::write_from`] did not write everything. `done` blocks from the
/// first were reported written; nothing after the piece that failed was sent.
#[cfg(feature = "write")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FromError {
    /// The source could not give a piece: nothing of that piece was sent.
    Source {
        /// Blocks written before it.
        done: u64,
    },
    /// A write failed.
    Write(WriteError),
}

/// A write that did not finish.
#[cfg(feature = "write")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteError {
    /// Blocks from the first that the stick said it wrote. They are durable
    /// only after a flush.
    pub done: u64,
    /// The rest.
    pub outcome: Outcome,
    /// Why.
    pub error: Error,
}

/// What a flush did.
#[cfg(feature = "write")]
#[must_use]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flushed {
    /// The stick says all completed writes are on the medium.
    Done,
    /// The stick has no `SYNCHRONIZE CACHE`: nothing says whether the writes
    /// are on the medium.
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Stopped,
    Running,
    Dead(Error),
}

/// Why one command did not pass.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(not(feature = "write"), allow(dead_code))]
enum Fail {
    /// The disk has ended. `started` as in [`Fault`].
    Dead { error: Error, started: bool },
    /// The transport broke and was recovered.
    Transport { timeout: bool, started: bool },
    /// The device failed the command.
    Command(Sense),
}

impl Fail {
    fn error(self) -> Error {
        match self {
            Fail::Dead { error, .. } => error,
            Fail::Transport { timeout: true, .. } => Error::TimedOut,
            Fail::Transport { .. } => Error::Transport,
            Fail::Command(s) => Error::Command(s),
        }
    }
}

/// What a read of one of the last blocks said.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Probe {
    Yes,
    /// Out of range at the first try, or a failure at every try.
    Missing,
    Unsure,
}

/// The time limits of one call.
#[derive(Clone, Copy)]
struct Times {
    /// No command is sent or waited for past this.
    command: u64,
    /// Recovery may go on to this.
    end: u64,
}

/// 2/04/01: the unit is becoming ready.
fn becoming(sense: Sense) -> bool {
    sense.key == key::NOT_READY && sense.asc == asc::NOT_READY_CAUSE && sense.ascq == 1
}

/// A stick behind one mass storage interface. See the crate's documentation.
pub struct Disk<P> {
    pipe: P,
    interface: u8,
    tag: u32,
    state: State,
    info: Option<Info>,
    units: [Unit; UNITS_MAX],
    /// Commands in a row that were not answered.
    timeouts: u32,
    /// A reset recovery since the last command that passed.
    reset: bool,
    /// Writes since the last flush that passed.
    dirty: bool,
    /// Writes were lost, and the caller has not taken the mark.
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    lost: bool,
    /// The transport failed under a `WRITE` since the last start.
    #[cfg(feature = "write")]
    write_broke: bool,
    /// Writes were lost since the last start.
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    tainted: bool,
    /// [`Notes::wrong_residue`].
    wrong_residue: bool,
    /// The residue of the last command that passed.
    residue: u32,
    /// Recoveries with a stalled class reset since a command was carried.
    unreset: u32,
    /// The sense of the last command that failed arrived from the device.
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    sensed: bool,
    /// Bytes the data stage of the last command that failed moved.
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    moved: usize,
}

impl<P: Pipe> Disk<P> {
    /// A disk that is not started. Nothing is sent.
    pub fn new(pipe: P, interface: u8) -> Disk<P> {
        Disk {
            pipe,
            interface,
            tag: 0,
            state: State::Stopped,
            info: None,
            units: [Unit::NotTried; UNITS_MAX],
            timeouts: 0,
            reset: false,
            dirty: false,
            lost: false,
            #[cfg(feature = "write")]
            write_broke: false,
            tainted: false,
            wrong_residue: false,
            residue: 0,
            unreset: 0,
            sensed: false,
            moved: 0,
        }
    }

    /// The pipe.
    pub fn pipe(&mut self) -> &mut P {
        &mut self.pipe
    }

    /// The disk, while it is started.
    pub fn info(&self) -> Option<&Info> {
        match self.state {
            State::Running => self.info.as_ref(),
            _ => None,
        }
    }

    /// What each unit turned out to be at the last start.
    pub fn units(&self) -> &[Unit; UNITS_MAX] {
        &self.units
    }

    fn times(&mut self) -> Times {
        self.times_within(CALL_BUDGET_NS)
    }

    /// The limits of a call that may take `budget`, [`CALL_BUDGET_NS`] at
    /// most: no command is sent once less than the recovery's reserve is left.
    fn times_within(&mut self, budget: u64) -> Times {
        let now = self.pipe.now_ns();
        let budget = budget.min(CALL_BUDGET_NS);
        Times {
            command: now.saturating_add(budget.saturating_sub(RECOVERY_RESERVE_NS)),
            end: now.saturating_add(budget),
        }
    }

    /// Waits before another look, unless the call's time is nearly up.
    fn pause(&mut self, times: Times) {
        if self.pipe.now_ns().saturating_add(READY_PAUSE_NS) < times.command {
            self.pipe.sleep_ns(READY_PAUSE_NS);
        }
    }

    /// Writes that were waiting for a flush may be gone.
    fn lose(&mut self) {
        self.lost = true;
        self.tainted = true;
        // Nothing is waiting any more that the mark does not cover, so that a
        // start after it has been taken does not make it again.
        self.dirty = false;
    }

    fn die(&mut self, error: Error) -> Error {
        if self.dirty {
            self.lose();
        }
        self.state = State::Dead(error);
        error
    }

    /// Whether writes that were reported done, or that ended unknown in a
    /// transport fault, may not be on the medium, and nobody has taken note.
    #[cfg(feature = "write")]
    pub fn lost_writes(&self) -> bool {
        self.lost
    }

    /// Whether the transport failed under a `WRITE` since the last start:
    /// under its command, its data or its status, whether or not anything can
    /// have reached the medium. A caller that has told its client that the
    /// write failed should not go on with the same session.
    #[cfg(feature = "write")]
    pub fn write_broke(&self) -> bool {
        self.write_broke
    }

    /// Takes the mark, which no start clears. Flushes say
    /// [`Error::WritesLost`] while it is there, and until the next start if it
    /// was made since the last.
    #[cfg(feature = "write")]
    pub fn take_lost_writes(&mut self) -> bool {
        core::mem::take(&mut self.lost)
    }

    fn running(&self) -> Result<Info, Error> {
        match (self.state, self.info) {
            (State::Running, Some(info)) => Ok(info),
            (State::Dead(e), _) => Err(e),
            _ => Err(Error::NotStarted),
        }
    }

    /// One command as the transport carries it, recovered if it broke.
    fn carry(&mut self, lun: u8, cdb: &Cdb, data: Data<'_>, limit: u64, times: Times) -> Result<Carried, Fail> {
        if let State::Dead(error) = self.state {
            return Err(Fail::Dead { error, started: false });
        }
        if self.pipe.now_ns() >= times.command {
            return Err(Fail::Transport {
                timeout: true,
                started: false,
            });
        }
        let policy = match cdb.bytes().first() {
            Some(
                &(opcode::INQUIRY
                | opcode::REQUEST_SENSE
                | opcode::MODE_SENSE_6
                | opcode::READ_CAPACITY_10
                | opcode::SERVICE_ACTION_IN_16),
            ) => Residue::Arrived,
            Some(&(opcode::READ_10 | opcode::READ_16)) if self.wrong_residue => Residue::IfWhole,
            _ => Residue::Strict,
        };
        self.tag = self.tag.wrapping_add(1);
        match bot::transport(&mut self.pipe, self.tag, lun, cdb, data, policy, (limit, times.command)) {
            Ok(carried) => {
                self.timeouts = 0;
                self.unreset = 0;
                Ok(carried)
            }
            Err(fault) => Err(self.recover(fault, times)),
        }
    }

    fn recover(&mut self, fault: Fault, times: Times) -> Fail {
        let Fault { broken, started } = fault;
        let dead = |error| Fail::Dead { error, started };
        if broken == Broken::Gone {
            return dead(self.die(Error::Removed));
        }
        // A device that hung or lost its place may have reset itself, and its
        // cache with it, without ever saying so.
        if self.dirty {
            self.lose();
        }
        let timeout = broken == Broken::Timeout;
        self.timeouts = if timeout { self.timeouts + 1 } else { 0 };
        self.reset = true;
        // Later than a pipe that keeps its limits can make it: the clock
        // jumped. A stick is not given up for that; recovery has its time.
        let now = self.pipe.now_ns();
        let end = if now > times.command.saturating_add(OVERRUN_NS) {
            times.end.max(now.saturating_add(RECOVERY_RESERVE_NS))
        } else {
            times.end
        };
        match bot::reset_recovery(&mut self.pipe, self.interface, end) {
            Err(PipeError::Gone) => dead(self.die(Error::Removed)),
            Err(_) => dead(self.die(Error::Failed)),
            Ok(stalled) => {
                self.unreset = if stalled { self.unreset + 1 } else { 0 };
                if self.timeouts >= 2 || self.unreset >= 2 {
                    dead(self.die(Error::Failed))
                } else {
                    Fail::Transport { timeout, started }
                }
            }
        }
    }

    /// One command, with its sense if the device failed it. Returns the bytes
    /// of data.
    fn command(&mut self, lun: u8, cdb: &Cdb, data: Data<'_>, limit: u64, times: Times) -> Result<usize, Fail> {
        let carried = self.carry(lun, cdb, data, limit, times)?;
        if carried.passed {
            self.reset = false;
            self.residue = carried.residue;
            return Ok(carried.valid);
        }
        self.sensed = false;
        self.moved = carried.moved;
        let mut sense = [0; scsi::SENSE_BYTES];
        let got = self.carry(
            lun,
            &Cdb::request_sense(),
            Data::In(&mut sense),
            COMMAND_PATIENCE_NS,
            times,
        );
        match got {
            Ok(c) => {
                let valid = if c.passed { c.valid } else { 0 };
                let sense = sense.get(..valid).unwrap_or(&[]);
                self.sensed = matches!(sense.first().map(|b| b & 0x7f), Some(0x70..=0x73));
                let sense = Sense::parse(sense);
                if sense.deferred && self.dirty {
                    self.lose();
                }
                Err(Fail::Command(sense))
            }
            Err(Fail::Dead { error, .. }) => Err(Fail::Dead { error, started: true }),
            Err(_) => Err(Fail::Command(Sense::default())),
        }
    }

    /// What a failed command of a running disk says about the disk: `Err` ends
    /// it. A reset that this driver asked for may be told once by a unit
    /// attention, unless writes are waiting for a flush. A failure without
    /// sense ends it: the device has dropped what it had to tell, which may
    /// have been that the medium is another one.
    fn judge(&mut self, fail: Fail) -> Result<(), Error> {
        match fail {
            Fail::Dead { error, .. } => Err(error),
            Fail::Command(s) if s.key == key::NO_SENSE => Err(self.die(Error::Changed)),
            Fail::Command(s) if s.key == key::UNIT_ATTENTION => {
                if s.asc == asc::RESET && self.reset && !self.dirty && !self.tainted && !cfg!(feature = "strict-attention") {
                    self.reset = false;
                    Ok(())
                } else {
                    Err(self.die(Error::Changed))
                }
            }
            Fail::Command(s) if s.key == key::NOT_READY && s.asc == asc::NO_MEDIUM => Err(self.die(Error::NoMedium)),
            _ => Ok(()),
        }
    }

    /// For a unit that says it is becoming ready: waits and says to ask again,
    /// for [`READY_PATIENCE_NS`] from the first time, within the call's time.
    /// At most [`LOOKS`] times, whatever the clock says.
    fn becoming_ready(&mut self, sense: Sense, until: &mut Option<(u64, u32)>, times: Times) -> bool {
        if !becoming(sense) {
            return false;
        }
        let now = self.pipe.now_ns();
        let (until, waits) = until.get_or_insert((now.saturating_add(READY_PATIENCE_NS), 0));
        if *waits == LOOKS || now.saturating_add(READY_PAUSE_NS) >= (*until).min(times.command) {
            return false;
        }
        *waits += 1;
        self.pipe.sleep_ns(READY_PAUSE_NS);
        true
    }

    /// Finds the units and takes the first that can be used. Also after the
    /// disk has ended. Takes at most [`CALL_BUDGET_NS`], of which each unit
    /// gets its share of what is left, so that all are reached.
    ///
    /// Writes that were waiting for a flush are marked lost: nothing says the
    /// stick still has them. See [`Disk::take_lost_writes`].
    pub fn start(&mut self) -> Result<Info, Error> {
        #[cfg(feature = "write")]
        {
            self.write_broke = false;
        }
        if self.dirty {
            self.lost = true;
        }
        self.state = State::Stopped;
        self.info = None;
        self.units = [Unit::NotTried; UNITS_MAX];
        self.reset = false;
        self.dirty = false;
        self.tainted = false;
        let times = self.times();
        if self.pipe.max_transfer() < BLOCK_MAX {
            return Err(Error::Pipe);
        }
        let (max, silent) = match bot::max_lun(&mut self.pipe, self.interface, times.command) {
            Ok(found) => found,
            Err(_) => return Err(self.die(Error::Removed)),
        };
        let mut empty = false;
        let mut failed = false;
        for lun in 0..=max {
            self.timeouts = 0;
            self.unreset = 0;
            self.wrong_residue = false;
            let now = self.pipe.now_ns();
            let share = times.command.saturating_sub(now) / u64::from(max - lun + 1);
            let command = now.saturating_add(share);
            let own = Times {
                command,
                end: command.saturating_add(RECOVERY_RESERVE_NS).min(times.end),
            };
            let found = self.unit(lun, own);
            match self.state {
                State::Dead(Error::Removed) => return Err(Error::Removed),
                // This unit broke the transport; the next is still asked.
                State::Dead(_) => {
                    failed = true;
                    self.state = State::Stopped;
                    self.units[usize::from(lun)] = Unit::Broken;
                    continue;
                }
                _ => {}
            }
            match found {
                Ok(mut info) => {
                    info.units = max + 1;
                    info.notes.no_max_lun = silent;
                    self.units[usize::from(lun)] = Unit::Chosen;
                    self.info = Some(info);
                    self.state = State::Running;
                    return Ok(info);
                }
                Err(unit) => {
                    self.units[usize::from(lun)] = unit;
                    empty |= unit == Unit::NoMedium;
                }
            }
        }
        Err(if empty {
            Error::NoMedium
        } else if failed {
            self.die(Error::Failed)
        } else {
            Error::NoDisk
        })
    }

    /// Sends a command of the start until it passes: [`TRIES`] times, and the
    /// first [`ATTENTIONS`] unit attentions not counted.
    fn ask(&mut self, lun: u8, cdb: &Cdb, data: &mut [u8], times: Times) -> Result<usize, Unit> {
        let mut tries = 0;
        let mut attentions = 0;
        while tries < TRIES {
            data.fill(0);
            match self.command(lun, cdb, Data::In(data), COMMAND_PATIENCE_NS, times) {
                Ok(n) => return Ok(n),
                Err(Fail::Dead { .. }) => break,
                Err(Fail::Command(s)) if s.key == key::NOT_READY && s.asc == asc::NO_MEDIUM => {
                    return Err(Unit::NoMedium);
                }
                Err(Fail::Command(s)) if s.key == key::UNIT_ATTENTION && attentions < ATTENTIONS => attentions += 1,
                Err(_) => tries += 1,
            }
        }
        Err(Unit::Broken)
    }

    /// Waits for the unit: the unit attention of the start, a medium that is
    /// becoming ready, and a unit that has to be started.
    fn ready(&mut self, lun: u8, times: Times) -> Result<(), Unit> {
        let until = self.pipe.now_ns().saturating_add(READY_PATIENCE_NS);
        let mut start = true;
        for _ in 0..LOOKS {
            match self.command(lun, &Cdb::test_unit_ready(), Data::None, COMMAND_PATIENCE_NS, times) {
                Ok(_) => return Ok(()),
                Err(Fail::Dead { .. }) => return Err(Unit::Broken),
                Err(Fail::Command(s)) if s.key == key::NOT_READY && s.asc == asc::NO_MEDIUM => {
                    return Err(Unit::NoMedium);
                }
                Err(Fail::Command(s)) if s.key == key::UNIT_ATTENTION => {}
                Err(Fail::Command(s))
                    if start && s.key == key::NOT_READY && s.asc == asc::NOT_READY_CAUSE && s.ascq == 2 =>
                {
                    start = false;
                    // What it answers is seen at the next look.
                    let _ = self.command(lun, &Cdb::start_unit(), Data::None, COMMAND_PATIENCE_NS, times);
                }
                Err(_) => self.pause(times),
            }
            if self.pipe.now_ns() >= until.min(times.command) {
                break;
            }
        }
        Err(Unit::NotReady)
    }

    fn unit(&mut self, lun: u8, times: Times) -> Result<Info, Unit> {
        let mut data = [0; scsi::INQUIRY_BYTES];
        let n = self.ask(lun, &Cdb::inquiry(), &mut data, times)?;
        let inquiry = data.get(..n).and_then(Inquiry::parse).ok_or(Unit::Broken)?;
        if !inquiry.disk {
            return Err(Unit::NotDisk);
        }
        self.ready(lun, times)?;

        // What may consume a unit attention without acting on it comes before
        // the capacity is read, so that the capacity is of the medium there is.
        let mut data = [0; scsi::MODE_BYTES];
        let protect = match self.command(lun, &Cdb::mode_sense(), Data::In(&mut data), COMMAND_PATIENCE_NS, times) {
            Ok(n) => match data.get(..n).and_then(scsi::write_protected) {
                Some(true) => Protect::Yes,
                Some(false) => Protect::No,
                None => Protect::Unknown,
            },
            Err(Fail::Dead { .. }) => return Err(Unit::Broken),
            Err(_) => Protect::Unknown,
        };

        let mut data = [0; scsi::CAPACITY_10_BYTES];
        let n = self.ask(lun, &Cdb::read_capacity_10(), &mut data, times)?;
        let (last, size) = data.get(..n).and_then(scsi::capacity_10).ok_or(Unit::Broken)?;
        self.wrong_residue = self.residue != 0;
        let (last, size) = if last == u32::MAX {
            let mut data = [0; scsi::CAPACITY_16_BYTES];
            let n = self.ask(lun, &Cdb::read_capacity_16(), &mut data, times)?;
            data.get(..n).and_then(scsi::capacity_16).ok_or(Unit::Broken)?
        } else {
            (u64::from(last), size)
        };
        let blocks = last.checked_add(1).ok_or(Unit::Unsupported)?;
        if !matches!(size, 512 | 4096) || blocks.checked_mul(u64::from(size)).is_none() {
            return Err(Unit::Unsupported);
        }

        let mut info = Info {
            lun,
            units: 1,
            block_size: size,
            blocks,
            removable: inquiry.removable,
            protect,
            #[cfg(feature = "write")]
            flush: None,
            vendor: inquiry.vendor,
            product: inquiry.product,
            revision: inquiry.revision,
            notes: Notes {
                wrong_residue: self.wrong_residue,
                ..Notes::default()
            },
        };
        if self.one_too_many(lun, blocks, size as usize, times)? {
            info.blocks -= 1;
            info.notes.one_too_many = true;
        }

        Ok(info)
    }

    /// Whether the block `number` can be read. A medium that may be another
    /// one is an error: the capacity would not be its.
    fn readable(&mut self, lun: u8, number: u64, size: usize, times: Times) -> Result<Probe, Unit> {
        let mut block = [0; BLOCK_MAX];
        let data = block.get_mut(..size).ok_or(Unit::Unsupported)?;
        let mut failures = 0;
        let mut attentions = 0;
        // A block that the medium has lost is there all the same.
        let mut bad = false;
        while failures < TRIES {
            // Some sticks never answer for a block they do not have: here
            // that does not end them.
            self.timeouts = 0;
            match self.command(lun, &Cdb::read(number, 1), Data::In(data), PROBE_PATIENCE_NS, times) {
                Ok(n) if n == size => return Ok(Probe::Yes),
                Ok(_) => failures += 1,
                Err(Fail::Command(s)) if s.key == key::UNIT_ATTENTION && s.asc == asc::RESET => {
                    if attentions == ATTENTIONS {
                        return Ok(Probe::Unsure);
                    }
                    attentions += 1;
                }
                Err(Fail::Command(s)) if s.key == key::UNIT_ATTENTION => return Err(Unit::Broken),
                Err(Fail::Command(s)) if s.key == key::NOT_READY && s.asc == asc::NO_MEDIUM => {
                    return Err(Unit::NoMedium);
                }
                Err(Fail::Command(s))
                    if failures == 0 && s.key == key::ILLEGAL_REQUEST && s.asc == asc::OUT_OF_RANGE && !s.deferred =>
                {
                    return Ok(Probe::Missing);
                }
                Err(Fail::Dead { .. }) => return Err(Unit::Broken),
                Err(fail) => {
                    bad |= matches!(fail, Fail::Command(s) if s.key == key::MEDIUM_ERROR && !s.deferred);
                    failures += 1;
                }
            }
        }
        Ok(if bad { Probe::Unsure } else { Probe::Missing })
    }

    fn one_too_many(&mut self, lun: u8, blocks: u64, size: usize, times: Times) -> Result<bool, Unit> {
        Ok(blocks >= 2
            && self.readable(lun, blocks - 1, size, times)? == Probe::Missing
            && self.readable(lun, blocks - 2, size, times)? == Probe::Yes)
    }

    #[cfg(feature = "write")]
    fn set_flush(&mut self, flush: bool) {
        if let Some(info) = self.info.as_mut() {
            info.flush = Some(flush);
        }
    }

    /// Asks whether the stick takes `SYNCHRONIZE CACHE`, before the first
    /// write, so that the answer is known before anything relies on it. Only
    /// with nothing waiting: it is a real flush, and [`Disk::flush`] says what
    /// becomes of those. A stick that does not answer has none. A transport
    /// that broke otherwise, or sense with key 0, leaves it open.
    #[cfg(feature = "write")]
    fn probe_flush(&mut self, lun: u8, times: Times) -> Result<(), Error> {
        let cdb = Cdb::synchronize_cache();
        match self.command(lun, &cdb, Data::None, COMMAND_PATIENCE_NS, times) {
            Ok(_) => self.set_flush(true),
            Err(Fail::Transport { timeout, started }) => {
                if timeout && started {
                    self.set_flush(false);
                }
                // The write that follows is not the one to give up on.
                self.timeouts = 0;
            }
            // The stick sent sense, and it names nothing.
            Err(Fail::Command(s)) if s.key == key::NO_SENSE && self.sensed => {}
            Err(fail) => {
                self.judge(fail)?;
                if matches!(fail, Fail::Command(s) if s.key == key::ILLEGAL_REQUEST && !s.deferred) {
                    self.set_flush(false);
                }
            }
        }
        Ok(())
    }

    /// Asks whether the disk is still there with the same medium. For a card
    /// reader, between requests.
    pub fn check(&mut self) -> Result<(), Error> {
        let info = self.running()?;
        let times = self.times();
        let mut last = Error::Transport;
        let mut tries = 0;
        let mut until = None;
        while tries < TRIES {
            match self.command(
                info.lun,
                &Cdb::test_unit_ready(),
                Data::None,
                COMMAND_PATIENCE_NS,
                times,
            ) {
                Ok(_) => return Ok(()),
                Err(fail) => {
                    self.judge(fail)?;
                    last = fail.error();
                    if matches!(fail, Fail::Command(s) if self.becoming_ready(s, &mut until, times)) {
                        continue;
                    }
                }
            }
            tries += 1;
        }
        Err(last)
    }

    /// The blocks `block..` that `bytes` of buffer hold, checked; and the most
    /// blocks of one command.
    fn span(&mut self, info: Info, block: u64, bytes: usize) -> Result<(u64, usize), Error> {
        let size = info.block_size as usize;
        if !bytes.is_multiple_of(size) {
            return Err(Error::BadBuffer);
        }
        let count = (bytes / size) as u64;
        if block.checked_add(count).is_none_or(|end| end > info.blocks) {
            return Err(Error::OutOfRange);
        }
        let chunk = self.pipe.max_transfer().min(COMMAND_MAX) / size * size;
        if chunk == 0 {
            return Err(Error::Pipe);
        }
        Ok((count, chunk))
    }

    /// Reads whole blocks from `block`. On an error the buffer holds zeros.
    pub fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), Error> {
        self.read_within(block, buffer, CALL_BUDGET_NS)
    }

    /// As [`Disk::read`], as part of a call that has `budget_ns` left: a
    /// caller that moves more than one buffer for one client shares one budget
    /// between them. With no more than [`RECOVERY_RESERVE_NS`] left nothing is
    /// sent, and the answer is [`Error::TimedOut`].
    pub fn read_within(&mut self, block: u64, buffer: &mut [u8], budget_ns: u64) -> Result<(), Error> {
        let result = self.read_into(block, buffer, budget_ns);
        if result.is_err() {
            buffer.fill(0);
        }
        result
    }

    fn read_into(&mut self, block: u64, buffer: &mut [u8], budget: u64) -> Result<(), Error> {
        let info = self.running()?;
        let (_, chunk) = self.span(info, block, buffer.len())?;
        let size = info.block_size as usize;
        let times = self.times_within(budget);
        let mut at = block;
        for part in buffer.chunks_mut(chunk) {
            let count = (part.len() / size) as u32;
            self.read_command(info.lun, at, count, part, times)?;
            at += u64::from(count);
        }
        Ok(())
    }

    fn read_command(&mut self, lun: u8, block: u64, count: u32, part: &mut [u8], times: Times) -> Result<(), Error> {
        let mut last = Error::Transport;
        let mut tries = 0;
        let mut until = None;
        while tries < TRIES {
            let cdb = Cdb::read(block, count);
            match self.command(lun, &cdb, Data::In(part), COMMAND_PATIENCE_NS, times) {
                Ok(n) if n == part.len() => return Ok(()),
                Ok(_) => last = Error::Short,
                Err(fail) => {
                    self.judge(fail)?;
                    last = fail.error();
                    // A deferred error is not about these blocks.
                    if let Fail::Command(s) = fail
                        && !s.deferred
                    {
                        if self.becoming_ready(s, &mut until, times) {
                            continue;
                        }
                        match s.key {
                            key::ILLEGAL_REQUEST if s.asc == asc::OUT_OF_RANGE => return Err(Error::OutOfRange),
                            key::ILLEGAL_REQUEST | key::DATA_PROTECT => return Err(last),
                            key::MEDIUM_ERROR => last = Error::Medium(block),
                            key::NOT_READY => self.pause(times),
                            _ => {}
                        }
                    }
                }
            }
            tries += 1;
        }
        Err(last)
    }

    /// Writes whole blocks from `block`, each command once. Nothing is
    /// durable before [`Disk::flush`].
    #[cfg(feature = "write")]
    pub fn write(&mut self, block: u64, data: &[u8]) -> Result<(), WriteError> {
        self.write_within(block, data, CALL_BUDGET_NS)
    }

    /// Writes `bytes` bytes from `block` in pieces of `bounce`'s size, as one
    /// call that must be over at `deadline` (the pipe's clock). `fill` gives
    /// the bytes at an offset of the whole. It fills `bounce` wholly or says
    /// `false`, and a piece is sent only after it was given whole: a source
    /// that goes away in the middle puts nothing partly given on the medium.
    /// The whole range is checked before the first piece.
    #[cfg(feature = "write")]
    pub fn write_from(
        &mut self,
        block: u64,
        bytes: usize,
        bounce: &mut [u8],
        deadline: u64,
        mut fill: impl FnMut(usize, &mut [u8]) -> bool,
    ) -> Result<(), FromError> {
        let none = |error| {
            FromError::Write(WriteError {
                done: 0,
                outcome: Outcome::NotDone,
                error,
            })
        };
        let info = self.running().map_err(none)?;
        let size = info.block_size as usize;
        let piece = bounce.len() / size * size;
        if piece == 0 || !bytes.is_multiple_of(size) {
            return Err(none(Error::BadBuffer));
        }
        let count = (bytes / size) as u64;
        if block.checked_add(count).is_none_or(|end| end > info.blocks) {
            return Err(none(Error::OutOfRange));
        }
        let mut done = 0;
        while done < bytes {
            let length = (bytes - done).min(piece);
            let part = bounce.get_mut(..length).ok_or_else(|| none(Error::BadBuffer))?;
            let blocks = (done / size) as u64;
            if !fill(done, part) {
                return Err(FromError::Source { done: blocks });
            }
            let left = deadline.saturating_sub(self.pipe.now_ns());
            self.write_within(block + blocks, part, left).map_err(|mut e| {
                e.done += blocks;
                FromError::Write(e)
            })?;
            done += length;
        }
        Ok(())
    }

    /// As [`Disk::write`], as part of a call that has `budget_ns` left. A
    /// command is sent only with its whole time and the recovery's reserve
    /// left; else the answer is [`Error::TimedOut`], nothing of it sent.
    #[cfg(feature = "write")]
    pub fn write_within(&mut self, block: u64, data: &[u8], budget_ns: u64) -> Result<(), WriteError> {
        core::hint::black_box(WRITE_MARK.as_ptr());
        let none = |error| WriteError {
            done: 0,
            outcome: Outcome::NotDone,
            error,
        };
        let info = self.running().map_err(none)?;
        let (_, chunk) = self.span(info, block, data.len()).map_err(none)?;
        if info.protect == Protect::Yes {
            return Err(none(Error::WriteProtected));
        }
        let size = info.block_size as usize;
        let times = self.times_within(budget_ns);
        if info.flush.is_none() && !self.dirty && !self.tainted && !data.is_empty() {
            self.probe_flush(info.lun, times).map_err(none)?;
        }
        let mut done = 0;
        for part in data.chunks(chunk) {
            let count = (part.len() / size) as u32;
            let fail = |outcome, error| WriteError { done, outcome, error };
            let cdb = Cdb::write(block + done, count);
            let mut until = None;
            let result = loop {
                // A command started with too little time left would end
                // unknown.
                if self.pipe.now_ns().saturating_add(COMMAND_PATIENCE_NS) > times.command {
                    return Err(fail(Outcome::NotDone, Error::TimedOut));
                }
                match self.command(info.lun, &cdb, Data::Out(part), COMMAND_PATIENCE_NS, times) {
                    // Refused with none of the data sent: nothing was written.
                    Err(Fail::Command(s))
                        if !s.deferred && self.moved == 0 && self.becoming_ready(s, &mut until, times) => {}
                    result => break result,
                }
            };
            match result {
                Ok(n) if n == part.len() => {
                    self.dirty = true;
                    done += u64::from(count);
                }
                Ok(_) => {
                    self.dirty = true;
                    return Err(fail(Outcome::Unknown, Error::Short));
                }
                Err(f) => {
                    let outcome = match f {
                        Fail::Dead { started, .. } | Fail::Transport { started, .. } if !started => Outcome::NotDone,
                        Fail::Command(s) if !s.deferred && self.moved == 0 && becoming(s) => Outcome::NotDone,
                        Fail::Command(s)
                            if !s.deferred
                                && matches!(s.key, key::ILLEGAL_REQUEST | key::DATA_PROTECT | key::UNIT_ATTENTION) =>
                        {
                            Outcome::NotDone
                        }
                        _ => Outcome::Unknown,
                    };
                    // Before the judgement, which marks what is waiting.
                    // A deferred error that has already marked this disk
                    // covers this write too.
                    let marked = self.tainted && matches!(f, Fail::Command(s) if s.deferred);
                    self.dirty |= outcome == Outcome::Unknown && !marked;
                    self.write_broke |= matches!(f, Fail::Transport { .. });
                    if outcome == Outcome::Unknown && !matches!(f, Fail::Command(_)) {
                        self.lose();
                    }
                    let error = match (self.judge(f), f) {
                        (Err(ended), _) => ended,
                        (_, Fail::Command(s)) if s.deferred => Error::Command(s),
                        (_, Fail::Command(s)) if s.key == key::DATA_PROTECT => Error::WriteProtected,
                        (_, Fail::Command(s)) if s.key == key::MEDIUM_ERROR => Error::Medium(block + done),
                        _ => f.error(),
                    };
                    return Err(fail(outcome, error));
                }
            }
        }
        Ok(())
    }

    /// Asks the stick to put what it was given on the medium. [`Flushed::Done`]
    /// means that every write reported done since the disk was started is
    /// there. An error means that it may not be. A command that the stick
    /// fails is an error at once, and [`Error::WritesLost`] from then on if
    /// writes were waiting; only a stick that is not ready, or that reports
    /// the reset this driver made with nothing waiting, is asked again.
    #[cfg(feature = "write")]
    pub fn flush(&mut self) -> Result<Flushed, Error> {
        let info = self.running()?;
        if self.lost || self.tainted {
            return Err(Error::WritesLost);
        }
        if info.flush == Some(false) {
            return Ok(Flushed::Unsupported);
        }
        let times = self.times();
        let mut last = Error::Transport;
        let mut tries = 0;
        let mut until = None;
        while tries < TRIES {
            let cdb = Cdb::synchronize_cache();
            match self.command(info.lun, &cdb, Data::None, FLUSH_PATIENCE_NS, times) {
                Ok(_) => {
                    self.set_flush(true);
                    self.dirty = false;
                    if self.tainted {
                        return Err(Error::WritesLost);
                    }
                    return Ok(Flushed::Done);
                }
                Err(fail) => {
                    self.judge(fail)?;
                    last = fail.error();
                    let Fail::Command(s) = fail else {
                        // The recovery has marked what was waiting.
                        return Err(last);
                    };
                    match s.key {
                        _ if s.deferred => {}
                        key::ILLEGAL_REQUEST => {
                            self.set_flush(false);
                            return Ok(Flushed::Unsupported);
                        }
                        // Only the reset's: the judgement ended the others.
                        key::UNIT_ATTENTION => {
                            tries += 1;
                            continue;
                        }
                        key::NOT_READY => {
                            if !self.becoming_ready(s, &mut until, times) {
                                self.pause(times);
                                tries += 1;
                            }
                            continue;
                        }
                        _ => {}
                    }
                    if self.dirty {
                        self.lose();
                    }
                    return Err(last);
                }
            }
        }
        Err(last)
    }
}
