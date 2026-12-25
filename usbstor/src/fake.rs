//! A stick in memory, for the host tests: the bulk-only transport and enough
//! of SCSI, with a switch for each way a stick misbehaves. It is as strict as
//! the specification about the order of the transport, so that a host that
//! skips a step of recovery gets nothing more from it.
//!
//! Writes go to a cache, which a `SYNCHRONIZE CACHE` puts on the medium and a
//! reset, a changed medium, a deferred error and a removal lose. Each bulk
//! endpoint has a data toggle that a cancelled or failed transfer leaves out
//! of step until the halt is cleared. A transfer that takes longer than its
//! limit fails.

// Some switches are for writes alone.
#![cfg_attr(not(feature = "write"), allow(dead_code))]

extern crate alloc;

use alloc::collections::VecDeque;
use alloc::vec;
use alloc::vec::Vec;

use crate::bot::{CBW_BYTES, CBW_IN, CBW_SIGNATURE, CSW_BYTES, CSW_SIGNATURE, MAX_LUN_REQUEST, RESET_REQUEST};
use crate::pipe::{Dir, Pipe, PipeError};
use crate::scsi::opcode;

/// Interface the fake answers.
pub const INTERFACE: u8 = 3;
/// Time a transfer takes.
const STEP_NS: u64 = 1_000_000;

/// What goes wrong with one command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The command block is refused with a stall.
    CbwStall,
    /// Only part of the command block is taken.
    CbwShort,
    /// The command block is never taken.
    CbwHang,
    /// The data stage ends after this many bytes; the residue says so.
    Short(usize),
    /// The data stage stalls after this many bytes; the residue says so.
    DataStall(usize),
    /// The data stage stalls after this many bytes; the residue says none.
    DataStallNoResidue(usize),
    /// All the data moves and the residue is this.
    Residue(u32),
    /// Only this much moves, and the residue says all of it did.
    ShortNoResidue(usize),
    /// The data is never moved.
    DataHang,
    /// The device sends more than asked.
    Babble,
    /// The status is never sent.
    CswHang,
    /// The status stalls this many times before it is sent.
    CswStall(u32),
    /// A packet of no bytes comes before the status, this many times.
    CswEmpty(u32),
    /// A wrong signature.
    CswSignature,
    /// A wrong tag.
    CswTag,
    /// This many bytes of status.
    CswLength(usize),
    /// This status byte.
    CswStatus(u8),
    /// The command fails with this key, code and qualifier.
    Sense(u8, u8, u8),
    /// Takes this much of the data and then is becoming ready (2/04/01).
    Asleep(usize),
    /// The command does part of its work and then fails with this.
    Partial(usize, u8, u8),
    /// The device leaves at the data stage.
    GoneAtData,
    /// The device leaves at the status.
    GoneAtStatus,
    /// The command is not carried out: an earlier write failed, and this key
    /// and code say so. What was cached is gone.
    Deferred(u8, u8),
    /// The status comes after the limit; it is still there to be read if
    /// nothing resets the device.
    Late,
    /// The pipe says more bytes arrived than were asked for.
    OverCount,
}

/// One unit.
pub struct Lun {
    /// Peripheral device type.
    pub kind: u8,
    /// Bytes of a block.
    pub block: u32,
    /// The medium; empty slot if `None`.
    pub medium: Option<Vec<u8>>,
    /// Added to the number of blocks the capacity says.
    pub too_many: u64,
    /// The capacity says this instead: last block and block size.
    pub says: Option<(u64, u32)>,
    /// Never becomes ready.
    pub busy: bool,
}

impl Lun {
    /// A disk of `blocks` blocks of `block` bytes, each filled with its number.
    pub fn disk(block: u32, blocks: u64) -> Lun {
        let mut medium = vec![0; block as usize * blocks as usize];
        for (i, b) in medium.chunks_mut(block as usize).enumerate() {
            b.fill(i as u8 ^ 0x5a);
        }
        Lun {
            kind: 0,
            block,
            medium: Some(medium),
            too_many: 0,
            says: None,
            busy: false,
        }
    }

    /// An empty slot.
    pub fn empty() -> Lun {
        Lun {
            medium: None,
            ..Lun::disk(512, 0)
        }
    }

    fn blocks(&self) -> u64 {
        self.medium
            .as_ref()
            .map_or(0, |m| m.len() as u64 / u64::from(self.block))
    }
}

/// How `GET_MAX_LUN` is answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaxLun {
    Honest,
    Stall,
    Says(u8),
    NoByte,
    Gone,
    Fails(PipeError),
}

enum Stage {
    Command,
    DataIn {
        data: Vec<u8>,
        stall: bool,
    },
    DataOut {
        lun: usize,
        at: usize,
        take: usize,
        stall: bool,
    },
    Status,
}

pub struct Fake {
    pub luns: Vec<Lun>,
    pub max_lun: MaxLun,
    /// Faults of the next commands with this opcode, one each.
    pub faults: Vec<(u8, Fault)>,
    /// Unit attentions waiting: code.
    pub attention: VecDeque<u8>,
    /// `TEST UNIT READY` answers "becoming ready" this many times.
    pub not_ready: u32,
    pub protected: bool,
    pub mode_sense: bool,
    pub synchronize: bool,
    /// The class reset is refused.
    pub reset_fails: bool,
    /// The class reset is carried out and answered with a stall.
    pub reset_stalls: bool,
    /// The unit is stopped until `START STOP UNIT`.
    pub stopped: bool,
    /// Every failed status says this residue.
    pub failed_residue: Option<u32>,
    /// A sleep takes no time.
    pub frozen_sleep: bool,
    /// Every passed status says this residue.
    pub residue_all: Option<u32>,
    /// Every passed status of a transfer with data says this, at most the
    /// transfer's length.
    pub residue_in: Option<u32>,
    /// The clock jumps this far at the next data stage of a read command.
    pub jump: u64,
    /// The class reset is followed by a unit attention.
    pub reset_attention: bool,
    /// The device has left.
    pub gone: bool,
    /// Requests made after it said so.
    pub after_gone: u32,
    /// The longest transfer.
    pub max: usize,
    /// Operation codes of the command blocks taken, `REQUEST SENSE` too.
    pub ran: Vec<u8>,
    /// Their tags.
    pub tags: Vec<u32>,
    /// Class resets and halts cleared, in order: 0, 1 (in), 2 (out).
    pub recovery: Vec<u8>,
    /// Writes not yet on the medium: unit, byte and data.
    pub cache: Vec<(usize, usize, Vec<u8>)>,
    pub clock: u64,
    /// Time each transfer takes beside the step.
    pub slow: u64,
    halted: [bool; 2],
    /// The two sides' toggles differ.
    skewed: [bool; 2],
    /// Operation code of the command in hand.
    op: u8,
    /// A reset is owed: no command is taken before all three steps.
    wedged: u8,
    stage: Stage,
    sense: (u8, u8, u8, bool),
    csw: [u8; CSW_BYTES],
    csw_len: usize,
    fault: Option<Fault>,
    stalls: u32,
    empties: u32,
}

impl Fake {
    pub fn new(luns: Vec<Lun>) -> Fake {
        Fake {
            luns,
            max_lun: MaxLun::Honest,
            faults: Vec::new(),
            attention: VecDeque::new(),
            not_ready: 0,
            protected: false,
            mode_sense: true,
            synchronize: true,
            reset_fails: false,
            failed_residue: None,
            frozen_sleep: false,
            reset_stalls: false,
            stopped: false,
            residue_all: None,
            residue_in: None,
            jump: 0,
            reset_attention: false,
            gone: false,
            after_gone: 0,
            max: 128 * 1024,
            ran: Vec::new(),
            tags: Vec::new(),
            recovery: Vec::new(),
            cache: Vec::new(),
            clock: 1,
            slow: 0,
            halted: [false; 2],
            skewed: [false; 2],
            op: 0,
            wedged: 0,
            stage: Stage::Command,
            sense: (0, 0, 0, false),
            csw: [0; CSW_BYTES],
            csw_len: CSW_BYTES,
            fault: None,
            stalls: 0,
            empties: 0,
        }
    }

    pub fn one(block: u32, blocks: u64) -> Fake {
        Fake::new(vec![Lun::disk(block, blocks)])
    }

    pub fn fault(&mut self, opcode: u8, fault: Fault) {
        self.faults.push((opcode, fault));
    }

    /// What is on the medium.
    pub fn medium(&self, lun: usize) -> &[u8] {
        self.luns[lun].medium.as_deref().unwrap_or(&[])
    }

    /// What a read gives: the medium with the cache over it.
    pub fn view(&self, lun: usize) -> Vec<u8> {
        let mut view = self.medium(lun).to_vec();
        for (unit, at, data) in &self.cache {
            if *unit == lun {
                view[*at..*at + data.len()].copy_from_slice(data);
            }
        }
        view
    }

    fn synchronize(&mut self) {
        for (lun, at, data) in core::mem::take(&mut self.cache) {
            if let Some(m) = self.luns[lun].medium.as_mut() {
                m[at..at + data.len()].copy_from_slice(&data);
            }
        }
    }

    fn hang<T>(&mut self, end: usize, timeout: u64) -> Result<T, PipeError> {
        self.clock = self.clock.saturating_add(timeout);
        self.skewed[end] = true;
        // A transfer that was cancelled leaves the device out of step.
        self.wedged = 7;
        Err(PipeError::Timeout)
    }

    fn set_status(&mut self, tag: u32, residue: u32, status: u8) {
        self.csw[0..4].copy_from_slice(&CSW_SIGNATURE.to_le_bytes());
        self.csw[4..8].copy_from_slice(&tag.to_le_bytes());
        self.csw[8..12].copy_from_slice(&residue.to_le_bytes());
        self.csw[12] = status;
        self.csw_len = CSW_BYTES;
    }

    /// Takes a command block: what data it will move and what status follows.
    fn take(&mut self, w: &[u8]) {
        let word = |i: usize| u32::from_le_bytes([w[i], w[i + 1], w[i + 2], w[i + 3]]);
        assert_eq!(word(0), CBW_SIGNATURE);
        let (tag, length) = (word(4), word(8) as usize);
        let to_host = w[12] == CBW_IN;
        let lun = usize::from(w[13]);
        assert!(lun < self.luns.len(), "a command to a unit that is not there");
        let cdb = w[15..15 + usize::from(w[14])].to_vec();
        let op = cdb[0];
        self.op = op;
        self.ran.push(op);
        self.tags.push(tag);
        self.fault = self
            .faults
            .iter()
            .position(|(o, _)| *o == op)
            .map(|i| self.faults.remove(i).1);
        (self.stalls, self.empties) = match self.fault {
            Some(Fault::CswStall(n)) => (n, 0),
            Some(Fault::CswEmpty(n)) => (0, n),
            _ => (0, 0),
        };
        let mut data = Vec::new();
        let mut fail = None;
        #[cfg_attr(not(feature = "write"), allow(unused_mut))]
        let mut write_at = None;
        let attention = !matches!(op, opcode::INQUIRY | opcode::REQUEST_SENSE);
        if let Some(Fault::Sense(k, a, q)) = self.fault {
            fail = Some((k, a, q, false));
        } else if let Some(Fault::Deferred(k, a)) = self.fault {
            self.cache.clear();
            fail = Some((k, a, 0, true));
        } else if attention && !self.attention.is_empty() {
            let code = self.attention.pop_front().unwrap_or(0);
            if matches!(code, 0x28 | 0x29) {
                self.cache.clear();
            }
            fail = Some((6, code, 0, false));
        } else {
            let medium = self.luns[lun].medium.is_some();
            let size = u64::from(self.luns[lun].block);
            let blocks = self.luns[lun].blocks();
            let address = |cdb: &[u8]| -> (u64, u64) {
                let be = |r: core::ops::Range<usize>| cdb[r].iter().fold(0u64, |a, b| a << 8 | u64::from(*b));
                if cdb.len() == 10 {
                    (be(2..6), be(7..9))
                } else {
                    (be(2..10), be(10..14))
                }
            };
            match op {
                opcode::INQUIRY => {
                    data = vec![0; 36];
                    data[0] = self.luns[lun].kind;
                    data[1] = 0x80;
                    data[4] = 31;
                    data[8..16].copy_from_slice(b"Nacre\0  ");
                    data[16..32].copy_from_slice(b"Fake stick\x1b     ");
                    data[32..36].copy_from_slice(b"1.00");
                }
                opcode::REQUEST_SENSE => {
                    let (k, a, q, deferred) = core::mem::take(&mut self.sense);
                    data = vec![0; 18];
                    data[0] = if deferred { 0x71 } else { 0x70 };
                    data[2] = k;
                    data[7] = 10;
                    data[12] = a;
                    data[13] = q;
                }
                _ if !medium => fail = Some((2, 0x3a, 0, false)),
                opcode::TEST_UNIT_READY => {
                    if self.luns[lun].busy {
                        fail = Some((2, 4, 1, false));
                    } else if self.stopped {
                        fail = Some((2, 4, 2, false));
                    } else if self.not_ready > 0 {
                        self.not_ready -= 1;
                        fail = Some((2, 4, 1, false));
                    }
                }
                opcode::START_STOP_UNIT => {
                    assert_eq!(cdb[1..5], [1, 0, 0, 1], "not a start that returns at once");
                    self.stopped = false;
                    self.not_ready = 3;
                }
                opcode::MODE_SENSE_6 => {
                    if self.mode_sense {
                        data = vec![3, 0, if self.protected { 0x80 } else { 0 }, 0];
                    } else {
                        fail = Some((5, 0x20, 0, false));
                    }
                }
                opcode::READ_CAPACITY_10 => {
                    let l = &self.luns[lun];
                    let (last, block) = l.says.unwrap_or((blocks + l.too_many - 1, l.block));
                    data.extend_from_slice(&(last.min(u64::from(u32::MAX)) as u32).to_be_bytes());
                    data.extend_from_slice(&block.to_be_bytes());
                }
                opcode::SERVICE_ACTION_IN_16 => {
                    assert_eq!(cdb[1], 0x10);
                    let l = &self.luns[lun];
                    let (last, block) = l.says.unwrap_or((blocks + l.too_many - 1, l.block));
                    data = vec![0; 32];
                    data[..8].copy_from_slice(&last.to_be_bytes());
                    data[8..12].copy_from_slice(&block.to_be_bytes());
                }
                opcode::READ_10 | opcode::READ_16 => {
                    let (at, n) = address(&cdb);
                    if at + n > blocks {
                        fail = Some((5, 0x21, 0, false));
                    } else {
                        data = self.view(lun)[(at * size) as usize..((at + n) * size) as usize].to_vec();
                    }
                }
                #[cfg(feature = "write")]
                opcode::WRITE_10 | opcode::WRITE_16 => {
                    let (at, n) = address(&cdb);
                    if self.protected {
                        fail = Some((7, 0x27, 0, false));
                    } else if at + n > blocks {
                        fail = Some((5, 0x21, 0, false));
                    } else {
                        assert_eq!((n * size) as usize, length);
                        write_at = Some((at * size) as usize);
                    }
                }
                #[cfg(feature = "write")]
                opcode::SYNCHRONIZE_CACHE_10 => {
                    if self.synchronize {
                        self.synchronize();
                    } else {
                        fail = Some((5, 0x20, 0, false));
                    }
                }
                _ => fail = Some((5, 0x20, 0, false)),
            }
        }
        if let Some(Fault::Asleep(_)) = self.fault {
            fail = Some((2, 4, 1, false));
        }
        if let Some(Fault::Partial(_, k, a)) = self.fault {
            fail = Some((k, a, 0, false));
        }
        if let Some(sense) = fail {
            // A stick that cannot write out its cache, or that was reset or
            // had its card changed, has not kept it.
            let (key, code, ..) = sense;
            if (op == 0x35 && matches!(key, 3 | 4)) || (key == 6 && matches!(code, 0x28 | 0x29)) {
                self.cache.clear();
            }
            self.sense = sense;
        }
        assert!(data.is_empty() || to_host);

        let mut moved = if to_host { data.len().min(length) } else { length };
        if fail.is_some() {
            moved = 0;
        }
        let mut stall = fail.is_some() && length > 0;
        let mut residue = None;
        match self.fault {
            Some(Fault::Short(n)) => moved = moved.min(n),
            Some(Fault::DataStall(n)) => (moved, stall) = (moved.min(n), true),
            Some(Fault::DataStallNoResidue(n)) => (moved, stall, residue) = (moved.min(n), true, Some(0)),
            Some(Fault::ShortNoResidue(n)) => (moved, residue) = (moved.min(n), Some(0)),
            Some(Fault::Partial(n, ..)) => (moved, stall) = (length.min(n), false),
            Some(Fault::Asleep(n)) => (moved, stall) = (length.min(n), true),
            Some(Fault::Residue(r)) => residue = Some(r),
            _ => {}
        }
        let status = match self.fault {
            Some(Fault::CswStatus(s)) => s,
            _ => u8::from(fail.is_some()),
        };
        let mut residue = residue.unwrap_or((length - moved) as u32);
        if status == 0 {
            residue = self.residue_all.unwrap_or(residue);
            if length > 0 {
                residue = self.residue_in.map_or(residue, |r| r.min(length as u32));
            }
        }
        if status == 1 {
            residue = self.failed_residue.unwrap_or(residue);
        }
        self.set_status(tag, residue, status);
        match self.fault {
            Some(Fault::CswSignature) => self.csw[0] ^= 1,
            Some(Fault::CswTag) => self.csw[4] ^= 1,
            Some(Fault::CswLength(n)) => self.csw_len = n.min(CSW_BYTES),
            _ => {}
        }
        self.stage = if length == 0 {
            Stage::Status
        } else if to_host {
            data.truncate(moved);
            data.resize(moved, 0xee);
            Stage::DataIn { data, stall }
        } else {
            Stage::DataOut {
                lun,
                at: write_at.unwrap_or(usize::MAX),
                take: moved,
                stall,
            }
        };
    }

    /// Recovery is owed after a status that says so.
    fn after_status(&mut self) {
        match self.fault {
            Some(Fault::CswSignature | Fault::CswTag | Fault::CswLength(_)) => self.wedged = 7,
            _ if self.csw[12] >= 2 => self.wedged = 7,
            _ => {}
        }
        self.stage = Stage::Command;
    }

    fn check(&mut self, timeout: u64) -> Result<(), PipeError> {
        assert!(timeout > 0, "a wait with no time");
        self.clock = self.clock.saturating_add((STEP_NS + self.slow).min(timeout));
        if self.gone {
            self.after_gone += 1;
            self.cache.clear();
            Err(PipeError::Gone)
        } else {
            Ok(())
        }
    }

    /// A bulk transfer: too slow for its limit, or with the toggles out of
    /// step, it is not answered.
    fn transfer(&mut self, end: usize, timeout: u64) -> Result<(), PipeError> {
        self.check(timeout)?;
        if STEP_NS + self.slow > timeout || self.skewed[end] {
            self.wedged = 7;
            self.skewed[end] = true;
            self.clock = self.clock.saturating_add(timeout - (STEP_NS + self.slow).min(timeout));
            return Err(PipeError::Timeout);
        }
        Ok(())
    }
}

impl Pipe for Fake {
    fn control(&mut self, setup: [u8; 8], data: &mut [u8], timeout_ns: u64) -> Result<usize, PipeError> {
        self.check(timeout_ns)?;
        if STEP_NS + self.slow > timeout_ns {
            return Err(PipeError::Timeout);
        }
        assert_eq!(setup[4], INTERFACE);
        match (setup[0], setup[1]) {
            (0xa1, MAX_LUN_REQUEST) => match self.max_lun {
                MaxLun::Honest => {
                    data[0] = self.luns.len() as u8 - 1;
                    Ok(1)
                }
                MaxLun::Says(n) => {
                    data[0] = n;
                    Ok(1)
                }
                MaxLun::Stall => Err(PipeError::Stall { moved: 0 }),
                MaxLun::NoByte => Ok(0),
                MaxLun::Gone => Err(PipeError::Gone),
                MaxLun::Fails(e) => Err(e),
            },
            (0x21, RESET_REQUEST) => {
                self.recovery.push(0);
                if self.reset_fails {
                    return Err(PipeError::Stall { moved: 0 });
                }
                self.wedged &= !1;
                self.stage = Stage::Command;
                self.fault = None;
                // The worst a stick does: what it had not written is gone.
                self.cache.clear();
                if self.reset_attention {
                    self.attention.push_back(0x29);
                }
                if self.reset_stalls {
                    return Err(PipeError::Stall { moved: 0 });
                }
                Ok(0)
            }
            other => panic!("a control request no stick is sent: {other:?}"),
        }
    }

    fn bulk_in(&mut self, data: &mut [u8], timeout_ns: u64) -> Result<usize, PipeError> {
        self.transfer(0, timeout_ns)?;
        assert!(data.len() <= self.max);
        if self.halted[0] || self.wedged != 0 {
            return Err(PipeError::Stall { moved: 0 });
        }
        match core::mem::replace(&mut self.stage, Stage::Command) {
            Stage::DataIn { data: send, stall } => {
                if matches!(self.op, opcode::READ_10 | opcode::READ_16) {
                    self.clock = self.clock.saturating_add(core::mem::take(&mut self.jump));
                }
                match self.fault {
                    Some(Fault::OverCount) => return Ok(data.len() + 1),
                    Some(Fault::DataHang) => return self.hang(0, timeout_ns),
                    Some(Fault::Babble) => {
                        self.wedged = 7;
                        data.fill(0xee);
                        return Err(PipeError::Babble);
                    }
                    Some(Fault::GoneAtData) => {
                        self.gone = true;
                        return Err(PipeError::Gone);
                    }
                    _ => {}
                }
                let n = send.len().min(data.len());
                data[..n].copy_from_slice(&send[..n]);
                self.stage = Stage::Status;
                if stall {
                    self.halted[0] = true;
                    Err(PipeError::Stall { moved: n })
                } else {
                    Ok(n)
                }
            }
            Stage::Status => {
                self.stage = Stage::Status;
                match self.fault {
                    Some(Fault::CswHang) => return self.hang(0, timeout_ns),
                    Some(Fault::Late) => {
                        self.fault = None;
                        self.clock = self.clock.saturating_add(timeout_ns);
                        return Err(PipeError::Timeout);
                    }
                    Some(Fault::GoneAtStatus) => {
                        self.gone = true;
                        return Err(PipeError::Gone);
                    }
                    _ => {}
                }
                if self.stalls > 0 {
                    self.stalls -= 1;
                    self.halted[0] = true;
                    if self.stalls > 0 {
                        // It stalls again: only a reset ends this.
                        self.wedged = 7;
                    }
                    return Err(PipeError::Stall { moved: 0 });
                }
                if self.empties > 0 {
                    self.empties -= 1;
                    return Ok(0);
                }
                let n = self.csw_len.min(data.len());
                data[..n].copy_from_slice(&self.csw[..n]);
                self.after_status();
                Ok(n)
            }
            _ => panic!("the host reads with nothing to read"),
        }
    }

    fn bulk_out(&mut self, data: &[u8], timeout_ns: u64) -> Result<usize, PipeError> {
        self.transfer(1, timeout_ns)?;
        assert!(data.len() <= self.max);
        if self.halted[1] || self.wedged != 0 {
            return Err(PipeError::Stall { moved: 0 });
        }
        match core::mem::replace(&mut self.stage, Stage::Command) {
            Stage::Command => {
                assert_eq!(data.len(), CBW_BYTES, "not a command block");
                let op = data[15];
                let next = self.faults.iter().position(|(o, _)| *o == op);
                let at_cbw = next.map(|i| self.faults[i].1);
                if matches!(at_cbw, Some(Fault::CbwStall | Fault::CbwShort | Fault::CbwHang)) {
                    self.faults.remove(next.unwrap_or(0));
                    self.ran.push(op);
                    return match at_cbw {
                        Some(Fault::CbwStall) => {
                            self.wedged = 7;
                            Err(PipeError::Stall { moved: 0 })
                        }
                        Some(Fault::CbwShort) => {
                            self.wedged = 7;
                            Ok(12)
                        }
                        _ => self.hang(1, timeout_ns),
                    };
                }
                self.take(data);
                Ok(data.len())
            }
            Stage::DataOut { lun, at, take, stall } => {
                match self.fault {
                    Some(Fault::DataHang) => {
                        // Half of it reaches the medium first.
                        self.store(lun, at, &data[..data.len() / 2]);
                        return self.hang(1, timeout_ns);
                    }
                    Some(Fault::GoneAtData) => {
                        self.store(lun, at, &data[..data.len() / 2]);
                        self.gone = true;
                        return Err(PipeError::Gone);
                    }
                    _ => {}
                }
                let n = take.min(data.len());
                self.store(lun, at, &data[..n]);
                self.stage = Stage::Status;
                if stall {
                    self.halted[1] = true;
                    Err(PipeError::Stall { moved: n })
                } else {
                    Ok(n)
                }
            }
            _ => panic!("the host sends when it should read"),
        }
    }

    fn clear_halt(&mut self, dir: Dir, timeout_ns: u64) -> Result<(), PipeError> {
        self.check(timeout_ns)?;
        let (end, bit) = match dir {
            Dir::In => (0, 2),
            Dir::Out => (1, 4),
        };
        self.recovery.push(end as u8 + 1);
        self.halted[end] = false;
        self.skewed[end] = false;
        // Only after the reset (BOT 5.3.4).
        if self.wedged & 1 == 0 {
            self.wedged &= !bit;
        }
        Ok(())
    }

    fn max_transfer(&self) -> usize {
        self.max
    }

    fn now_ns(&mut self) -> u64 {
        self.clock
    }

    fn sleep_ns(&mut self, ns: u64) {
        if !self.frozen_sleep {
            self.clock = self.clock.saturating_add(ns);
        }
    }
}

impl Fake {
    fn store(&mut self, lun: usize, at: usize, data: &[u8]) {
        if at == usize::MAX || data.is_empty() {
            return;
        }
        self.cache.push((lun, at, data.to_vec()));
    }
}
