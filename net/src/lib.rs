//! The network stack's wire formats (docs/design-network.md 5.2 and 5.3,
//! stage N1): Ethernet II, ARP, IPv4, ICMP echo, UDP, and the Internet
//! checksum.
//!
//! Every `parse` borrows the bytes it is given and returns a small value
//! whose payload borrows from them; every `emit` writes into a buffer the
//! caller supplies and returns the length written. Bytes from the network
//! are hostile: each length and offset is checked, nothing panics, and a
//! failure is a typed [`Error`]. The crate denies indexing, `unwrap` and
//! `expect` outside tests to hold that line.
//!
//! What is accepted is narrow on purpose (5.2): no VLAN tags, no 802.3
//! length frames, IPv4 options are skipped and never sent, and fragments are
//! refused with [`Error::Fragment`] so the caller can count them.
#![no_std]
#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::indexing_slicing, clippy::unwrap_used, clippy::expect_used))]

pub mod arp;
pub mod attach;
pub mod arp_cache;
pub mod checksum;
pub mod client;
pub mod dhcp;
pub mod dns;
pub mod ethernet;
pub mod frame;
pub mod grant;
pub mod http;
pub mod icmp;
pub mod ipv4;
pub mod proto;
pub mod stack;
pub mod tcp;
pub mod udp;

mod bytes;

/// Why a packet was refused, or could not be built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The input ends before the header, or the data a field names.
    Truncated,
    /// A length field is impossible (too small, past the input, past 65 535).
    BadLength,
    /// The checksum does not verify.
    BadChecksum,
    /// A field has a value this format does not allow (an IP version other
    /// than 4, an ARP hardware type that is not Ethernet).
    BadField,
    /// A valid packet of a kind this stack does not handle (VLAN, 802.3
    /// length frames, other ARP operations, other ICMP types).
    Unsupported,
    /// An IPv4 fragment: more-fragments set, or a non-zero offset. Not
    /// reassembled; the caller counts it.
    Fragment,
    /// The output buffer is too small.
    BufferTooSmall,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Error::Truncated => "truncated",
            Error::BadLength => "bad length",
            Error::BadChecksum => "bad checksum",
            Error::BadField => "bad field",
            Error::Unsupported => "unsupported",
            Error::Fragment => "fragment",
            Error::BufferTooSmall => "buffer too small",
        })
    }
}

/// A 48-bit Ethernet address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Mac(pub [u8; 6]);

impl Mac {
    pub const BROADCAST: Mac = Mac([0xff; 6]);
    pub const ZERO: Mac = Mac([0; 6]);
}

/// An IPv4 address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Ipv4Addr(pub [u8; 4]);

impl Ipv4Addr {
    pub const UNSPECIFIED: Ipv4Addr = Ipv4Addr([0; 4]);
    pub const BROADCAST: Ipv4Addr = Ipv4Addr([0xff; 4]);
}
