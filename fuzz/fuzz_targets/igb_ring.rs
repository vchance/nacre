//! A hostile I210 against `igb`'s descriptor rings
//! (`docs/design-laptop-network.md` 4.6, stage L2): the input is a script of
//! posts by the driver and arbitrary writes by the device anywhere in both
//! rings. Nothing may panic; a buffer comes back only while the device holds
//! it, and only once; no wake takes more than its bound; no frame is longer
//! than the stack takes; every descriptor the driver writes points into its
//! pool; and no buffer is ever lost: after any wake, even one that breaks a
//! rule, every buffer is the stack's or the device's, and a reset names
//! exactly the device's.
//!
//! Run with `cargo +nightly fuzz run igb_ring` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_igb::rings::{Rx, RxSink, Sent, Tx, DESCRIPTOR, RING, RING_BYTES};
use nacre_igb::{Hw, Ring, BUFFER, HEADER, MAX_FRAME, MIN_FRAME, PER_WAKE};

const RX_POOL: u64 = 0x2000_0000;
const TX_POOL: u64 = 0x3000_0000;

/// The two rings. No registers: the rings need only their tails told.
struct Machine {
    rings: [Vec<u8>; 2],
}

impl Hw for Machine {
    fn read32(&mut self, _: usize) -> u32 {
        unreachable!("the rings read no register")
    }
    fn write32(&mut self, _: usize, _: u32) {
        unreachable!("the rings write no register")
    }
    fn load(&mut self, ring: Ring, at: usize) -> u32 {
        u32::from_le_bytes(self.rings[ring as usize][at..at + 4].try_into().unwrap())
    }
    fn store(&mut self, ring: Ring, at: usize, value: u32) {
        // Word 0 of a descriptor the driver fills is a buffer's address, past
        // its header.
        if at % DESCRIPTOR == 0 && value != 0 {
            let pool = if ring == Ring::Rx { RX_POOL } else { TX_POOL };
            let offset = u64::from(value) - pool;
            assert!(offset < 256 * BUFFER as u64 && offset % BUFFER as u64 == HEADER as u64);
        }
        self.rings[ring as usize][at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    fn notify(&mut self, _: usize, tail: u32) {
        assert!((tail as usize) < RING);
    }
    fn now(&mut self) -> u64 {
        0
    }
    fn idle(&mut self, _: u64, _: u32) {}
}

/// The stack's side: what the driver believes, kept apart from `Rx`.
struct Sink<'a> {
    held: &'a mut [bool; 256],
    room: bool,
    taken: usize,
}

impl RxSink for Sink<'_> {
    fn frame(&mut self, id: u16, length: usize) -> bool {
        assert!((MIN_FRAME..=MAX_FRAME).contains(&length));
        assert!(self.held[usize::from(id)], "delivered a buffer the device did not hold");
        self.taken += 1;
        if self.room {
            self.held[usize::from(id)] = false;
        }
        self.room
    }
}

fn count(held: &[bool; 256]) -> usize {
    held.iter().filter(|&&h| h).count()
}

fn named(map: [u64; 4]) -> Vec<usize> {
    (0..256).filter(|&id| map[id / 64] & 1 << (id % 64) != 0).collect()
}

fn marked(held: &[bool; 256]) -> Vec<usize> {
    (0..256).filter(|&id| held[id]).collect()
}

fuzz_target!(|data: &[u8]| {
    let mut script = data;
    let mut machine = Machine { rings: [vec![0; RING_BYTES], vec![0; RING_BYTES]] };
    let (mut rx, mut tx) = (Rx::new(RX_POOL), Tx::new(TX_POOL));
    let (mut given, mut sent) = ([false; 256], [false; 256]);
    // Where each ring's head is, so that the script can write near it.
    let (mut rx_head, mut tx_head) = (0usize, 0usize);
    while let Some((&op, rest)) = script.split_first() {
        script = rest;
        match op % 10 {
            // A receive post, or a run of them.
            0 => {
                let Some((bytes, rest)) = script.split_at_checked(2) else { return };
                script = rest;
                for id in (0..=u16::from(bytes[1])).map(|k| u16::from(bytes[0]) + k) {
                    let ok = rx.post(&mut machine, id).is_ok();
                    assert_eq!(ok, id < 256 && !given[usize::from(id)]);
                    if ok {
                        given[usize::from(id)] = true;
                    }
                }
                rx.publish(&mut machine);
            }
            // A transmit post of any length.
            1 => {
                let Some((bytes, rest)) = script.split_at_checked(3) else { return };
                script = rest;
                let id = u16::from(bytes[0]);
                let length = u32::from(u16::from_le_bytes([bytes[1], bytes[2]]));
                match tx.post(&mut machine, id, length) {
                    Ok(Sent::Queued) => {
                        assert!(!sent[usize::from(id)]);
                        sent[usize::from(id)] = true;
                    }
                    Ok(Sent::Dropped) | Err(_) => {}
                }
                tx.publish(&mut machine);
            }
            // The device writes a word of a ring, at or after the head, or
            // anywhere.
            2 | 3 => {
                let Some((bytes, rest)) = script.split_at_checked(7) else { return };
                script = rest;
                let ring = usize::from(op % 10 == 3);
                let head = if ring == 0 { rx_head } else { tx_head };
                let near = bytes[0] & 0x80 == 0;
                let slot = if near { head + usize::from(bytes[1]) } else { usize::from(u16::from_le_bytes([bytes[0], bytes[1]])) } % RING;
                let at = slot * DESCRIPTOR + 4 * usize::from(bytes[2] % 4);
                machine.rings[ring][at..at + 4].copy_from_slice(&bytes[3..7]);
            }
            4 | 5 => {
                let room = op % 10 == 4;
                let held = count(&given);
                let mut sink = Sink { held: &mut given, room, taken: 0 };
                let before = rx.counts();
                let result = rx.wake(&mut machine, &mut sink);
                let delivered = sink.taken;
                let after = rx.counts();
                let dropped = (after.runt + after.oversize + after.errored) - (before.runt + before.oversize + before.errored);
                let taken = delivered + dropped as usize;
                assert!(taken <= PER_WAKE);
                rx_head = (rx_head + taken) % RING;
                assert!(count(&given) <= held);
                match result {
                    Ok(woke) => assert_eq!(woke.taken, taken),
                    Err(_) => {
                        assert_eq!(named(rx.reset(&mut machine)), marked(&given), "a buffer was lost");
                        given = [false; 256];
                        rx_head = 0;
                    }
                }
            }
            6 => {
                let mut taken = 0;
                tx.reap(&mut machine, |id| {
                    assert!(sent[usize::from(id)], "a buffer the device did not hold came back");
                    sent[usize::from(id)] = false;
                    taken += 1;
                });
                assert!(taken <= PER_WAKE);
                tx_head = (tx_head + taken) % RING;
            }
            // Both checks of a stack's post, with any pool, offset and length:
            // what is allowed names a whole free buffer, and can be posted.
            7 => {
                let Some((bytes, rest)) = script.split_at_checked(12) else { return };
                script = rest;
                let pool = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize % (2 * 256 * BUFFER);
                let mut offset = u64::from(u32::from_le_bytes(bytes[4..8].try_into().unwrap()));
                if op & 0x10 == 0 {
                    offset = offset % 600 * BUFFER as u64;
                }
                let length = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
                let length = if op & 0x20 == 0 { u32::from_le_bytes(bytes[8..12].try_into().unwrap()) } else { length };
                let whole = |id: u16| {
                    usize::from(id) < 256 && u64::from(id) * BUFFER as u64 == offset && offset + BUFFER as u64 <= pool as u64
                };
                if let Ok(id) = rx.check(pool, offset, length) {
                    assert!(length == BUFFER as u32 && whole(id) && !given[usize::from(id)]);
                    rx.post(&mut machine, id).unwrap();
                    given[usize::from(id)] = true;
                    rx.publish(&mut machine);
                }
                if let Ok(id) = tx.check(pool, offset, length) {
                    let frame = length as usize - HEADER;
                    assert!((MIN_FRAME..=MAX_FRAME).contains(&frame) && whole(id) && !sent[usize::from(id)]);
                    let before = tx.dropped();
                    match tx.post(&mut machine, id, length).unwrap() {
                        Sent::Queued => sent[usize::from(id)] = true,
                        Sent::Dropped => assert_eq!(tx.dropped(), before + 1),
                    }
                    tx.publish(&mut machine);
                }
            }
            // A stop's end: every buffer back, then every receive one again.
            8 => {
                let held = rx.reset(&mut machine);
                assert_eq!(named(held), marked(&given), "a buffer was lost");
                assert_eq!(named(tx.reset(&mut machine)), marked(&sent));
                sent = [false; 256];
                (rx_head, tx_head) = (0, 0);
                rx.repost(&mut machine, held);
            }
            _ => {
                if rx.look(&mut machine).is_err() || op & 0x80 != 0 {
                    assert_eq!(named(rx.reset(&mut machine)), marked(&given));
                    assert_eq!(named(tx.reset(&mut machine)), marked(&sent));
                    (given, sent) = ([false; 256], [false; 256]);
                    (rx_head, tx_head) = (0, 0);
                }
            }
        }
        assert_eq!(usize::from(rx.outstanding()), count(&given));
        assert_eq!(usize::from(tx.outstanding()), count(&sent));
    }
});
