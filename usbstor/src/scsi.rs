//! The SCSI commands a stick needs, and the checks on what it answers. All
//! fields are big-endian.

/// A command block. Only the functions here make one, so that a build without
/// the feature `write` has none that changes the medium.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cdb {
    bytes: [u8; 16],
    len: u8,
}

/// Operation codes.
pub mod opcode {
    /// `TEST UNIT READY`.
    pub const TEST_UNIT_READY: u8 = 0x00;
    /// `REQUEST SENSE`.
    pub const REQUEST_SENSE: u8 = 0x03;
    /// `INQUIRY`.
    pub const INQUIRY: u8 = 0x12;
    /// `MODE SENSE (6)`.
    pub const MODE_SENSE_6: u8 = 0x1a;
    /// `START STOP UNIT`.
    pub const START_STOP_UNIT: u8 = 0x1b;
    /// `READ CAPACITY (10)`.
    pub const READ_CAPACITY_10: u8 = 0x25;
    /// `READ (10)`.
    pub const READ_10: u8 = 0x28;
    /// `READ (16)`.
    pub const READ_16: u8 = 0x88;
    /// `SERVICE ACTION IN (16)`, for `READ CAPACITY (16)`.
    pub const SERVICE_ACTION_IN_16: u8 = 0x9e;
    /// `WRITE (10)`.
    #[cfg(feature = "write")]
    pub const WRITE_10: u8 = 0x2a;
    /// `WRITE (16)`.
    #[cfg(feature = "write")]
    pub const WRITE_16: u8 = 0x8a;
    /// `SYNCHRONIZE CACHE (10)`.
    #[cfg(feature = "write")]
    pub const SYNCHRONIZE_CACHE_10: u8 = 0x35;
}

/// Bytes of the standard `INQUIRY` data asked for. Never more.
pub const INQUIRY_BYTES: usize = 36;
/// Bytes of sense data asked for.
pub const SENSE_BYTES: usize = 18;
/// Bytes of the mode parameter header, all that is asked of `MODE SENSE`.
pub const MODE_BYTES: usize = 4;
/// Bytes of `READ CAPACITY (10)`.
pub const CAPACITY_10_BYTES: usize = 8;
/// Bytes of `READ CAPACITY (16)`.
pub const CAPACITY_16_BYTES: usize = 32;

impl Cdb {
    fn new(opcode: u8, len: u8) -> Cdb {
        let mut bytes = [0; 16];
        bytes[0] = opcode;
        Cdb { bytes, len }
    }

    /// The command's bytes: 6, 10 or 16 of them.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len).min(16)]
    }

    pub(crate) fn test_unit_ready() -> Cdb {
        Cdb::new(opcode::TEST_UNIT_READY, 6)
    }

    pub(crate) fn request_sense() -> Cdb {
        let mut c = Cdb::new(opcode::REQUEST_SENSE, 6);
        c.bytes[4] = SENSE_BYTES as u8;
        c
    }

    pub(crate) fn inquiry() -> Cdb {
        let mut c = Cdb::new(opcode::INQUIRY, 6);
        c.bytes[4] = INQUIRY_BYTES as u8;
        c
    }

    /// Starts a stopped unit and returns at once. Nothing is loaded or
    /// ejected.
    pub(crate) fn start_unit() -> Cdb {
        let mut c = Cdb::new(opcode::START_STOP_UNIT, 6);
        c.bytes[1] = 1;
        c.bytes[4] = 1;
        c
    }

    /// All pages, of which only the header is taken.
    pub(crate) fn mode_sense() -> Cdb {
        let mut c = Cdb::new(opcode::MODE_SENSE_6, 6);
        c.bytes[2] = 0x3f;
        c.bytes[4] = MODE_BYTES as u8;
        c
    }

    pub(crate) fn read_capacity_10() -> Cdb {
        Cdb::new(opcode::READ_CAPACITY_10, 10)
    }

    pub(crate) fn read_capacity_16() -> Cdb {
        let mut c = Cdb::new(opcode::SERVICE_ACTION_IN_16, 16);
        c.bytes[1] = 0x10;
        c.bytes[13] = CAPACITY_16_BYTES as u8;
        c
    }

    /// The 10-byte form where the block numbers fit it, else the 16-byte one.
    fn transfer(short: u8, long: u8, block: u64, count: u32) -> Cdb {
        let fits = count <= 0xffff && block.saturating_add(u64::from(count)) <= 1 << 32;
        if fits {
            let mut c = Cdb::new(short, 10);
            c.bytes[2..6].copy_from_slice(&(block as u32).to_be_bytes());
            c.bytes[7..9].copy_from_slice(&(count as u16).to_be_bytes());
            c
        } else {
            let mut c = Cdb::new(long, 16);
            c.bytes[2..10].copy_from_slice(&block.to_be_bytes());
            c.bytes[10..14].copy_from_slice(&count.to_be_bytes());
            c
        }
    }

    pub(crate) fn read(block: u64, count: u32) -> Cdb {
        Cdb::transfer(opcode::READ_10, opcode::READ_16, block, count)
    }

    /// Only the write build has this.
    #[cfg(feature = "write")]
    pub(crate) fn write(block: u64, count: u32) -> Cdb {
        Cdb::transfer(opcode::WRITE_10, opcode::WRITE_16, block, count)
    }

    /// The whole medium. Only the write build has this.
    #[cfg(feature = "write")]
    pub(crate) fn synchronize_cache() -> Cdb {
        Cdb::new(opcode::SYNCHRONIZE_CACHE_10, 10)
    }
}

/// Sense keys.
pub mod key {
    /// Nothing to tell, or no sense data was got.
    pub const NO_SENSE: u8 = 0x0;
    /// Not ready.
    pub const NOT_READY: u8 = 0x2;
    /// Medium error.
    pub const MEDIUM_ERROR: u8 = 0x3;
    /// Illegal request.
    pub const ILLEGAL_REQUEST: u8 = 0x5;
    /// Unit attention.
    pub const UNIT_ATTENTION: u8 = 0x6;
    /// Data protect.
    pub const DATA_PROTECT: u8 = 0x7;
}

/// Additional sense codes that are told apart.
pub mod asc {
    /// Logical unit not ready; the qualifier says why.
    pub const NOT_READY_CAUSE: u8 = 0x04;
    /// Logical block address out of range.
    pub const OUT_OF_RANGE: u8 = 0x21;
    /// Power on, reset, or bus device reset occurred.
    pub const RESET: u8 = 0x29;
    /// Medium not present.
    pub const NO_MEDIUM: u8 = 0x3a;
}

/// Why a command failed, as the device tells it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sense {
    /// Sense key.
    pub key: u8,
    /// Additional sense code.
    pub asc: u8,
    /// Its qualifier.
    pub ascq: u8,
    /// It is of an earlier command (response code 71h or 73h): a write that
    /// was said to be done may have failed, and the command that was told may
    /// or may not have been carried out.
    pub deferred: bool,
}

impl Sense {
    /// From the bytes that arrived, fixed or descriptor format. Anything else
    /// is no sense.
    pub fn parse(data: &[u8]) -> Sense {
        let at = |i: usize| data.get(i).copied().unwrap_or(0);
        let code = at(0) & 0x7f;
        let deferred = matches!(code, 0x71 | 0x73);
        match code {
            0x70 | 0x71 => Sense {
                key: at(2) & 0xf,
                asc: at(12),
                ascq: at(13),
                deferred,
            },
            0x72 | 0x73 => Sense {
                key: at(1) & 0xf,
                asc: at(2),
                ascq: at(3),
                deferred,
            },
            _ => Sense::default(),
        }
    }
}

/// What of the standard `INQUIRY` data is used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inquiry {
    /// A direct access device (type 0) or a simplified one (type 14) that is
    /// there.
    pub disk: bool,
    /// The medium can be taken out.
    pub removable: bool,
    /// Printable ASCII, padded with spaces.
    pub vendor: [u8; 8],
    /// Likewise.
    pub product: [u8; 16],
    /// Likewise.
    pub revision: [u8; 4],
}

fn name<const N: usize>(data: &[u8], at: usize) -> [u8; N] {
    let mut out = [b' '; N];
    for (i, o) in out.iter_mut().enumerate() {
        match data.get(at + i) {
            Some(b @ 0x20..=0x7e) => *o = *b,
            Some(0) | None => {}
            Some(_) => *o = b'?',
        }
    }
    out
}

impl Inquiry {
    /// From the bytes that arrived; `None` if there are fewer than the two the
    /// decision needs.
    pub fn parse(data: &[u8]) -> Option<Inquiry> {
        let (&kind, &flags) = (data.first()?, data.get(1)?);
        Some(Inquiry {
            disk: kind >> 5 == 0 && matches!(kind & 0x1f, 0x00 | 0x0e),
            removable: flags & 0x80 != 0,
            vendor: name(data, 8),
            product: name(data, 16),
            revision: name(data, 32),
        })
    }
}

/// The last block's number and the block's bytes from `READ CAPACITY (10)`. A
/// last block of `0xffff_ffff` says to ask `READ CAPACITY (16)`.
pub fn capacity_10(data: &[u8]) -> Option<(u32, u32)> {
    let d: &[u8; CAPACITY_10_BYTES] = data.get(..CAPACITY_10_BYTES)?.try_into().ok()?;
    Some((
        u32::from_be_bytes([d[0], d[1], d[2], d[3]]),
        u32::from_be_bytes([d[4], d[5], d[6], d[7]]),
    ))
}

/// The same from `READ CAPACITY (16)`, of which 12 bytes are used.
pub fn capacity_16(data: &[u8]) -> Option<(u64, u32)> {
    let d: &[u8; 12] = data.get(..12)?.try_into().ok()?;
    Some((
        u64::from_be_bytes([d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]]),
        u32::from_be_bytes([d[8], d[9], d[10], d[11]]),
    ))
}

/// The write protect bit of the `MODE SENSE (6)` header.
pub fn write_protected(data: &[u8]) -> Option<bool> {
    let d: &[u8; MODE_BYTES] = data.get(..MODE_BYTES)?.try_into().ok()?;
    Some(d[2] & 0x80 != 0)
}
