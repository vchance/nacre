//! A hostile virtio-net device against `vnet`'s used-ring checks
//! (docs/design-network.md 4.5, stage N2): the input is a script of posts by
//! the driver and arbitrary writes by the device to its used ring and to the
//! headers in the buffers, with per-buffer limits on how much it may report
//! (TX buffers are posted with different lengths). Nothing may panic, a
//! buffer comes back only while the device holds it, and only once, no
//! drain takes more than its bound, no length past the limit is accepted,
//! and no RX buffer is ever lost: after any batch, even one that breaks a
//! rule, every buffer is the stack's, the device's, or given back by the
//! reset that follows.
//!
//! Run with `cargo +nightly fuzz run vnet_used` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_virtio::net::{
    bits, drain, received, rx_batch, Queue, Received, RxSink, Used, UsedRing, BUFFER, HEADER,
    PER_WAKE,
};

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

/// The stack's side of an RX batch: the headers the device wrote (or none,
/// for a pool that is gone), whether the completion ring has room.
struct Sink<'a> {
    headers: &'a [Option<[u8; HEADER]>],
    room: bool,
    delivered: Vec<u16>,
    republished: Vec<u16>,
    visited: usize,
}

impl RxSink for Sink<'_> {
    fn header(&mut self, id: u16) -> Option<[u8; HEADER]> {
        self.visited += 1;
        self.headers[usize::from(id)]
    }

    fn frame(&mut self, used: Used, length: usize) -> bool {
        assert!(length + HEADER <= BUFFER && length + HEADER == used.len as usize);
        if self.room {
            self.delivered.push(used.id);
        }
        self.room
    }

    fn runt(&mut self) {}

    fn republish(&mut self, id: u16, _at: u16, _idx: u16) {
        self.republished.push(id);
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&shape, mut script)) = data.split_first() else { return };
    let size = 1u16 << (shape % 9);
    let Some(mut queue) = Queue::new(size) else { return };
    let mut ring = Ring { idx: 0, entries: vec![(0, 0); usize::from(size)] };
    // What the driver believes the device holds, kept apart from `Queue`.
    let mut held = vec![false; usize::from(size)];
    // Per-buffer limits on what the device may report, and the headers it
    // wrote into the buffers.
    let mut limits = vec![BUFFER as u32; usize::from(size)];
    let mut headers = vec![Some([0u8; HEADER]); usize::from(size)];
    let mut requeue = [0u64; 4];
    while let Some((&op, rest)) = script.split_first() {
        script = rest;
        match op % 7 {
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
            // The driver's limit for a buffer changes (a TX post of another
            // length), or the device writes a header into a buffer.
            3 => {
                let Some((bytes, rest)) = script.split_at_checked(HEADER + 5) else { return };
                script = rest;
                let id = usize::from(bytes[0]) % usize::from(size);
                limits[id] = u32::from_le_bytes(bytes[1..5].try_into().unwrap());
                headers[id] = (bytes[5] & 0x80 == 0).then(|| bytes[5..5 + HEADER].try_into().unwrap());
            }
            // The driver wakes and drains with the per-buffer limits.
            4 => {
                let before = queue.outstanding();
                let mut taken = 0;
                let limit = limits.clone();
                let result = drain(&mut queue, &ring, PER_WAKE, |id| limit[usize::from(id)], |used| {
                    let slot = &mut held[usize::from(used.id)];
                    assert!(*slot, "a buffer the device did not hold came back");
                    *slot = false;
                    assert!(used.len <= limit[usize::from(used.id)], "a length past the limit");
                    taken += 1;
                });
                assert!(taken <= PER_WAKE);
                assert_eq!(usize::from(before - queue.outstanding()), taken);
                if let Ok((count, _)) = result {
                    assert_eq!(count, taken);
                }
                if result.is_err() {
                    reset(&mut queue, &mut ring, &mut held, &mut requeue);
                }
            }
            // The driver wakes for RX, with the headers the device wrote and
            // a completion ring that may be full.
            _ => {
                let room = op & 0x80 == 0;
                let mut sink = Sink { headers: &headers, room, delivered: vec![], republished: vec![], visited: 0 };
                let result = rx_batch(&mut queue, &ring, &mut requeue, &mut sink);
                assert!(sink.visited <= PER_WAKE);
                for &id in &sink.delivered {
                    assert!(held[usize::from(id)], "delivered a buffer the device did not hold");
                    held[usize::from(id)] = false;
                }
                if !room {
                    assert!(sink.delivered.is_empty());
                }
                match result {
                    Ok(_) => assert_eq!(requeue, [0; 4], "nothing is requeued without a violation"),
                    Err(_) => {
                        // The reset gives back everything but what the stack
                        // has: no buffer is lost.
                        let back: Vec<u16> = bits(queue.reset_with(requeue)).collect();
                        let want: Vec<u16> = (0..size).filter(|&id| held[usize::from(id)]).collect();
                        assert_eq!(back, want, "a buffer was lost in the batch");
                        queue = Queue::new(size).unwrap();
                        held.iter_mut().for_each(|h| *h = false);
                        requeue = [0; 4];
                        ring = Ring { idx: 0, entries: vec![(0, 0); usize::from(size)] };
                    }
                }
                // Whatever the header says, a frame is never past the buffer.
                if let Some(header) = headers[0] {
                    if let Ok(Received::Frame(n)) = received(BUFFER as u32, &header) {
                        assert!(n + HEADER <= BUFFER);
                    }
                }
            }
        }
        assert_eq!(usize::from(queue.outstanding()), held.iter().filter(|&&h| h).count());
    }
});

/// The driver resets the device: everything is its own again, and the rings
/// start over.
fn reset(queue: &mut Queue, ring: &mut Ring, held: &mut [bool], requeue: &mut [u64; 4]) {
    queue.reset_with(*requeue);
    *requeue = [0; 4];
    held.iter_mut().for_each(|h| *h = false);
    *ring = Ring { idx: 0, entries: vec![(0, 0); ring.entries.len()] };
}
