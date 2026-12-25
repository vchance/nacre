//! The bulk-only transport (`BOT`): a command block wrapper, the data, and a
//! status wrapper; and the recovery when they get out of step.

use crate::pipe::{Dir, Pipe, PipeError};
use crate::scsi::Cdb;
use crate::{CONTROL_PATIENCE_NS, UNITS_MAX};

/// Bytes of a command block wrapper.
pub const CBW_BYTES: usize = 31;
/// Bytes of a command status wrapper.
pub const CSW_BYTES: usize = 13;
/// `dCBWSignature`.
pub const CBW_SIGNATURE: u32 = 0x4342_5355;
/// `dCSWSignature`.
pub const CSW_SIGNATURE: u32 = 0x5342_5355;
/// `bmCBWFlags` of a transfer to the host.
pub const CBW_IN: u8 = 0x80;

/// `bRequest` of the Bulk-Only Mass Storage Reset (`BOT` 3.1).
pub const RESET_REQUEST: u8 = 0xff;
/// `bRequest` of Get Max LUN (`BOT` 3.2).
pub const MAX_LUN_REQUEST: u8 = 0xfe;

/// The setup packet of the class reset to `interface`.
pub fn reset_setup(interface: u8) -> [u8; 8] {
    [0x21, RESET_REQUEST, 0, 0, interface, 0, 0, 0]
}

/// The setup packet of Get Max LUN to `interface`.
pub fn max_lun_setup(interface: u8) -> [u8; 8] {
    [0xa1, MAX_LUN_REQUEST, 0, 0, interface, 0, 1, 0]
}

/// The command block wrapper (`BOT` 5.1).
pub fn cbw(tag: u32, length: u32, to_host: bool, lun: u8, cdb: &Cdb) -> [u8; CBW_BYTES] {
    let mut w = [0; CBW_BYTES];
    w[0..4].copy_from_slice(&CBW_SIGNATURE.to_le_bytes());
    w[4..8].copy_from_slice(&tag.to_le_bytes());
    w[8..12].copy_from_slice(&length.to_le_bytes());
    w[12] = if to_host { CBW_IN } else { 0 };
    w[13] = lun & 0xf;
    let bytes = cdb.bytes();
    w[14] = bytes.len() as u8;
    w[15..15 + bytes.len()].copy_from_slice(bytes);
    w
}

/// A status wrapper that is valid (`BOT` 6.3.1) and has a status that means
/// something. Whether its residue means something (6.3.2) depends on the
/// command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// The command passed or failed.
    Done {
        /// `bCSWStatus` 0.
        passed: bool,
        /// Bytes of the transfer that are not relevant.
        residue: u32,
    },
    /// Phase error.
    Phase,
}

/// Reads the status wrapper of the command `tag`. `None` is one that is not
/// valid.
pub fn csw(data: &[u8], tag: u32) -> Option<Status> {
    let d: &[u8; CSW_BYTES] = data.try_into().ok()?;
    let word = |i: usize| u32::from_le_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]);
    if word(0) != CSW_SIGNATURE || word(4) != tag {
        return None;
    }
    let residue = word(8);
    match d[12] {
        status @ (0 | 1) => Some(Status::Done {
            passed: status == 0,
            residue,
        }),
        2 => Some(Status::Phase),
        _ => None,
    }
}

/// How much the residue of a command is believed. It can only make data
/// shorter, and on a transfer of no bytes it says nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Residue {
    /// It must be no longer than the transfer, and the data ends where it
    /// says.
    Strict,
    /// Not looked at: what arrived is the data. For answers that only inform
    /// (`INQUIRY`, sense, capacity, mode), which many sticks give with a
    /// wrong residue.
    Arrived,
    /// Not looked at if the command passed and every byte asked for arrived.
    /// For the reads of a stick that is known to say a wrong residue.
    IfWhole,
}

/// The data stage of a command. Without the feature `write` there is none
/// towards the device.
pub(crate) enum Data<'a> {
    None,
    In(&'a mut [u8]),
    #[cfg(feature = "write")]
    Out(&'a [u8]),
}

/// How a transport got out of step. Reset recovery is owed, except for `Gone`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Broken {
    Gone,
    Timeout,
    /// Anything else: a stall out of place, a transfer that failed, a status
    /// that is not valid, a phase error.
    Protocol,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Fault {
    pub broken: Broken,
    /// The device took the command block, so it may have done something.
    pub started: bool,
}

/// A command the transport carried whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Carried {
    pub passed: bool,
    /// Bytes of the data stage that are data: no more than arrived or were
    /// taken, and no more than the residue leaves.
    pub valid: usize,
    /// The residue as the device said it.
    pub residue: u32,
    /// Bytes the pipe moved in the data stage.
    pub moved: usize,
}

fn broken(error: PipeError) -> Broken {
    match error {
        PipeError::Gone => Broken::Gone,
        PipeError::Timeout => Broken::Timeout,
        _ => Broken::Protocol,
    }
}

/// The time left until `deadline`, at most `limit`; none is a timeout.
pub(crate) fn left<P: Pipe>(pipe: &mut P, limit: u64, deadline: u64) -> Result<u64, PipeError> {
    match deadline.saturating_sub(pipe.now_ns()).min(limit) {
        0 => Err(PipeError::Timeout),
        n => Ok(n),
    }
}

/// One command: wrapper, data, status.
pub(crate) fn transport<P: Pipe>(
    pipe: &mut P,
    tag: u32,
    lun: u8,
    cdb: &Cdb,
    data: Data<'_>,
    policy: Residue,
    (limit, deadline): (u64, u64),
) -> Result<Carried, Fault> {
    let (length, to_host) = match &data {
        Data::None => (0, false),
        Data::In(d) => (d.len(), true),
        #[cfg(feature = "write")]
        Data::Out(d) => (d.len(), false),
    };
    let not_started = |broken| Fault { broken, started: false };
    let started = |broken| Fault { broken, started: true };

    // Callers never pass more than COMMAND_MAX.
    let wrapper = cbw(tag, length as u32, to_host, lun, cdb);
    let time = left(pipe, limit, deadline).map_err(|e| not_started(broken(e)))?;
    match pipe.bulk_out(&wrapper, time) {
        Ok(CBW_BYTES) => {}
        Ok(_) => return Err(not_started(Broken::Protocol)),
        Err(e) => return Err(not_started(broken(e))),
    }

    // A stall here ends the data, and the status follows (BOT 6.7).
    let (dir, result) = match data {
        Data::None => (Dir::In, Ok(0)),
        Data::In(d) if d.is_empty() => (Dir::In, Ok(0)),
        Data::In(d) => {
            let time = left(pipe, limit, deadline).map_err(|e| started(broken(e)))?;
            (Dir::In, pipe.bulk_in(d, time))
        }
        #[cfg(feature = "write")]
        Data::Out(d) => {
            let time = left(pipe, limit, deadline).map_err(|e| started(broken(e)))?;
            (Dir::Out, pipe.bulk_out(d, time))
        }
    };
    let moved = match result {
        Ok(n) if n <= length => n,
        Ok(_) => return Err(started(Broken::Protocol)),
        Err(PipeError::Stall { moved }) => {
            let time = left(pipe, limit, deadline).map_err(|e| started(broken(e)))?;
            pipe.clear_halt(dir, time).map_err(|e| started(broken(e)))?;
            moved.min(length)
        }
        Err(e) => return Err(started(broken(e))),
    };

    // BOT figure 2: a stall is cleared and the status asked for once more. A
    // packet of no bytes, which ends a short data stage, is passed over once.
    let mut status = [0; CSW_BYTES];
    let mut stalled = false;
    let mut empty = false;
    let got = loop {
        let time = left(pipe, limit, deadline).map_err(|e| started(broken(e)))?;
        match pipe.bulk_in(&mut status, time) {
            Ok(0) if !empty => empty = true,
            Ok(n) => break n,
            Err(PipeError::Stall { .. }) if !stalled => {
                stalled = true;
                let time = left(pipe, limit, deadline).map_err(|e| started(broken(e)))?;
                pipe.clear_halt(Dir::In, time).map_err(|e| started(broken(e)))?;
            }
            Err(e) => return Err(started(broken(e))),
        }
    };
    let Some(Status::Done { passed, residue }) = status.get(..got).and_then(|s| csw(s, tag)) else {
        return Err(started(Broken::Protocol));
    };
    let loose = match policy {
        // A command that failed is failed whatever its residue says, and
        // its sense has to be fetched.
        _ if length == 0 || !passed => true,
        Residue::Strict => false,
        Residue::Arrived => true,
        Residue::IfWhole => passed && moved == length,
    };
    let valid = match usize::try_from(residue) {
        _ if loose => moved,
        Ok(r) if r <= length => moved.min(length - r),
        _ => return Err(started(Broken::Protocol)),
    };
    Ok(Carried {
        passed,
        valid,
        residue,
        moved,
    })
}

/// Reset recovery (`BOT` 5.3.4): the class reset, then the halt of the bulk in
/// and of the bulk out endpoint. Tried twice. `true` if the device stalled the
/// class reset: some do and are well after the two halts are cleared, so the
/// next command decides.
pub(crate) fn reset_recovery<P: Pipe>(pipe: &mut P, interface: u8, deadline: u64) -> Result<bool, PipeError> {
    fn once<P: Pipe>(pipe: &mut P, interface: u8, deadline: u64) -> Result<bool, PipeError> {
        let time = left(pipe, CONTROL_PATIENCE_NS, deadline)?;
        let stalled = match pipe.control(reset_setup(interface), &mut [], time) {
            Ok(_) => false,
            Err(PipeError::Stall { .. }) => true,
            Err(e) => return Err(e),
        };
        for dir in [Dir::In, Dir::Out] {
            let time = left(pipe, CONTROL_PATIENCE_NS, deadline)?;
            pipe.clear_halt(dir, time)?;
        }
        Ok(stalled)
    }
    match once(pipe, interface, deadline) {
        Err(PipeError::Gone) => Err(PipeError::Gone),
        Err(_) => once(pipe, interface, deadline),
        done => done,
    }
}

/// The highest unit number (`BOT` 3.2), and whether the device would not say:
/// any failure but its leaving, no byte and a number above 15 are all taken as
/// unit 0 alone.
pub(crate) fn max_lun<P: Pipe>(pipe: &mut P, interface: u8, deadline: u64) -> Result<(u8, bool), PipeError> {
    let mut answer = [0u8];
    let time = left(pipe, CONTROL_PATIENCE_NS, deadline)?;
    match pipe.control(max_lun_setup(interface), &mut answer, time) {
        Ok(1) if usize::from(answer[0]) < UNITS_MAX => Ok((answer[0], false)),
        Err(PipeError::Gone) => Err(PipeError::Gone),
        _ => Ok((0, true)),
    }
}
