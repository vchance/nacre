//! A hostile virtio-net device against `vnet`'s used-ring checks
//! (docs/design-network.md 4.5, stage N2): the input is a script of posts by
//! the driver and arbitrary writes by the device to its used ring. Nothing
//! may panic, a buffer comes back only while the device holds it, and only
//! once, no drain takes more than its bound, and no length past the buffer
//! is ever accepted.
//!
//! Run with `cargo +nightly fuzz run vnet_used` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_virtio::net::{drain, received, Queue, Received, UsedRing, BUFFER, HEADER, PER_WAKE};

/// The device's used ring: an index and entries it may set to anything.
struct Ring {
    idx: u16,
    entries: Vec<(u32, u32)>,
}

impl UsedRing for Ring {
    fn idx(&self) -> u16 {
        self.idx
    }

    fn entry(&self, slot: u16) -> (u32, u32) {
        self.entries[usize::from(slot)]
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&shape, mut script)) = data.split_first() else { return };
    let size = 1u16 << (shape % 9);
    let Some(mut queue) = Queue::new(size) else { return };
    let mut ring = Ring { idx: 0, entries: vec![(0, 0); usize::from(size)] };
    // What the driver believes the device holds, kept apart from `Queue`.
    let mut held = vec![false; usize::from(size)];
    while let Some((&op, rest)) = script.split_first() {
        script = rest;
        match op % 4 {
            // The driver gives a buffer.
            0 => {
                let Some((&id, rest)) = script.split_first() else { return };
                script = rest;
                let id = u16::from(id) % size;
                let given = queue.give(id);
                assert_eq!(given.is_ok(), !held[usize::from(id)]);
                held[usize::from(id)] = true;
            }
            // The device writes an entry.
            1 => {
                let Some((bytes, rest)) = script.split_at_checked(9) else { return };
                script = rest;
                let slot = usize::from(bytes[0]) % usize::from(size);
                let id = u32::from_le_bytes(bytes[1..5].try_into().unwrap());
                let len = u32::from_le_bytes(bytes[5..9].try_into().unwrap());
                ring.entries[slot] = (id, len);
            }
            // The device moves its index.
            2 => {
                let Some((bytes, rest)) = script.split_at_checked(2) else { return };
                script = rest;
                ring.idx = u16::from_le_bytes([bytes[0], bytes[1]]);
            }
            // The driver wakes and drains, then checks each RX buffer.
            _ => {
                let before = queue.outstanding();
                let mut taken = 0;
                let result = drain(&mut queue, &ring, PER_WAKE, |_| BUFFER as u32, |used| {
                    let slot = &mut held[usize::from(used.id)];
                    assert!(*slot, "a buffer the device did not hold came back");
                    *slot = false;
                    assert!(used.len as usize <= BUFFER);
                    let header = [0u8; HEADER];
                    if let Ok(Received::Frame(n)) = received(used.len, &header) {
                        assert!(n + HEADER <= BUFFER);
                    }
                    taken += 1;
                });
                assert!(taken <= PER_WAKE);
                assert_eq!(usize::from(before - queue.outstanding()), taken);
                if let Ok((count, _)) = result {
                    assert_eq!(count, taken);
                }
                if result.is_err() {
                    // The driver resets the device: everything is its own again.
                    queue.reset();
                    held.iter_mut().for_each(|h| *h = false);
                    ring = Ring { idx: 0, entries: vec![(0, 0); usize::from(size)] };
                }
            }
        }
        assert_eq!(usize::from(queue.outstanding()), held.iter().filter(|&&h| h).count());
    }
});
