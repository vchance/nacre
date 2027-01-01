//! The answer of an NTS server over NTP (RFC 8915 section 5).
//!
//! The input is read twice: as a whole packet, which anybody on the path can send, and as the parts of one that the
//! server sealed, so that what is behind the authenticator is reached.
//!
//! Run with `cargo +nightly fuzz run nts_ntp` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_nts::ntp::{Question, reply};
use nacre_nts::{Key, seal};

fuzz_target!(|data: &[u8]| {
    let key = Key::new(&mut [7; 32]);
    let asked = Question { id: [1; 32], nonce: [2; 16], transmit: [3; 8] };
    // Anybody's packet: nothing in it can be authentic.
    assert!(reply(data, &asked, &key).is_err());
    let Some((header, inside)) = data.split_first_chunk::<48>() else { return };
    let mut packet = header.to_vec();
    packet[0] = (packet[0] & 0xc0) | 0x24;
    packet[24..32].copy_from_slice(&asked.transmit);
    packet.extend_from_slice(&[1, 4, 0, 36]);
    packet.extend_from_slice(&asked.id);
    let nonce = [4; 16];
    let Some(sealed) = seal(&key, &[&packet, &nonce], &inside[..inside.len().min(1024)]) else { return };
    packet.extend_from_slice(&[4, 4]);
    packet.extend_from_slice(&((24 + sealed.len().next_multiple_of(4)) as u16).to_be_bytes());
    packet.extend_from_slice(&16u16.to_be_bytes());
    packet.extend_from_slice(&(sealed.len() as u16).to_be_bytes());
    packet.extend_from_slice(&nonce);
    packet.extend_from_slice(&sealed);
    packet.resize(packet.len().next_multiple_of(4), 0);
    if let Ok(answer) = reply(&packet, &asked, &key) {
        assert!(answer.sent >= answer.received);
        assert!(answer.cookies.iter().all(|c| !c.is_empty()));
    }
});
