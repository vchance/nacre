//! ICMP echo request and reply (RFC 792), and the one error the stack sends,
//! port unreachable. Other received types are [`Error::Unsupported`] here.

use crate::bytes::{put, put_u16, put_u8, slice, u16_at, u8_at};
use crate::checksum;
use crate::Error;

pub const HEADER_LEN: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Request,
    Reply,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Echo<'a> {
    pub kind: Kind,
    pub ident: u16,
    pub seq: u16,
    pub data: &'a [u8],
}

/// Parses an ICMP message (an IPv4 payload). The checksum covers all of it.
pub fn parse(data: &[u8]) -> Result<Echo<'_>, Error> {
    if data.len() < HEADER_LEN {
        return Err(Error::Truncated);
    }
    if !checksum::verify(data) {
        return Err(Error::BadChecksum);
    }
    let kind = match (u8_at(data, 0)?, u8_at(data, 1)?) {
        (8, 0) => Kind::Request,
        (0, 0) => Kind::Reply,
        _ => return Err(Error::Unsupported),
    };
    Ok(Echo { kind, ident: u16_at(data, 4)?, seq: u16_at(data, 6)?, data: slice(data, HEADER_LEN, data.len())? })
}

/// Writes the message at the start of `buf`. Returns its length.
pub fn emit(buf: &mut [u8], echo: &Echo<'_>) -> Result<usize, Error> {
    let end = HEADER_LEN.checked_add(echo.data.len()).ok_or(Error::BufferTooSmall)?;
    if buf.len() < end {
        return Err(Error::BufferTooSmall);
    }
    put_u8(buf, 0, if echo.kind == Kind::Request { 8 } else { 0 })?;
    put_u8(buf, 1, 0)?;
    put_u16(buf, 2, 0)?;
    put_u16(buf, 4, echo.ident)?;
    put_u16(buf, 6, echo.seq)?;
    put(buf, HEADER_LEN, echo.data)?;
    let sum = checksum::checksum(slice(buf, 0, end)?);
    put_u16(buf, 2, sum)?;
    Ok(end)
}

/// Destination unreachable (type 3) with `code`, quoting the start of the
/// packet that caused it (RFC 792: its IP header and the first 8 bytes of
/// its payload; more is cut). Written at the start of `buf`.
pub fn emit_dest_unreachable(buf: &mut [u8], code: u8, packet: &[u8]) -> Result<usize, Error> {
    let quote = packet.get(..packet.len().min(68)).ok_or(Error::BufferTooSmall)?;
    let end = HEADER_LEN.checked_add(quote.len()).ok_or(Error::BufferTooSmall)?;
    if buf.len() < end {
        return Err(Error::BufferTooSmall);
    }
    put_u8(buf, 0, 3)?;
    put_u8(buf, 1, code)?;
    put_u16(buf, 2, 0)?;
    put(buf, 4, &[0; 4])?;
    put(buf, HEADER_LEN, quote)?;
    let sum = checksum::checksum(slice(buf, 0, end)?);
    put_u16(buf, 2, sum)?;
    Ok(end)
}

/// The code of a port-unreachable error.
pub const PORT_UNREACHABLE: u8 = 3;
