//! A whole received frame, parsed down to the transport header: the entry
//! point the fuzz target and the stack's receive path share.

use crate::{arp, ethernet, icmp, ipv4, udp, Error};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Payload<'a> {
    Arp(arp::Packet),
    Icmp(ipv4::Repr, icmp::Echo<'a>),
    Udp(ipv4::Repr, udp::Datagram<'a>),
    /// IPv4 of another protocol (TCP, for now): the segment, unparsed.
    Other(ipv4::Repr, &'a [u8]),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Parsed<'a> {
    pub eth: ethernet::Frame<'a>,
    pub payload: Payload<'a>,
}

pub fn parse(data: &[u8]) -> Result<Parsed<'_>, Error> {
    let eth = ethernet::parse(data)?;
    let payload = match eth.ethertype {
        ethernet::ETHERTYPE_ARP => Payload::Arp(arp::parse(eth.payload)?),
        ethernet::ETHERTYPE_IPV4 => {
            let ip = ipv4::parse(eth.payload)?;
            match ip.repr.protocol {
                // An ICMP message that is not an echo (an error, say) is
                // another protocol's business here, once its checksum holds.
                ipv4::PROTO_ICMP => match icmp::parse(ip.payload) {
                    Ok(echo) => Payload::Icmp(ip.repr, echo),
                    Err(Error::Unsupported) => Payload::Other(ip.repr, ip.payload),
                    Err(error) => return Err(error),
                },
                ipv4::PROTO_UDP => Payload::Udp(ip.repr, udp::parse(ip.payload, ip.repr.src, ip.repr.dst)?),
                _ => Payload::Other(ip.repr, ip.payload),
            }
        }
        _ => return Err(Error::Unsupported),
    };
    Ok(Parsed { eth, payload })
}
