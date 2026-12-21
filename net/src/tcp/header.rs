//! The TCP header (RFC 9293 3.1) and the options this stack understands:
//! MSS (RFC 9293 3.7.1) and window scale (RFC 7323 2). Every other option is
//! skipped; timestamps and SACK are ignored (docs/design-network.md 5.4).

use crate::bytes::{put, put_u16, put_u8, slice, u16_at, u8_at};
use crate::checksum;
use crate::{Error, Ipv4Addr};

pub const HEADER_LEN: usize = 20;
/// The largest header this crate sends: MSS, NOP, window scale.
pub const MAX_HEADER_LEN: usize = 28;

pub const FIN: u8 = 0x01;
pub const SYN: u8 = 0x02;
pub const RST: u8 = 0x04;
pub const PSH: u8 = 0x08;
pub const ACK: u8 = 0x10;
pub const URG: u8 = 0x20;

/// The largest window-scale shift (RFC 7323 2.3).
pub const MAX_SHIFT: u8 = 14;

/// The fields of a header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Header {
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    /// The window field as it is on the wire, unscaled.
    pub window: u16,
    pub urgent: u16,
    pub mss: Option<u16>,
    pub window_scale: Option<u8>,
}

impl Header {
    pub fn has(&self, flag: u8) -> bool {
        self.flags & flag != 0
    }

    /// The header's length on the wire, options included.
    pub fn wire_len(&self) -> usize {
        let mut n = HEADER_LEN;
        if self.mss.is_some() {
            n += 4;
        }
        if self.window_scale.is_some() {
            n += 4; // a NOP and the three-byte option
        }
        n
    }
}

/// A parsed segment: the header and the data after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment<'a> {
    pub header: Header,
    pub payload: &'a [u8],
}

impl Segment<'_> {
    /// The length in sequence space: data, plus one each for SYN and FIN.
    pub fn seq_len(&self) -> u32 {
        (self.payload.len() as u32)
            .wrapping_add(u32::from(self.header.has(SYN)))
            .wrapping_add(u32::from(self.header.has(FIN)))
    }
}

/// Parses a TCP segment (an IPv4 payload) between `src` and `dst`, verifying
/// the checksum.
pub fn parse<'a>(data: &'a [u8], src: Ipv4Addr, dst: Ipv4Addr) -> Result<Segment<'a>, Error> {
    if data.len() < HEADER_LEN {
        return Err(Error::Truncated);
    }
    let length = u16::try_from(data.len()).map_err(|_| Error::BadLength)?;
    let header_len = usize::from(u8_at(data, 12)? >> 4) * 4;
    if header_len < HEADER_LEN || header_len > data.len() {
        return Err(Error::BadLength);
    }
    let seed = checksum::pseudo_header(src, dst, crate::ipv4::PROTO_TCP, length);
    if checksum::fold(checksum::sum(data, seed)) != 0xffff {
        return Err(Error::BadChecksum);
    }
    let mut header = Header {
        src_port: u16_at(data, 0)?,
        dst_port: u16_at(data, 2)?,
        seq: u32::from_be_bytes(crate::bytes::array_at(data, 4)?),
        ack: u32::from_be_bytes(crate::bytes::array_at(data, 8)?),
        flags: u8_at(data, 13)? & 0x3f,
        window: u16_at(data, 14)?,
        urgent: u16_at(data, 18)?,
        mss: None,
        window_scale: None,
    };
    parse_options(slice(data, HEADER_LEN, header_len)?, &mut header)?;
    Ok(Segment { header, payload: slice(data, header_len, data.len())? })
}

fn parse_options(mut opts: &[u8], header: &mut Header) -> Result<(), Error> {
    while let Some((&kind, rest)) = opts.split_first() {
        match kind {
            0 => return Ok(()),
            1 => opts = rest,
            _ => {
                let len = usize::from(*rest.first().ok_or(Error::BadField)?);
                if len < 2 || len > opts.len() {
                    return Err(Error::BadField);
                }
                let body = slice(opts, 2, len)?;
                match (kind, body) {
                    (2, &[a, b]) => header.mss = Some(u16::from_be_bytes([a, b])),
                    (2, _) => return Err(Error::BadField),
                    (3, &[s]) => header.window_scale = Some(s.min(MAX_SHIFT)),
                    (3, _) => return Err(Error::BadField),
                    _ => {}
                }
                opts = slice(opts, len, opts.len())?;
            }
        }
    }
    Ok(())
}

/// Writes the segment at the start of `buf` with its checksum. Returns the
/// length written.
pub fn emit(buf: &mut [u8], src: Ipv4Addr, dst: Ipv4Addr, header: &Header, payload: &[u8]) -> Result<usize, Error> {
    let end = header.wire_len().checked_add(payload.len()).ok_or(Error::BadLength)?;
    if buf.len() < end {
        return Err(Error::BufferTooSmall);
    }
    put(buf, header.wire_len(), payload)?;
    emit_in_place(buf, src, dst, header, payload.len())
}

/// Like [`emit`], for a payload of `payload_len` bytes the caller has
/// already written at `buf[header.wire_len()..]`.
pub fn emit_in_place(buf: &mut [u8], src: Ipv4Addr, dst: Ipv4Addr, header: &Header, payload_len: usize) -> Result<usize, Error> {
    let header_len = header.wire_len();
    let end = header_len.checked_add(payload_len).ok_or(Error::BadLength)?;
    let length = u16::try_from(end).map_err(|_| Error::BadLength)?;
    if buf.len() < end {
        return Err(Error::BufferTooSmall);
    }
    put_u16(buf, 0, header.src_port)?;
    put_u16(buf, 2, header.dst_port)?;
    put(buf, 4, &header.seq.to_be_bytes())?;
    put(buf, 8, &header.ack.to_be_bytes())?;
    put_u8(buf, 12, ((header_len / 4) as u8) << 4)?;
    put_u8(buf, 13, header.flags & 0x3f)?;
    put_u16(buf, 14, header.window)?;
    put_u16(buf, 16, 0)?;
    put_u16(buf, 18, header.urgent)?;
    let mut at = HEADER_LEN;
    if let Some(mss) = header.mss {
        put(buf, at, &[2, 4])?;
        put_u16(buf, at + 2, mss)?;
        at += 4;
    }
    if let Some(shift) = header.window_scale {
        put(buf, at, &[1, 3, 3, shift.min(MAX_SHIFT)])?;
    }
    let seed = checksum::pseudo_header(src, dst, crate::ipv4::PROTO_TCP, length);
    let sum = !checksum::fold(checksum::sum(slice(buf, 0, end)?, seed));
    put_u16(buf, 16, sum)?;
    Ok(end)
}
