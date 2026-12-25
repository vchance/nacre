extern crate std;

use std::vec;
use std::vec::Vec;

use super::*;
use crate::device::Chip;
use crate::fake::{Fake, Seen};

const POOL: u64 = 0x3_0000_0000;
const POOL_LEN: usize = 256 * 2048;

struct Sink {
    room: bool,
    frames: Vec<(u16, usize)>,
}

impl Sink {
    fn new() -> Self {
        Sink { room: true, frames: Vec::new() }
    }
}

impl RxSink for Sink {
    fn frame(&mut self, id: u16, length: usize) -> bool {
        if self.room {
            self.frames.push((id, length));
        }
        self.room
    }
}

/// A ring with buffers `ids` given, in that order, and published.
fn rx(ids: &[u16]) -> (Fake, Rx) {
    let mut fake = Fake::new(Chip::I210);
    let mut rx = Rx::new(POOL);
    for &id in ids {
        rx.post(&mut fake, id).unwrap();
    }
    rx.publish(&mut fake);
    (fake, rx)
}

fn tx() -> (Fake, Tx) {
    (Fake::new(Chip::I210), Tx::new(POOL))
}

#[test]
fn a_receive_descriptor_points_past_the_header_and_is_told_in_one_notice() {
    let (fake, rx) = rx(&[7, 0, 255]);
    for (slot, id) in [(0, 7u64), (1, 0), (2, 255)] {
        let address = POOL + id * 2048 + 12;
        assert_eq!(fake.word(Ring::Rx, slot, 0), address as u32);
        assert_eq!(fake.word(Ring::Rx, slot, 1), (address >> 32) as u32);
        // No header buffer, and the done bit clear.
        assert_eq!((fake.word(Ring::Rx, slot, 2), fake.word(Ring::Rx, slot, 3)), (0, 0));
    }
    let notices: Vec<_> = fake.seen.iter().filter(|s| matches!(s, Seen::Notify(..))).collect();
    assert_eq!(notices, [&Seen::Notify(regs::RDT0, 3)]);
    assert!(matches!(fake.seen.last(), Some(Seen::Notify(..))), "after the descriptors");
    assert_eq!(rx.outstanding(), 3);
}

#[test]
fn frames_come_back_in_ring_order_with_their_buffers() {
    let (mut fake, mut rx) = rx(&[9, 4, 200]);
    let mut sink = Sink::new();
    assert_eq!(rx.wake(&mut fake, &mut sink), Ok(Woke { taken: 0, more: false }));
    // The device completes the second first: it waits for the first.
    fake.complete_rx(1, 60);
    assert_eq!(rx.wake(&mut fake, &mut sink).unwrap().taken, 0);
    fake.complete_rx(0, 1514);
    assert_eq!(rx.wake(&mut fake, &mut sink).unwrap().taken, 2);
    assert_eq!(sink.frames, [(9, 1514), (4, 60)]);
    assert!(!rx.holds(9) && !rx.holds(4) && rx.holds(200));
}

#[test]
fn the_done_bit_is_read_first_and_each_word_once() {
    let (mut fake, mut rx) = rx(&[1]);
    fake.complete_rx(0, 100);
    fake.seen.clear();
    rx.wake(&mut fake, &mut Sink::new()).unwrap();
    assert_eq!(fake.seen, [Seen::Load(Ring::Rx, 8), Seen::Load(Ring::Rx, 12)]);
    let (mut fake, mut tx) = tx();
    tx.post(&mut fake, 0, 72).unwrap();
    fake.complete_tx(0);
    fake.seen.clear();
    tx.reap(&mut fake, |_| {});
    assert_eq!(fake.seen, [Seen::Load(Ring::Tx, 12)]);
}

#[test]
fn a_descriptor_the_device_does_not_hold_is_not_read() {
    let (mut fake, mut rx) = rx(&[1]);
    // Done bits on every other slot, before anything was given there.
    for slot in 1..RING {
        fake.complete_rx(slot, 100);
    }
    let mut sink = Sink::new();
    assert_eq!(rx.wake(&mut fake, &mut sink).unwrap().taken, 0);
    fake.complete_rx(0, 100);
    assert_eq!(rx.wake(&mut fake, &mut sink).unwrap().taken, 1);
    // Done twice: the buffer is no longer given, and nothing happens.
    fake.complete_rx(0, 100);
    assert_eq!(rx.wake(&mut fake, &mut sink).unwrap().taken, 0);
    assert_eq!(sink.frames, [(1, 100)]);
    // Given again, the slot's stale done bit is written over.
    rx.post(&mut fake, 1).unwrap();
    assert_eq!(rx.wake(&mut fake, &mut sink).unwrap().taken, 0);
}

#[test]
fn what_is_dropped_is_counted_and_goes_back() {
    let (mut fake, mut rx) = rx(&[0, 1, 2, 3, 4, 5]);
    fake.complete_rx(0, 0);
    fake.complete_rx(1, 13);
    fake.complete_rx(2, 1515);
    fake.complete_rx(3, 1522);
    fake.complete_rx(4, 100);
    fake.put(Ring::Rx, 4, 2, 0b11 | 1 << 31);
    // Checksum errors (IPE, L4E) are the stack's to find; the VLAN tag in the
    // high half of the length word is not part of the length.
    fake.complete_rx(5, 0xffff_0000 | 14);
    fake.put(Ring::Rx, 5, 2, 0b11 | 1 << 30 | 1 << 29);
    let mut sink = Sink::new();
    assert_eq!(rx.wake(&mut fake, &mut sink).unwrap().taken, 6);
    assert_eq!(sink.frames, [(5, 14)]);
    assert_eq!(rx.counts(), Counts { runt: 2, oversize: 2, errored: 1 });
    assert_eq!(rx.outstanding(), 5);
    assert_eq!(fake.regs[&regs::RDT0], 11);
    for (slot, id) in [(6, 0u64), (7, 1), (8, 2), (9, 3), (10, 4)] {
        assert_eq!(fake.word(Ring::Rx, slot, 0), (POOL + id * 2048 + 12) as u32);
    }
}

#[test]
fn a_frame_the_stack_has_no_room_for_goes_back() {
    let (mut fake, mut rx) = rx(&[3]);
    fake.complete_rx(0, 100);
    let mut sink = Sink { room: false, frames: Vec::new() };
    assert_eq!(rx.wake(&mut fake, &mut sink).unwrap().taken, 1);
    assert!(rx.holds(3));
    assert_eq!(fake.regs[&regs::RDT0], 2);
}

#[test]
fn a_broken_rule_stops_at_that_descriptor_and_loses_no_buffer() {
    for (status, length, want) in [
        (0b01, 100, Violation::Fragment),
        (0b11, 1523, Violation::Length),
        (0b11, 2048, Violation::Length),
        (0b11, 0xffff, Violation::Length),
        (0b11 | 1 << 31, 1523, Violation::Length),
    ] {
        let (mut fake, mut rx) = rx(&[10, 11, 12]);
        fake.complete_rx(0, 64);
        fake.complete_rx(1, length);
        fake.put(Ring::Rx, 1, 2, status);
        fake.complete_rx(2, 64);
        let mut sink = Sink::new();
        assert_eq!(rx.wake(&mut fake, &mut sink), Err(want), "{status:#x} {length}");
        assert_eq!(sink.frames, [(10, 64)]);
        assert!(!rx.holds(10) && rx.holds(11) && rx.holds(12));
        let held = rx.reset(&mut fake);
        assert_eq!(bits(held).collect::<Vec<_>>(), [11, 12]);
        assert_eq!(rx.outstanding(), 0);
        assert!(fake.rings[0].iter().all(|&w| w == 0), "no stale done bit");
        rx.repost(&mut fake, held);
        assert_eq!(rx.outstanding(), 2);
        assert_eq!(fake.regs[&regs::RDT0], 2);
    }
}

#[test]
fn a_wake_is_bounded() {
    let ids: Vec<u16> = (0..256).collect();
    let (mut fake, mut rx) = rx(&ids);
    for slot in 0..256 {
        fake.complete_rx(slot, 60);
    }
    let mut sink = Sink::new();
    assert_eq!(rx.wake(&mut fake, &mut sink), Ok(Woke { taken: PER_WAKE, more: true }));
    assert_eq!(sink.frames.len(), PER_WAKE);
}

#[test]
fn the_ring_wraps_and_never_fills() {
    let ids: Vec<u16> = (0..256).collect();
    let (mut fake, mut rx) = rx(&ids);
    let mut slot = 0;
    let mut sink = Sink::new();
    for round in 0..3 * RING {
        fake.complete_rx(slot, 60);
        rx.wake(&mut fake, &mut sink).unwrap();
        let (id, _) = sink.frames[round];
        assert_eq!(usize::from(id), round % 256);
        rx.post(&mut fake, id).unwrap();
        rx.publish(&mut fake);
        slot = (slot + 1) % RING;
        assert_eq!(rx.outstanding(), 256);
        assert_eq!(fake.regs[&regs::RDT0] as usize, (slot + 256) % RING);
    }
}

#[test]
fn a_skipped_head_stops_the_device_at_the_second_look() {
    let (mut fake, mut rx) = rx(&[0, 1, 2]);
    assert_eq!(rx.look(&mut fake), Ok(()));
    fake.complete_rx(2, 60);
    assert_eq!(rx.look(&mut fake), Ok(()));
    assert_eq!(rx.look(&mut fake), Err(Violation::Skipped));
    // A head that was only late.
    let (mut fake, mut rx) = self::rx(&[0, 1]);
    fake.complete_rx(1, 60);
    assert_eq!(rx.look(&mut fake), Ok(()));
    fake.complete_rx(0, 60);
    assert_eq!(rx.look(&mut fake), Ok(()));
    rx.wake(&mut fake, &mut Sink::new()).unwrap();
    assert_eq!(rx.look(&mut fake), Ok(()));
    // Another head each time: the device is working.
    let (mut fake, mut rx) = self::rx(&[0, 1, 2, 3]);
    fake.complete_rx(1, 60);
    assert_eq!(rx.look(&mut fake), Ok(()));
    fake.complete_rx(0, 60);
    rx.wake(&mut fake, &mut Sink::new()).unwrap();
    fake.complete_rx(3, 60);
    assert_eq!(rx.look(&mut fake), Ok(()));
}

#[test]
fn receive_posts_are_checked() {
    let (mut fake, mut rx) = rx(&[2]);
    assert_eq!(rx.check(POOL_LEN, 0, 2048), Ok(0));
    assert_eq!(rx.check(POOL_LEN, 255 * 2048, 2048), Ok(255));
    for (offset, length, want) in [
        (1, 2048, Misuse::Offset),
        (256 * 2048, 2048, Misuse::Offset),
        (u64::MAX - 2047, 2048, Misuse::Offset),
        (0, 2047, Misuse::Length),
        (0, 2049, Misuse::Length),
        (2 * 2048, 2048, Misuse::Held),
    ] {
        assert_eq!(rx.check(POOL_LEN, offset, length), Err(want), "{offset} {length}");
    }
    assert_eq!(rx.check(4096, 4096, 2048), Err(Misuse::Offset), "past a smaller pool");
    assert_eq!(rx.post(&mut fake, 2), Err(Misuse::Held));
    assert_eq!(rx.post(&mut fake, 256), Err(Misuse::Offset));
    assert_eq!(rx.outstanding(), 1);
}

#[test]
fn a_transmit_descriptor_sends_from_behind_the_header() {
    let (mut fake, mut tx) = tx();
    assert_eq!(tx.post(&mut fake, 5, 12 + 1514), Ok(Sent::Queued));
    tx.publish(&mut fake);
    let address = POOL + 5 * 2048 + 12;
    assert_eq!(fake.word(Ring::Tx, 0, 0), address as u32);
    assert_eq!(fake.word(Ring::Tx, 0, 1), (address >> 32) as u32);
    // DTALEN 1514, DTYP 0011b, DCMD: EOP, IFCS, RS, DEXT.
    assert_eq!(fake.word(Ring::Tx, 0, 2), 1514 | 0x3 << 20 | 0x2b << 24);
    // PAYLEN, and the done bit clear.
    assert_eq!(fake.word(Ring::Tx, 0, 3), 1514 << 14);
    assert_eq!(fake.regs[&regs::TDT0], 1);
}

#[test]
fn transmit_completes_in_order_and_each_buffer_once() {
    let (mut fake, mut tx) = tx();
    for id in [3, 1, 2] {
        tx.post(&mut fake, id, 72).unwrap();
    }
    let mut done = Vec::new();
    fake.complete_tx(2);
    fake.complete_tx(1);
    assert_eq!(tx.reap(&mut fake, |id| done.push(id)).taken, 0, "the head is not done");
    fake.complete_tx(0);
    assert_eq!(tx.reap(&mut fake, |id| done.push(id)).taken, 3);
    fake.complete_tx(0);
    fake.complete_tx(3);
    assert_eq!(tx.reap(&mut fake, |id| done.push(id)).taken, 0);
    assert_eq!(done, [3, 1, 2]);
    assert_eq!(tx.outstanding(), 0);
}

#[test]
fn transmit_posts_are_checked_and_short_frames_dropped() {
    let (mut fake, mut tx) = tx();
    assert_eq!(tx.check(POOL_LEN, 2048, 12 + 14), Ok(1));
    for (offset, length, want) in [
        (0, 12 + 13, Misuse::Length),
        (0, 12, Misuse::Length),
        (0, 0, Misuse::Length),
        (0, 12 + 1515, Misuse::Length),
        (3, 72, Misuse::Offset),
        (256 * 2048, 72, Misuse::Offset),
    ] {
        assert_eq!(tx.check(POOL_LEN, offset, length), Err(want), "{offset} {length}");
    }
    for frame in 14..17 {
        assert_eq!(tx.post(&mut fake, 0, 12 + frame), Ok(Sent::Dropped));
    }
    assert!(fake.seen.is_empty() && tx.outstanding() == 0);
    assert_eq!(tx.dropped(), 3);
    assert_eq!(tx.post(&mut fake, 0, 12 + 17), Ok(Sent::Queued));
    assert_eq!(tx.check(POOL_LEN, 0, 72), Err(Misuse::Held));
    assert_eq!(tx.post(&mut fake, 0, 72), Err(Misuse::Held));
    assert_eq!(tx.post(&mut fake, 0, 12 + 14), Err(Misuse::Held));
    assert_eq!(tx.post(&mut fake, 256, 72), Err(Misuse::Offset));
    assert_eq!(tx.post(&mut fake, 256, 12 + 14), Err(Misuse::Offset));
    assert_eq!(tx.post(&mut fake, 1, 12 + 1515), Err(Misuse::Length));
    assert_eq!(tx.dropped(), 3, "only what was dropped");
    let held = tx.reset(&mut fake);
    assert_eq!(bits(held).collect::<Vec<_>>(), [0]);
    assert!(fake.rings[1].iter().all(|&w| w == 0));
}

#[test]
fn a_look_reads_behind_the_head_and_then_the_head_across_the_wrap() {
    let (mut fake, mut rx) = rx(&[]);
    let mut sink = Sink::new();
    // Bring the head to the last slot.
    for slot in 0..RING - 1 {
        rx.post(&mut fake, 0).unwrap();
        fake.complete_rx(slot, 60);
        rx.wake(&mut fake, &mut sink).unwrap();
    }
    for id in 0..3 {
        rx.post(&mut fake, id).unwrap();
    }
    fake.complete_rx(1, 60);
    fake.seen.clear();
    assert_eq!(rx.look(&mut fake), Ok(()));
    let last = (RING - 1) * DESCRIPTOR + 8;
    let slots = [0, DESCRIPTOR].map(|at| Seen::Load(Ring::Rx, at + 8));
    assert_eq!(fake.seen, [slots[0], slots[1], Seen::Load(Ring::Rx, last)], "the head last");
    assert_eq!(rx.look(&mut fake), Err(Violation::Skipped));
}

#[test]
fn a_reap_is_bounded() {
    let (mut fake, mut tx) = tx();
    for id in 0..256 {
        tx.post(&mut fake, id, 72).unwrap();
        fake.complete_tx(usize::from(id));
    }
    let mut count = 0;
    assert_eq!(tx.reap(&mut fake, |_| count += 1), Woke { taken: PER_WAKE, more: true });
    assert_eq!(count, PER_WAKE);
}

#[test]
fn a_reset_forgets_what_was_told_and_seen() {
    let (mut fake, mut rx) = rx(&[0, 1, 2]);
    fake.complete_rx(2, 60);
    assert_eq!(rx.look(&mut fake), Ok(()));
    let held = rx.reset(&mut fake);
    fake.seen.clear();
    rx.repost(&mut fake, held);
    // The same tail as before the reset is told again.
    assert!(matches!(fake.seen.last(), Some(Seen::Notify(regs::RDT0, 3))));
    fake.complete_rx(2, 60);
    assert_eq!(rx.look(&mut fake), Ok(()), "a first sight again");
    let (mut fake, mut tx) = self::tx();
    tx.post(&mut fake, 0, 72).unwrap();
    tx.publish(&mut fake);
    tx.reset(&mut fake);
    tx.post(&mut fake, 0, 72).unwrap();
    fake.seen.clear();
    tx.publish(&mut fake);
    assert_eq!(fake.seen, [Seen::Notify(regs::TDT0, 1)]);
}

/// A device that writes anything anywhere in both rings, against a driver that
/// posts whatever it may: nothing panics, and a buffer comes back only while
/// given, once, and never is lost.
#[test]
fn hostile_writes_never_lose_or_double_a_buffer() {
    struct Check<'a> {
        held: &'a mut [bool],
    }
    impl RxSink for Check<'_> {
        fn frame(&mut self, id: u16, length: usize) -> bool {
            assert!((14..=1514).contains(&length));
            assert!(self.held[usize::from(id)], "a buffer that was not given");
            self.held[usize::from(id)] = false;
            true
        }
    }
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = move |below: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % below
    };
    let mut fake = Fake::new(Chip::I82576);
    let (mut rx, mut tx) = (Rx::new(POOL), Tx::new(POOL));
    let (mut given, mut sent) = (vec![false; 256], vec![false; 256]);
    let (mut frames, mut resets) = (0u32, 0u32);
    for _ in 0..200_000 {
        let id = random(256) as u16;
        match random(8) {
            0 | 1 => {
                assert_eq!(rx.post(&mut fake, id).is_ok(), !given[usize::from(id)]);
                given[usize::from(id)] = true;
                assert_eq!(tx.post(&mut fake, id, 72).is_ok(), !sent[usize::from(id)]);
                sent[usize::from(id)] = true;
            }
            2..=4 => {
                // Mostly near the head, and mostly a plausible write-back.
                let ring = if random(2) == 0 { Ring::Rx } else { Ring::Tx };
                let head = if ring == Ring::Rx { rx.owned.head } else { tx.owned.head };
                let slot = (usize::from(head) + random(4) as usize) % RING;
                if random(64) == 0 {
                    fake.put(ring, random(RING as u64) as usize, random(4) as usize, random(1 << 32) as u32);
                } else if ring == Ring::Rx {
                    fake.complete_rx(slot, random(1600) as u32);
                } else {
                    fake.complete_tx(slot);
                }
            }
            5 => {
                let before = rx.outstanding();
                let had = given.iter().filter(|&&g| g).count();
                let result = rx.wake(&mut fake, &mut Check { held: &mut given });
                frames += (had - given.iter().filter(|&&g| g).count()) as u32;
                assert!(rx.outstanding() <= before);
                if result.is_err() || rx.look(&mut fake).is_err() {
                    resets += 1;
                    let held = rx.reset(&mut fake);
                    let want: Vec<u16> = (0..256).filter(|&i| given[usize::from(i)]).collect();
                    assert_eq!(bits(held).collect::<Vec<_>>(), want, "a buffer was lost");
                    rx.repost(&mut fake, held);
                }
            }
            _ => {
                let mut taken = 0;
                tx.reap(&mut fake, |id| {
                    assert!(sent[usize::from(id)], "a buffer that was not given");
                    sent[usize::from(id)] = false;
                    taken += 1;
                });
                assert!(taken <= PER_WAKE);
            }
        }
        for i in 0..256u16 {
            assert_eq!(rx.holds(i), given[usize::from(i)]);
            assert_eq!(tx.holds(i), sent[usize::from(i)]);
        }
    }
    assert!(frames > 1000 && resets > 10, "{frames} frames, {resets} resets");
}
