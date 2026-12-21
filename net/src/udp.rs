//! UDP (RFC 768) over IPv4. A received checksum of zero means "none" and is
//! accepted; one we send is never zero.

use crate::bytes::{put, put_u16, slice, u16_at};
use crate::checksum;
use crate::{Error, Ipv4Addr};

pub const HEADER_LEN: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Datagram<'a> {
    pub src_port: u16,
    pub dst_port: u16,
    pub payload: &'a [u8],
}

/// Parses a UDP datagram (an IPv4 payload) between `src` and `dst`.
pub fn parse<'a>(data: &'a [u8], src: Ipv4Addr, dst: Ipv4Addr) -> Result<Datagram<'a>, Error> {
    if data.len() < HEADER_LEN {
        return Err(Error::Truncated);
    }
    let length = usize::from(u16_at(data, 4)?);
    if length < HEADER_LEN || length > data.len() {
        return Err(Error::BadLength);
    }
    let datagram = slice(data, 0, length)?;
    if u16_at(data, 6)? != 0 {
        let seed = checksum::pseudo_header(src, dst, crate::ipv4::PROTO_UDP, length as u16);
        if checksum::fold(checksum::sum(datagram, seed)) != 0xffff {
            return Err(Error::BadChecksum);
        }
    }
    Ok(Datagram { src_port: u16_at(data, 0)?, dst_port: u16_at(data, 2)?, payload: slice(datagram, HEADER_LEN, length)? })
}

/// Writes the datagram at the start of `buf`. Returns its length.
pub fn emit(buf: &mut [u8], src: Ipv4Addr, dst: Ipv4Addr, datagram: &Datagram<'_>) -> Result<usize, Error> {
    let end = HEADER_LEN.checked_add(datagram.payload.len()).ok_or(Error::BadLength)?;
    let length = u16::try_from(end).map_err(|_| Error::BadLength)?;
    if buf.len() < end {
        return Err(Error::BufferTooSmall);
    }
    put_u16(buf, 0, datagram.src_port)?;
    put_u16(buf, 2, datagram.dst_port)?;
    put_u16(buf, 4, length)?;
    put_u16(buf, 6, 0)?;
    put(buf, HEADER_LEN, datagram.payload)?;
    let seed = checksum::pseudo_header(src, dst, crate::ipv4::PROTO_UDP, length);
    let sum = !checksum::fold(checksum::sum(slice(buf, 0, end)?, seed));
    put_u16(buf, 6, if sum == 0 { 0xffff } else { sum })?;
    Ok(end)
}
