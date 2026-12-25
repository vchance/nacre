//! A stick as a disk: the start, reads, writes and what ends them.

use crate::bot::{self, Broken, Carried, Data, Fault};
use crate::pipe::{Pipe, PipeError};
use crate::scsi::{self, Cdb, Inquiry, Sense, asc, key};
use crate::{
    CALL_BUDGET_NS, COMMAND_MAX, COMMAND_PATIENCE_NS, READY_PATIENCE_NS, READY_PAUSE_NS, RECOVERY_RESERVE_NS, TRIES,
    UNITS_MAX,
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
    /// The stick takes `SYNCHRONIZE CACHE`.
    #[cfg(feature = "write")]
    pub flush: bool,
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

/// The time limits of one call.
#[derive(Clone, Copy)]
struct Times {
    /// No command is sent or waited for past this.
    command: u64,
    /// Recovery may go on to this.
    end: u64,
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
    /// Writes since the last flush.
    dirty: bool,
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
        let now = self.pipe.now_ns();
        Times {
            command: now.saturating_add(CALL_BUDGET_NS - RECOVERY_RESERVE_NS),
            end: now.saturating_add(CALL_BUDGET_NS),
        }
    }

    /// Waits before another look, unless the call's time is nearly up.
    fn pause(&mut self, times: Times) {
        if self.pipe.now_ns().saturating_add(READY_PAUSE_NS) < times.command {
            self.pipe.sleep_ns(READY_PAUSE_NS);
        }
    }

    fn die(&mut self, error: Error) -> Error {
        self.state = State::Dead(error);
        error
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
        self.tag = self.tag.wrapping_add(1);
        match bot::transport(&mut self.pipe, self.tag, lun, cdb, data, limit, times.command) {
            Ok(carried) => {
                self.timeouts = 0;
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
        let timeout = broken == Broken::Timeout;
        self.timeouts = if timeout { self.timeouts + 1 } else { 0 };
        self.reset = true;
        match bot::reset_recovery(&mut self.pipe, self.interface, times.end) {
            Err(PipeError::Gone) => dead(self.die(Error::Removed)),
            Err(_) => dead(self.die(Error::Failed)),
            Ok(()) if self.timeouts >= 2 => dead(self.die(Error::Failed)),
            Ok(()) => Fail::Transport { timeout, started },
        }
    }

    /// One command, with its sense if the device failed it. Returns the bytes
    /// of data.
    fn command(&mut self, lun: u8, cdb: &Cdb, data: Data<'_>, limit: u64, times: Times) -> Result<usize, Fail> {
        let carried = self.carry(lun, cdb, data, limit, times)?;
        if carried.passed {
            self.reset = false;
            return Ok(carried.valid);
        }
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
                Err(Fail::Command(Sense::parse(sense.get(..valid).unwrap_or(&[]))))
            }
            Err(Fail::Dead { error, .. }) => Err(Fail::Dead { error, started: true }),
            Err(_) => Err(Fail::Command(Sense::default())),
        }
    }

    /// What a failed command of a running disk says about the disk: `Err` ends
    /// it. A reset that this driver asked for may be told once by a unit
    /// attention, unless writes are waiting for a flush.
    fn judge(&mut self, fail: Fail) -> Result<(), Error> {
        match fail {
            Fail::Dead { error, .. } => Err(error),
            Fail::Command(s) if s.key == key::UNIT_ATTENTION => {
                if s.asc == asc::RESET && self.reset && !self.dirty {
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

    /// Finds the units and takes the first that can be used. Also after the
    /// disk has ended. Takes at most [`CALL_BUDGET_NS`].
    pub fn start(&mut self) -> Result<Info, Error> {
        self.state = State::Stopped;
        self.info = None;
        self.units = [Unit::NotTried; UNITS_MAX];
        self.timeouts = 0;
        self.reset = false;
        self.dirty = false;
        let times = self.times();
        if self.pipe.max_transfer() < BLOCK_MAX {
            return Err(Error::Pipe);
        }
        let (max, silent) = match bot::max_lun(&mut self.pipe, self.interface, times.command) {
            Ok(found) => found,
            Err(PipeError::Gone) => return Err(self.die(Error::Removed)),
            Err(_) => return Err(self.die(Error::Failed)),
        };
        let mut empty = 0;
        for lun in 0..=max {
            let unit = match self.unit(lun, times) {
                Ok(mut info) => {
                    info.units = max + 1;
                    info.notes.no_max_lun = silent;
                    self.units[usize::from(lun)] = Unit::Chosen;
                    self.info = Some(info);
                    self.state = State::Running;
                    return Ok(info);
                }
                Err(unit) => unit,
            };
            if let State::Dead(error) = self.state {
                return Err(error);
            }
            self.units[usize::from(lun)] = unit;
            empty += u8::from(unit == Unit::NoMedium);
        }
        Err(if empty > 0 { Error::NoMedium } else { Error::NoDisk })
    }

    /// Sends a command of the start until it passes: [`TRIES`] times, unit
    /// attentions apart.
    fn ask(&mut self, lun: u8, cdb: &Cdb, data: &mut [u8], times: Times) -> Result<usize, Unit> {
        for _ in 0..TRIES {
            data.fill(0);
            match self.command(lun, cdb, Data::In(data), COMMAND_PATIENCE_NS, times) {
                Ok(n) => return Ok(n),
                Err(Fail::Dead { .. }) => break,
                Err(Fail::Command(s)) if s.key == key::NOT_READY && s.asc == asc::NO_MEDIUM => {
                    return Err(Unit::NoMedium);
                }
                Err(_) => {}
            }
        }
        Err(Unit::Broken)
    }

    /// Waits for the unit: the unit attention of the start, and a medium that
    /// is becoming ready.
    fn ready(&mut self, lun: u8, times: Times) -> Result<(), Unit> {
        let until = self.pipe.now_ns().saturating_add(READY_PATIENCE_NS);
        for _ in 0..LOOKS {
            match self.command(lun, &Cdb::test_unit_ready(), Data::None, COMMAND_PATIENCE_NS, times) {
                Ok(_) => return Ok(()),
                Err(Fail::Dead { .. }) => return Err(Unit::Broken),
                Err(Fail::Command(s)) if s.key == key::NOT_READY && s.asc == asc::NO_MEDIUM => {
                    return Err(Unit::NoMedium);
                }
                Err(Fail::Command(s)) if s.key == key::UNIT_ATTENTION => {}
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
        #[cfg(feature = "write")]
        let flush = self.probe_flush(lun, times).map_err(|_| Unit::Broken)?;

        let mut data = [0; scsi::CAPACITY_10_BYTES];
        let n = self.ask(lun, &Cdb::read_capacity_10(), &mut data, times)?;
        let (last, size) = data.get(..n).and_then(scsi::capacity_10).ok_or(Unit::Broken)?;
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
            flush,
            vendor: inquiry.vendor,
            product: inquiry.product,
            revision: inquiry.revision,
            notes: Notes::default(),
        };
        if self.one_too_many(lun, blocks, size as usize, times)? {
            info.blocks -= 1;
            info.notes.one_too_many = true;
        }

        Ok(info)
    }

    /// Whether the block `number` can be read; `None` if the answer does not
    /// speak of the address (a medium error does not). An error is a unit
    /// attention that is not of a reset: the capacity may be another medium's.
    fn readable(&mut self, lun: u8, number: u64, size: usize, times: Times) -> Result<Option<bool>, Unit> {
        let mut block = [0; BLOCK_MAX];
        let data = block.get_mut(..size).ok_or(Unit::Unsupported)?;
        // Twice: the first may meet a unit attention.
        for _ in 0..2 {
            match self.command(lun, &Cdb::read(number, 1), Data::In(data), COMMAND_PATIENCE_NS, times) {
                Ok(n) => return Ok(Some(n == size)),
                Err(Fail::Command(s)) if s.key == key::UNIT_ATTENTION && s.asc == asc::RESET => {}
                Err(Fail::Command(s)) if s.key == key::UNIT_ATTENTION => return Err(Unit::Broken),
                Err(Fail::Command(s)) if s.key == key::MEDIUM_ERROR => return Ok(None),
                Err(Fail::Dead { .. }) => return Err(Unit::Broken),
                Err(_) => return Ok(Some(false)),
            }
        }
        Ok(None)
    }

    fn one_too_many(&mut self, lun: u8, blocks: u64, size: usize, times: Times) -> Result<bool, Unit> {
        Ok(blocks >= 2
            && self.readable(lun, blocks - 1, size, times)? == Some(false)
            && self.readable(lun, blocks - 2, size, times)? == Some(true))
    }

    /// Whether the stick takes `SYNCHRONIZE CACHE`. Asked at the start, when
    /// there is nothing to lose. A stick that does not answer it does not.
    #[cfg(feature = "write")]
    fn probe_flush(&mut self, lun: u8, times: Times) -> Result<bool, Error> {
        for _ in 0..TRIES {
            match self.command(lun, &Cdb::synchronize_cache(), Data::None, COMMAND_PATIENCE_NS, times) {
                Ok(_) => return Ok(true),
                Err(Fail::Dead { error, .. }) => return Err(error),
                Err(Fail::Command(s)) if s.key == key::UNIT_ATTENTION => {}
                Err(Fail::Command(s)) => return Ok(s.key != key::ILLEGAL_REQUEST),
                Err(Fail::Transport { .. }) => {
                    self.timeouts = 0;
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Asks whether the disk is still there with the same medium. For a card
    /// reader, between requests.
    pub fn check(&mut self) -> Result<(), Error> {
        let info = self.running()?;
        let times = self.times();
        let mut last = Error::Transport;
        for _ in 0..TRIES {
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
                }
            }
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
        let result = self.read_into(block, buffer);
        if result.is_err() {
            buffer.fill(0);
        }
        result
    }

    fn read_into(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), Error> {
        let info = self.running()?;
        let (_, chunk) = self.span(info, block, buffer.len())?;
        let size = info.block_size as usize;
        let times = self.times();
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
        for _ in 0..TRIES {
            let cdb = Cdb::read(block, count);
            match self.command(lun, &cdb, Data::In(part), COMMAND_PATIENCE_NS, times) {
                Ok(n) if n == part.len() => return Ok(()),
                Ok(_) => last = Error::Short,
                Err(fail) => {
                    self.judge(fail)?;
                    last = fail.error();
                    if let Fail::Command(s) = fail {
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
        }
        Err(last)
    }

    /// Writes whole blocks from `block`, each command once. Nothing is
    /// durable before [`Disk::flush`].
    #[cfg(feature = "write")]
    pub fn write(&mut self, block: u64, data: &[u8]) -> Result<(), WriteError> {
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
        let times = self.times();
        let mut done = 0;
        for part in data.chunks(chunk) {
            let count = (part.len() / size) as u32;
            let fail = |outcome, error| WriteError { done, outcome, error };
            // A command started with too little time left would end unknown.
            if self.pipe.now_ns().saturating_add(COMMAND_PATIENCE_NS) > times.command {
                return Err(fail(Outcome::NotDone, Error::TimedOut));
            }
            let cdb = Cdb::write(block + done, count);
            match self.command(info.lun, &cdb, Data::Out(part), COMMAND_PATIENCE_NS, times) {
                Ok(n) if n == part.len() => {
                    self.dirty = true;
                    done += u64::from(count);
                }
                Ok(_) => {
                    self.dirty = true;
                    return Err(fail(Outcome::Unknown, Error::Short));
                }
                Err(f) => {
                    let ended = self.judge(f).err();
                    let outcome = match f {
                        Fail::Dead { started, .. } | Fail::Transport { started, .. } if !started => Outcome::NotDone,
                        Fail::Command(s)
                            if matches!(s.key, key::ILLEGAL_REQUEST | key::DATA_PROTECT | key::UNIT_ATTENTION) =>
                        {
                            Outcome::NotDone
                        }
                        _ => Outcome::Unknown,
                    };
                    self.dirty |= outcome == Outcome::Unknown;
                    let error = match f {
                        _ if ended.is_some() => ended.unwrap_or(Error::Failed),
                        Fail::Command(s) if s.key == key::DATA_PROTECT => Error::WriteProtected,
                        Fail::Command(s) if s.key == key::MEDIUM_ERROR => Error::Medium(block + done),
                        _ => f.error(),
                    };
                    return Err(fail(outcome, error));
                }
            }
        }
        Ok(())
    }

    /// Asks the stick to put what it was given on the medium. An error means
    /// that it may not be there.
    #[cfg(feature = "write")]
    pub fn flush(&mut self) -> Result<Flushed, Error> {
        let info = self.running()?;
        if !info.flush {
            return Ok(Flushed::Unsupported);
        }
        let times = self.times();
        let mut last = Error::Transport;
        for _ in 0..TRIES {
            let cdb = Cdb::synchronize_cache();
            match self.command(info.lun, &cdb, Data::None, FLUSH_PATIENCE_NS, times) {
                Ok(_) => {
                    self.dirty = false;
                    return Ok(Flushed::Done);
                }
                Err(fail) => {
                    self.judge(fail)?;
                    last = fail.error();
                    if matches!(fail, Fail::Command(s) if s.key == key::ILLEGAL_REQUEST) {
                        if let Some(i) = self.info.as_mut() {
                            i.flush = false;
                        }
                        return Ok(Flushed::Unsupported);
                    }
                }
            }
        }
        Err(last)
    }
}
