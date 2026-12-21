//! ARP for IPv4 over Ethernet (RFC 826). Requests and replies only. What to
//! believe is the cache's business (5.3), not the parser's.

use crate::bytes::{array_at, put, put_u16, u16_at};
use crate::{Error, Ipv4Addr, Mac};

pub const LEN: usize = 28;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Request,
    Reply,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet {
    pub operation: Operation,
    pub sender_mac: Mac,
    pub sender_ip: Ipv4Addr,
    pub target_mac: Mac,
    pub target_ip: Ipv4Addr,
}

/// Parses an ARP payload. Bytes after the 28 (Ethernet padding) are ignored.
pub fn parse(data: &[u8]) -> Result<Packet, Error> {
    if data.len() < LEN {
        return Err(Error::Truncated);
    }
    if u16_at(data, 0)? != 1 || u16_at(data, 2)? != 0x0800 || data.get(4) != Some(&6) || data.get(5) != Some(&4) {
        return Err(Error::BadField);
    }
    let operation = match u16_at(data, 6)? {
        1 => Operation::Request,
        2 => Operation::Reply,
        _ => return Err(Error::Unsupported),
    };
    Ok(Packet {
        operation,
        sender_mac: Mac(array_at(data, 8)?),
        sender_ip: Ipv4Addr(array_at(data, 14)?),
        target_mac: Mac(array_at(data, 18)?),
        target_ip: Ipv4Addr(array_at(data, 24)?),
    })
}

/// Writes the packet at the start of `buf`. Returns [`LEN`].
pub fn emit(buf: &mut [u8], packet: &Packet) -> Result<usize, Error> {
    put_u16(buf, 0, 1)?;
    put_u16(buf, 2, 0x0800)?;
    put(buf, 4, &[6, 4])?;
    put_u16(buf, 6, if packet.operation == Operation::Request { 1 } else { 2 })?;
    put(buf, 8, &packet.sender_mac.0)?;
    put(buf, 14, &packet.sender_ip.0)?;
    put(buf, 18, &packet.target_mac.0)?;
    put(buf, 24, &packet.target_ip.0)?;
    Ok(LEN)
}
