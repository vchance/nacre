//! Ethernet II (5.2): no VLAN tags, no 802.3 length frames, no FCS (the
//! device strips and adds it).

use crate::bytes::{array_at, put, put_u16, slice};
use crate::{Error, Mac};

pub const HEADER_LEN: usize = 14;
pub const ETHERTYPE_IPV4: u16 = 0x0800;
pub const ETHERTYPE_ARP: u16 = 0x0806;
/// The largest frame without FCS: 14 + a 1 500 byte payload.
pub const MAX_FRAME: usize = 1514;

/// A parsed frame. The payload includes any padding the sender added to
/// reach 60 bytes: the layer above trims by its own length field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame<'a> {
    pub dst: Mac,
    pub src: Mac,
    pub ethertype: u16,
    pub payload: &'a [u8],
}

pub fn parse(data: &[u8]) -> Result<Frame<'_>, Error> {
    let dst = Mac(array_at(data, 0)?);
    let src = Mac(array_at(data, 6)?);
    let ethertype = u16::from_be_bytes(array_at(data, 12)?);
    // Below 0x0600 the field is a length (802.3); 0x8100 and 0x88a8 are VLAN tags.
    if ethertype < 0x0600 || ethertype == 0x8100 || ethertype == 0x88a8 {
        return Err(Error::Unsupported);
    }
    let payload = slice(data, HEADER_LEN, data.len())?;
    Ok(Frame { dst, src, ethertype, payload })
}

/// Writes the 14-byte header at the start of `buf`. Returns [`HEADER_LEN`].
pub fn emit_header(buf: &mut [u8], dst: Mac, src: Mac, ethertype: u16) -> Result<usize, Error> {
    put(buf, 0, &dst.0)?;
    put(buf, 6, &src.0)?;
    put_u16(buf, 12, ethertype)?;
    Ok(HEADER_LEN)
}

/// Writes a whole frame: header then `payload`. Returns its length.
pub fn emit(buf: &mut [u8], dst: Mac, src: Mac, ethertype: u16, payload: &[u8]) -> Result<usize, Error> {
    let end = HEADER_LEN.checked_add(payload.len()).ok_or(Error::BufferTooSmall)?;
    if buf.len() < end {
        return Err(Error::BufferTooSmall);
    }
    emit_header(buf, dst, src, ethertype)?;
    put(buf, HEADER_LEN, payload)?;
    Ok(end)
}
