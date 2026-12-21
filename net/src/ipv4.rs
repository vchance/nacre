//! IPv4 (RFC 791), as 5.2 decides: options in a received packet are skipped
//! and none are sent; a fragment (more-fragments set, or a non-zero offset)
//! is refused with [`Error::Fragment`], never reassembled.

use crate::bytes::{array_at, put, put_u16, put_u8, slice, u16_at, u8_at};
use crate::checksum;
use crate::{Error, Ipv4Addr};

/// The header this crate sends: no options.
pub const HEADER_LEN: usize = 20;
pub const PROTO_ICMP: u8 = 1;
pub const PROTO_TCP: u8 = 6;
pub const PROTO_UDP: u8 = 17;

/// The fields of a header that a sender chooses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Repr {
    /// The type-of-service byte (DSCP and ECN).
    pub tos: u8,
    pub id: u16,
    pub dont_fragment: bool,
    pub ttl: u8,
    pub protocol: u8,
    pub src: Ipv4Addr,
    pub dst: Ipv4Addr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet<'a> {
    pub repr: Repr,
    /// Header length in bytes, options included (20 to 60).
    pub header_len: usize,
    /// The bytes after the header, up to the total length: Ethernet padding
    /// is cut off.
    pub payload: &'a [u8],
}

pub fn parse(data: &[u8]) -> Result<Packet<'_>, Error> {
    let first = u8_at(data, 0)?;
    if first >> 4 != 4 {
        return Err(Error::BadField);
    }
    let header_len = usize::from(first & 0x0f) * 4;
    if header_len < HEADER_LEN {
        return Err(Error::BadLength);
    }
    let header = slice(data, 0, header_len)?;
    let total = usize::from(u16_at(data, 2)?);
    if total < header_len || total > data.len() {
        return Err(Error::BadLength);
    }
    if !checksum::verify(header) {
        return Err(Error::BadChecksum);
    }
    let flags_offset = u16_at(data, 6)?;
    if flags_offset & 0x2000 != 0 || flags_offset & 0x1fff != 0 {
        return Err(Error::Fragment);
    }
    Ok(Packet {
        repr: Repr {
            tos: u8_at(data, 1)?,
            id: u16_at(data, 4)?,
            dont_fragment: flags_offset & 0x4000 != 0,
            ttl: u8_at(data, 8)?,
            protocol: u8_at(data, 9)?,
            src: Ipv4Addr(array_at(data, 12)?),
            dst: Ipv4Addr(array_at(data, 16)?),
        },
        header_len,
        payload: slice(data, header_len, total)?,
    })
}

/// Writes a 20-byte header for a payload of `payload_len` bytes. Returns
/// [`HEADER_LEN`]. The caller writes the payload after it.
pub fn emit_header(buf: &mut [u8], repr: &Repr, payload_len: usize) -> Result<usize, Error> {
    let total = payload_len.checked_add(HEADER_LEN).ok_or(Error::BadLength)?;
    let total = u16::try_from(total).map_err(|_| Error::BadLength)?;
    put_u8(buf, 0, 0x45)?;
    put_u8(buf, 1, repr.tos)?;
    put_u16(buf, 2, total)?;
    put_u16(buf, 4, repr.id)?;
    put_u16(buf, 6, if repr.dont_fragment { 0x4000 } else { 0 })?;
    put_u8(buf, 8, repr.ttl)?;
    put_u8(buf, 9, repr.protocol)?;
    put_u16(buf, 10, 0)?;
    put(buf, 12, &repr.src.0)?;
    put(buf, 16, &repr.dst.0)?;
    let sum = checksum::checksum(slice(buf, 0, HEADER_LEN)?);
    put_u16(buf, 10, sum)?;
    Ok(HEADER_LEN)
}

/// Writes header and `payload`. Returns the total length.
pub fn emit(buf: &mut [u8], repr: &Repr, payload: &[u8]) -> Result<usize, Error> {
    let end = HEADER_LEN.checked_add(payload.len()).ok_or(Error::BadLength)?;
    if end > usize::from(u16::MAX) {
        return Err(Error::BadLength);
    }
    if buf.len() < end {
        return Err(Error::BufferTooSmall);
    }
    emit_header(buf, repr, payload.len())?;
    put(buf, HEADER_LEN, payload)?;
    Ok(end)
}
