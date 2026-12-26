//! Network Control Model transfer blocks of 16 bits (`NCM` chapter 3) and the
//! parameters that describe them (`NCM` 6.2.1).
//!
//! A block is a header (`NTH16`), tables of datagram pointers (`NDP16`) and
//! the frames, in any order but that the header is first. [`datagrams`] reads
//! one; [`Builder`] writes one.

use core::ops::Range;

use crate::{FRAME_MAX, FRAME_MIN};

/// Bytes of a block, each way, at most: what the driver offers the device and
/// what it builds. A transfer the pipe takes in one request.
pub const BLOCK_MAX: usize = 16 * 1024;
/// Bytes of a block the device must at least be able to send and take
/// (`NCM` 6.2.7 has this for blocks towards the host).
pub const BLOCK_MIN: usize = 2048;
/// Datagrams of a received block, at most.
pub const DATAGRAMS_MAX: usize = 512;
/// Datagrams this puts into one block, at most.
pub const SEND_MAX: usize = 32;
/// Bytes of the parameter structure (`NCM` Table 6-3).
pub const PARAMETERS_BYTES: usize = 28;

/// Bytes of `NTH16` (`NCM` Table 3-1).
const HEADER: usize = 12;
/// `NCMH`.
const HEADER_SIGNATURE: &[u8; 4] = b"NCMH";
/// `NCM0`: a table whose datagrams have no CRC (`NCM` Table 3-5). `NCM1`,
/// with a CRC, is never asked for and is refused.
const TABLE_SIGNATURE: &[u8; 4] = b"NCM0";
/// Bytes of `NDP16` before its entries (`NCM` Table 3-3).
const TABLE_HEAD: usize = 8;
/// The least length of a table.
const TABLE_MIN: usize = 16;

fn word(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*bytes.get(at)?, *bytes.get(at.checked_add(1)?)?]))
}

fn long(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from(word(bytes, at)?) | u32::from(word(bytes, at.checked_add(2)?)?) << 16)
}

/// Why a block, or what was left of it, was not read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// No `NTH16`: too short, the wrong signature or header length.
    Header,
    /// `wBlockLength` is more than arrived, or less than the header.
    BlockLength,
    /// A table's index is not a multiple of 4, is inside the header, or
    /// leaves no room for a table.
    Index,
    /// A table has the wrong signature or a wrong length, or ends outside the
    /// block, or has no empty entry at its end.
    Table,
    /// Tables that are longer together than the block: a chain that loops,
    /// or tables over each other.
    Chain,
    /// A datagram is not inside the block, after the header.
    Datagram,
    /// More datagrams than [`DATAGRAMS_MAX`], or longer together than the
    /// block.
    Excess,
}

/// The table being read.
#[derive(Clone, Copy, Debug)]
struct Table {
    /// Where its next entry is.
    next: usize,
    /// Where it ends.
    end: usize,
    /// The table after it, 0 for none.
    following: usize,
}

/// A place in a block's frames that borrows nothing, so that a driver can
/// wait between two of them. It is given the block's bytes each time; other
/// or fewer bytes end it, and nothing outside them is read.
#[derive(Clone, Copy, Debug)]
pub struct Cursor {
    /// Bytes of the block.
    length: usize,
    table: Option<Table>,
    /// The index of the next table to read, 0 for none.
    pending: usize,
    table_bytes: usize,
    datagrams: usize,
    datagram_bytes: usize,
    dropped: usize,
    fault: Option<Fault>,
}

/// The frames of one block, in the order its tables name them. It ends at the
/// first fault; the frames before it were given.
#[derive(Clone, Debug)]
pub struct Datagrams<'a> {
    transfer: &'a [u8],
    cursor: Cursor,
}

/// Reads a block: the bytes one transfer from the device brought.
pub fn datagrams(transfer: &[u8]) -> Datagrams<'_> {
    Datagrams { transfer, cursor: Cursor::new(transfer) }
}

impl<'a> Datagrams<'a> {
    /// Why it ended early, once it has ended.
    pub fn fault(&self) -> Option<Fault> {
        self.cursor.fault()
    }

    /// Frames passed over for their length.
    pub fn dropped(&self) -> usize {
        self.cursor.dropped()
    }
}

impl<'a> Iterator for Datagrams<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        let range = self.cursor.next(self.transfer)?;
        self.transfer.get(range)
    }
}

impl Cursor {
    /// At the start of the block in `transfer`.
    pub fn new(transfer: &[u8]) -> Cursor {
    let mut out = Cursor {
        length: 0,
        table: None,
        pending: 0,
        table_bytes: 0,
        datagrams: 0,
        datagram_bytes: 0,
        dropped: 0,
        fault: None,
    };
    if transfer.len() < HEADER
        || !transfer.starts_with(HEADER_SIGNATURE)
        || word(transfer, 4) != Some(HEADER as u16)
    {
        out.fault = Some(Fault::Header);
        return out;
    }
    // 0: the transfer's short packet ends the block (`NCM` Table 3-1).
    // `wSequence` is not looked at.
    let length = match word(transfer, 8).map(usize::from) {
        Some(0) => Some(transfer.len()),
        other => other,
    };
    match length.and_then(|n| transfer.get(..n)) {
        Some(block) if block.len() >= HEADER => out.length = block.len(),
        _ => {
            out.fault = Some(Fault::BlockLength);
            return out;
        }
    }
    out.pending = word(transfer, 10).map_or(0, usize::from);
    // The first table must be there.
    if out.pending == 0 {
        out.fault = Some(Fault::Index);
    }
    out
    }

    /// Why it ended early, once it has ended.
    pub fn fault(&self) -> Option<Fault> {
        self.fault
    }

    /// Frames passed over for their length.
    pub fn dropped(&self) -> usize {
        self.dropped
    }

    /// Where the next frame is in `transfer`.
    pub fn next(&mut self, transfer: &[u8]) -> Option<Range<usize>> {
        if self.fault.is_some() {
            return None;
        }
        let Some(block) = transfer.get(..self.length) else {
            self.fault = Some(Fault::BlockLength);
            return None;
        };
        match self.step(block) {
            Ok(frame) => frame,
            Err(fault) => {
                self.fault = Some(fault);
                None
            }
        }
    }

    /// Takes the table at `pending`.
    fn open(&mut self, block: &[u8]) -> Result<Table, Fault> {
        let at = self.pending;
        if at % 4 != 0 || at < HEADER {
            return Err(Fault::Index);
        }
        if block.len().checked_sub(at).is_none_or(|room| room < TABLE_MIN) {
            return Err(Fault::Index);
        }
        let length = word(block, at + 4).map_or(0, usize::from);
        if !block[at..].starts_with(TABLE_SIGNATURE)
            || length < TABLE_MIN
            || length % 4 != 0
            || length > block.len() - at
        {
            return Err(Fault::Table);
        }
        // A table has 16 bytes or more, so this also counts them.
        self.table_bytes += length;
        if self.table_bytes > block.len() {
            return Err(Fault::Chain);
        }
        Ok(Table {
            next: at + TABLE_HEAD,
            end: at + length,
            following: word(block, at + 6).map_or(0, usize::from),
        })
    }

    fn step(&mut self, block: &[u8]) -> Result<Option<Range<usize>>, Fault> {
        loop {
            let Some(mut table) = self.table else {
                if self.pending == 0 {
                    return Ok(None);
                }
                self.table = Some(self.open(block)?);
                continue;
            };
            // Every table ends with an empty entry (`NCM` 3.7).
            if table.next >= table.end {
                return Err(Fault::Table);
            }
            let index = word(block, table.next).map_or(0, usize::from);
            let length = word(block, table.next + 2).map_or(0, usize::from);
            if index == 0 || length == 0 {
                self.table = None;
                self.pending = table.following;
                continue;
            }
            table.next += 4;
            self.table = Some(table);
            if index < HEADER {
                return Err(Fault::Datagram);
            }
            let frame = index..index + length;
            if frame.end > block.len() {
                return Err(Fault::Datagram);
            }
            self.datagrams += 1;
            self.datagram_bytes += length;
            if self.datagrams > DATAGRAMS_MAX || self.datagram_bytes > block.len() {
                return Err(Fault::Excess);
            }
            if !(FRAME_MIN..=FRAME_MAX).contains(&length) {
                self.dropped += 1;
                continue;
            }
            return Ok(Some(frame));
        }
    }
}


/// What `GET_NTB_PARAMETERS` said, checked (`NCM` Table 6-3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Parameters {
    /// The device also has 32-bit blocks, so it takes `SET_NTB_FORMAT`.
    pub has_32_bit: bool,
    /// Bytes of the largest block the device sends.
    pub in_max: u32,
    /// Bytes of the largest block the device takes.
    pub out_max: u32,
    /// `wNdpOutDivisor`, at least 1.
    pub divisor: u16,
    /// `wNdpOutPayloadRemainder`, under the divisor.
    pub remainder: u16,
    /// `wNdpOutAlignment`: of a table in a block to the device.
    pub alignment: u16,
    /// Datagrams of a block to the device, at most: 1 to [`SEND_MAX`].
    pub datagrams: u16,
}

impl Parameters {
    /// From the structure's [`PARAMETERS_BYTES`]. `None`: the adapter cannot
    /// be used: no 16-bit blocks, blocks to the host under [`BLOCK_MIN`], or
    /// no full frame fits a block to the device as the device wants it
    /// aligned.
    ///
    /// A divisor, remainder or alignment the document allows is honoured.
    /// Only what it does not allow (a divisor of 0, a remainder not under its
    /// divisor, a table alignment under 4 or no power of two) is replaced by
    /// the plainest.
    pub fn parse(bytes: &[u8]) -> Option<Parameters> {
        let b = bytes.get(..PARAMETERS_BYTES)?;
        if usize::from(word(b, 0)?) < PARAMETERS_BYTES {
            return None;
        }
        let formats = word(b, 2)?;
        let in_max = long(b, 4)?;
        let out_max = long(b, 16)?;
        if formats & 1 == 0 || (in_max as usize) < BLOCK_MIN {
            return None;
        }
        let (mut divisor, mut remainder) = (word(b, 20)?, word(b, 22)?);
        if divisor == 0 || remainder >= divisor {
            (divisor, remainder) = (4, 2);
        }
        let mut alignment = word(b, 24)?;
        if alignment < 4 || !alignment.is_power_of_two() {
            alignment = 4;
        }
        let datagrams = match word(b, 26)? {
            0 => SEND_MAX as u16,
            n => n.min(SEND_MAX as u16),
        };
        let out = Parameters {
            has_32_bit: formats & 2 != 0,
            in_max,
            out_max,
            divisor,
            remainder,
            alignment,
            datagrams,
        };
        // A full frame and its table must fit a block.
        let start = out.place(HEADER);
        let table = (start + FRAME_MAX).next_multiple_of(usize::from(out.alignment));
        (table + TABLE_MIN <= out.send_room()).then_some(out)
    }

    /// Bytes of the blocks the device is told to send: what the driver posts.
    pub fn receive_bytes(&self) -> usize {
        (self.in_max as usize).min(BLOCK_MAX)
    }

    /// Bytes of the largest block this builds.
    pub fn send_bytes(&self) -> usize {
        (self.out_max as usize).min(BLOCK_MAX)
    }

    /// Of [`Parameters::send_bytes`], what the frames and table may take: one
    /// byte is kept for ending a block with a short packet, when the device
    /// takes more than this builds.
    fn send_room(&self) -> usize {
        self.send_bytes().saturating_sub(usize::from((self.out_max as usize) > BLOCK_MAX))
    }

    /// The first place at or after `from` for a frame: its payload, 14 bytes
    /// on, is `remainder` over a multiple of the divisor (`NCM` 3.3.4).
    fn place(&self, from: usize) -> usize {
        let divisor = usize::from(self.divisor);
        let wanted = (usize::from(self.remainder) + divisor - FRAME_MIN % divisor) % divisor;
        from + (wanted + divisor - from % divisor) % divisor
    }
}

/// What [`Builder::push`] did with a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Push {
    /// It is in the block.
    Taken,
    /// No room: finish this block and give the frame to the next.
    Full,
    /// Not a frame: under [`FRAME_MIN`] or over [`FRAME_MAX`] bytes.
    Bad,
}

/// A block to the device being written: the header, the frames, and one table
/// after them.
pub struct Builder<'a> {
    out: &'a mut [u8],
    with: Parameters,
    /// Where the frames end.
    end: usize,
    entries: [(u16, u16); SEND_MAX],
    count: usize,
}

impl<'a> Builder<'a> {
    /// A block in `out`, which holds [`Parameters::send_bytes`]; `None` if it
    /// is shorter.
    pub fn new(out: &'a mut [u8], with: Parameters) -> Option<Builder<'a>> {
        let out = out.get_mut(..with.send_bytes())?;
        Some(Builder { out, with, end: HEADER, entries: [(0, 0); SEND_MAX], count: 0 })
    }

    /// Where a table of `count` datagrams would be and end, after frames that
    /// end at `end`.
    fn table(&self, end: usize, count: usize) -> (usize, usize) {
        let at = end.next_multiple_of(usize::from(self.with.alignment));
        // The empty entry that ends it, and at least 16 bytes.
        (at, at + (TABLE_HEAD + 4 * (count + 1)).max(TABLE_MIN))
    }

    /// Adds a frame.
    pub fn push(&mut self, frame: &[u8]) -> Push {
        if !(FRAME_MIN..=FRAME_MAX).contains(&frame.len()) {
            return Push::Bad;
        }
        if self.count >= usize::from(self.with.datagrams) {
            return Push::Full;
        }
        let at = self.with.place(self.end);
        let end = at + frame.len();
        if self.table(end, self.count + 1).1 > self.with.send_room() {
            return Push::Full;
        }
        self.out[self.end..at].fill(0);
        self.out[at..end].copy_from_slice(frame);
        self.entries[self.count] = (at as u16, frame.len() as u16);
        self.count += 1;
        self.end = end;
        Push::Taken
    }

    /// Completes the block with sequence number `sequence` for an endpoint of
    /// `packet` bytes a packet, and returns its length: the whole transfer,
    /// which needs no packet of no bytes. `None`: it has no frame.
    ///
    /// A block shorter than the device's largest that would end on a full
    /// packet gets one byte of padding, so that it ends with a short one
    /// (`NCM` Table 3-1; one of exactly the largest size has none).
    pub fn finish(self, sequence: u16, packet: u16) -> Option<usize> {
        if self.count == 0 {
            return None;
        }
        let (at, mut end) = self.table(self.end, self.count);
        let out = self.out;
        out[self.end..end].fill(0);
        out[at..at + 4].copy_from_slice(TABLE_SIGNATURE);
        out[at + 4..at + 6].copy_from_slice(&((end - at) as u16).to_le_bytes());
        for (number, &(index, length)) in self.entries[..self.count].iter().enumerate() {
            let entry = at + TABLE_HEAD + 4 * number;
            out[entry..entry + 2].copy_from_slice(&index.to_le_bytes());
            out[entry + 2..entry + 4].copy_from_slice(&length.to_le_bytes());
        }
        if packet != 0 && end % usize::from(packet) == 0 && end < self.with.out_max as usize {
            out[end] = 0;
            end += 1;
        }
        out[..4].copy_from_slice(HEADER_SIGNATURE);
        out[4..6].copy_from_slice(&(HEADER as u16).to_le_bytes());
        out[6..8].copy_from_slice(&sequence.to_le_bytes());
        out[8..10].copy_from_slice(&(end as u16).to_le_bytes());
        out[10..12].copy_from_slice(&(at as u16).to_le_bytes());
        Some(end)
    }
}
