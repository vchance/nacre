//! SipHash-2-4 (Aumasson and Bernstein), the keyed hash of the initial
//! sequence numbers (RFC 6528).

use super::{Endpoint, seq::Seq};

/// A 128-bit secret. The crate has no randomness source: the caller draws
/// the key from its own entropy and must not share it.
#[derive(Clone, Copy)]
pub struct IsnKey(pub [u8; 16]);

impl core::fmt::Debug for IsnKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("IsnKey(..)")
    }
}

fn round(v: &mut [u64; 4]) {
    let [v0, v1, v2, v3] = v;
    *v0 = v0.wrapping_add(*v1);
    *v1 = v1.rotate_left(13);
    *v1 ^= *v0;
    *v0 = v0.rotate_left(32);
    *v2 = v2.wrapping_add(*v3);
    *v3 = v3.rotate_left(16);
    *v3 ^= *v2;
    *v0 = v0.wrapping_add(*v3);
    *v3 = v3.rotate_left(21);
    *v3 ^= *v0;
    *v2 = v2.wrapping_add(*v1);
    *v1 = v1.rotate_left(17);
    *v1 ^= *v2;
    *v2 = v2.rotate_left(32);
}

fn le64(bytes: &[u8]) -> u64 {
    let mut word = [0u8; 8];
    for (d, s) in word.iter_mut().zip(bytes) {
        *d = *s;
    }
    u64::from_le_bytes(word)
}

/// SipHash-2-4 of `data` under `key`.
pub fn siphash24(key: &[u8; 16], data: &[u8]) -> u64 {
    let k0 = le64(key.get(..8).unwrap_or(&[]));
    let k1 = le64(key.get(8..).unwrap_or(&[]));
    let mut v = [
        k0 ^ 0x736f_6d65_7073_6575,
        k1 ^ 0x646f_7261_6e64_6f6d,
        k0 ^ 0x6c79_6765_6e65_7261,
        k1 ^ 0x7465_6462_7974_6573,
    ];
    let mut chunks = data.chunks_exact(8);
    for chunk in &mut chunks {
        let m = le64(chunk);
        v[3] ^= m;
        round(&mut v);
        round(&mut v);
        v[0] ^= m;
    }
    let mut last = le64(chunks.remainder());
    last |= (data.len() as u64 & 0xff) << 56;
    v[3] ^= last;
    round(&mut v);
    round(&mut v);
    v[0] ^= last;
    v[2] ^= 0xff;
    for _ in 0..4 {
        round(&mut v);
    }
    v[0] ^ v[1] ^ v[2] ^ v[3]
}

/// The initial sequence number for a connection (RFC 6528): a keyed hash of
/// the four-tuple plus a clock that ticks every 4 microseconds. `now_ms` is
/// the caller's monotonic millisecond tick.
pub fn isn(key: &IsnKey, local: Endpoint, remote: Endpoint, now_ms: u64) -> Seq {
    let mut input = [0u8; 12];
    let parts: [&[u8]; 4] = [&local.addr.0, &remote.addr.0, &local.port.to_be_bytes(), &remote.port.to_be_bytes()];
    let mut at = 0usize;
    for part in parts {
        for byte in part {
            if let Some(slot) = input.get_mut(at) {
                *slot = *byte;
            }
            at += 1;
        }
    }
    let hash = siphash24(&key.0, &input);
    Seq((hash as u32).wrapping_add((now_ms.wrapping_mul(250)) as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_vector() {
        // The SipHash paper's test: key 00..0f, input 00..0e.
        let mut key = [0u8; 16];
        for (i, b) in key.iter_mut().enumerate() {
            *b = i as u8;
        }
        let mut data = [0u8; 15];
        for (i, b) in data.iter_mut().enumerate() {
            *b = i as u8;
        }
        assert_eq!(siphash24(&key, &data), 0xa129_ca61_49be_45e5);
        assert_eq!(siphash24(&key, &[]), 0x726f_db47_dd0e_0e31);
    }
}
