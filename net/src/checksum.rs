//! The Internet checksum (RFC 1071): the ones' complement of the ones'
//! complement sum of 16-bit big-endian words, an odd last byte padded with
//! a zero on its right.

use crate::Ipv4Addr;

/// Adds `data` to a running sum. `data` is taken to start on a word
/// boundary; to sum in pieces, every piece but the last must be of even
/// length. The sum is not folded: it cannot overflow for data under 2^47 bytes.
pub fn sum(data: &[u8], initial: u64) -> u64 {
    let mut total = initial;
    let mut words = data.chunks_exact(2);
    for pair in &mut words {
        if let &[a, b] = pair {
            total += u64::from(u16::from_be_bytes([a, b]));
        }
    }
    if let &[last] = words.remainder() {
        total += u64::from(u16::from_be_bytes([last, 0]));
    }
    total
}

/// Folds a running sum to 16 bits.
pub fn fold(mut total: u64) -> u16 {
    while total > 0xffff {
        total = (total & 0xffff) + (total >> 16);
    }
    total as u16
}

/// The checksum field's value for `data` (the field itself zero in it).
pub fn checksum(data: &[u8]) -> u16 {
    !fold(sum(data, 0))
}

/// True if `data`, with its checksum field in place, sums to all ones.
pub fn verify(data: &[u8]) -> bool {
    fold(sum(data, 0)) == 0xffff
}

/// The IPv4 pseudo-header's contribution (RFC 768, RFC 9293 3.1) for a
/// transport segment of `length` bytes.
pub fn pseudo_header(src: Ipv4Addr, dst: Ipv4Addr, protocol: u8, length: u16) -> u64 {
    sum(&src.0, 0) + sum(&dst.0, 0) + u64::from(protocol) + u64::from(length)
}
