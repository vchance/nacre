//! Host tests of the vectored calls (`docs/design-storage-perf.md` section 9)
//! against the fake driver: the list is copied out and admitted whole, a
//! refusal posts nothing, and a batch is durable only after its own flush.

use nacre_blk::{
    answer, entry, features_of, op, Mark, Offer, Service, ACCESS_PLATFORM, BLK_SIZE, EXTENT_BYTES, FLUSH, LOGICAL_4K,
    MAX_EXTENTS, VERSION_1,
};
use proptest::prelude::*;

const WINDOW: usize = 512 << 10;

fn service(blocks: u64) -> Service {
    let features = VERSION_1 | ACCESS_PLATFORM | BLK_SIZE | FLUSH;
    let offer = Offer { features, logical: LOGICAL_4K, writeback: 0 };
    assert!(features_of(Mark::Confined, offer).is_ok());
    let mut svc = Service::start(Mark::Confined, offer, vec![0; blocks as usize * 4096], [0; 20], 8).unwrap();
    let (label, _) = svc.call(op::OPEN, [(WINDOW / 4096) as u64, 0, 0, 0], &mut []);
    assert_eq!(label, answer::OK);
    svc
}

/// A session buffer holding `entries` as the list, and `fill` as each extent's data.
fn buffer(entries: &[(u64, u64, u64)]) -> Vec<u8> {
    let mut buf = vec![0u8; WINDOW];
    for (i, &(o, b, c)) in entries.iter().enumerate() {
        buf[i * EXTENT_BYTES..(i + 1) * EXTENT_BYTES].copy_from_slice(&entry(o, b, c));
        if o as usize + c as usize * 4096 <= WINDOW && o % 4096 == 0 {
            for byte in &mut buf[o as usize..o as usize + c as usize * 4096] {
                *byte = 0x40 + i as u8;
            }
        }
    }
    buf
}

fn stored(svc: &mut Service, block: u64) -> u8 {
    let mut one = vec![0u8; 4096];
    svc.read(block, 1, &mut one).unwrap();
    assert!(one.iter().all(|b| *b == one[0]));
    one[0]
}

#[test]
fn a_batch_lands_and_only_a_flush_makes_it_durable() {
    let mut svc = service(64);
    let mut buf = buffer(&[(4096, 10, 2), (4096 + 8192, 3, 1), (4096 + 12288, 40, 1)]);
    let (label, _) = svc.call(op::WRITEV, [3, 0, 0, 0], &mut buf);
    assert_eq!(label, answer::OK);
    assert_eq!((stored(&mut svc, 10), stored(&mut svc, 11), stored(&mut svc, 3), stored(&mut svc, 40)), (0x40, 0x40, 0x41, 0x42));
    assert!(svc.durable().is_empty(), "a write is not durable before a flush");
    assert_eq!(svc.call(op::FLUSH, [0; 4], &mut []).0, answer::OK);
    let mut durable = svc.durable().to_vec();
    durable.sort();
    assert_eq!(durable, [3, 10, 11, 40]);
}

#[test]
fn a_read_batch_fills_each_extent_and_leaves_the_rest() {
    let mut svc = service(64);
    for (block, byte) in [(5u64, 0x11u8), (9, 0x22)] {
        svc.write(block, 1, &mut vec![byte; 4096], false).unwrap();
    }
    let mut buf = buffer(&[(8192, 9, 1), (4096, 5, 1)]);
    let list = buf[..2 * EXTENT_BYTES].to_vec();
    assert_eq!(svc.call(op::READV, [2, 0, 0, 0], &mut buf).0, answer::OK);
    assert!(buf[8192..8192 + 4096].iter().all(|b| *b == 0x22));
    assert!(buf[4096..8192].iter().all(|b| *b == 0x11));
    assert_eq!(&buf[..list.len()], &list[..], "the list is not touched");
}

#[test]
fn a_refused_list_posts_nothing() {
    let honest = (4096, 20, 1);
    for bad in [
        (4096 + 4096, 64, 1),       // past the device
        (4096 + 4096, 21, 0),       // empty
        (4096 + 4096 + 1, 21, 1),   // unaligned
        (4096, 21, 1),              // data over the first extent's
        (4096 + 4096, 20, 1),       // blocks over the first extent's
        (WINDOW as u64, 21, 1),     // data past the window
        (0, 21, 1),                 // data over the list
        (4096 + 4096, u64::MAX, 2), // overflow
    ] {
        let mut svc = service(64);
        let mut buf = buffer(&[honest, bad]);
        let (label, _) = svc.call(op::WRITEV, [2, 0, 0, 0], &mut buf);
        assert_eq!(label, answer::BAD_LIST, "{bad:?}");
        assert_eq!(stored(&mut svc, 20), 0, "the honest extent was not written ({bad:?})");
        assert_eq!(svc.call(op::FLUSH, [0; 4], &mut []).0, answer::OK);
        assert!(svc.durable().is_empty(), "{bad:?}");
    }
    // Counts the list cannot carry, and a claim longer than the buffer's list.
    for count in [0, MAX_EXTENTS as u64 + 1, u64::MAX] {
        let mut svc = service(64);
        let mut buf = buffer(&[honest]);
        assert_eq!(svc.call(op::WRITEV, [count, 0, 0, 0], &mut buf).0, answer::BAD_LIST);
        assert_eq!(stored(&mut svc, 20), 0);
    }
    // FUA is not offered; a vectored call carries no other word.
    let mut svc = service(64);
    let mut buf = buffer(&[honest]);
    assert_eq!(svc.call(op::WRITEV, [1, 0, 1, 0], &mut buf).0, answer::UNSUPPORTED);
    assert_eq!(svc.call(op::WRITEV, [1, 7, 0, 0], &mut buf).0, answer::BAD_LIST);
    assert_eq!(svc.call(op::READV, [1, 0, 0, 7], &mut buf).0, answer::BAD_LIST);
}

#[test]
fn a_failing_extent_names_its_index_and_the_batch_is_not_an_ok() {
    let mut svc = service(64);
    svc.fail_at(7);
    let mut buf = buffer(&[(4096, 6, 1), (8192, 7, 1), (12288, 8, 1)]);
    let (label, words) = svc.call(op::WRITEV, [3, 0, 0, 0], &mut buf);
    assert_eq!((label, words[0], words[1]), (answer::MEDIUM, 7, 1));
}

#[test]
fn a_read_only_range_and_a_retired_device_refuse_a_batch() {
    let mut svc = service(64);
    svc.call(op::DERIVE, [0, 32, 0, 0], &mut []);
    let mut buf = buffer(&[(4096, 6, 1)]);
    assert_eq!(svc.call(op::WRITEV, [1, 0, 0, 0], &mut buf).0, answer::READ_ONLY);
    assert_eq!(svc.call(op::READV, [1, 0, 0, 0], &mut buf).0, answer::OK);
    // Outside the narrowed range.
    let mut buf = buffer(&[(4096, 40, 1)]);
    assert_eq!(svc.call(op::READV, [1, 0, 0, 0], &mut buf).0, answer::BAD_LIST);
    svc.retire();
    let mut buf = buffer(&[(4096, 6, 1)]);
    assert_eq!(svc.call(op::READV, [1, 0, 0, 0], &mut buf).0, answer::GONE);
}

proptest! {
    /// Whatever the list says, the call either is refused and nothing changes,
    /// or every extent was in range, its data was inside the window past the
    /// list, and no two extents met.
    #[test]
    fn a_hostile_list_never_writes_outside_what_it_may(
        raw in proptest::collection::vec(any::<u8>(), 0..2048),
        count in 0u64..80,
        tame in any::<bool>(),
    ) {
        let mut svc = service(64);
        svc.call(op::DERIVE, [8, 40, 1, 0], &mut []);
        let mut buf = vec![0u8; WINDOW];
        let mut list = raw.clone();
        if tame {
            // Aligned, small numbers: the interesting overlaps.
            for chunk in list.chunks_exact_mut(EXTENT_BYTES) {
                let o = u64::from(chunk[0] % 16) * 4096;
                let b = u64::from(chunk[8] % 60);
                let c = u64::from(chunk[16] % 5);
                chunk[..8].copy_from_slice(&o.to_le_bytes());
                chunk[8..16].copy_from_slice(&b.to_le_bytes());
                chunk[16..24].copy_from_slice(&c.to_le_bytes());
            }
        }
        buf[..list.len()].copy_from_slice(&list);
        for byte in &mut buf[4096..] { *byte = 0xee; }
        let (label, _) = svc.call(op::WRITEV, [count, 0, 0, 0], &mut buf);
        let mut touched = Vec::new();
        for block in 0..64 {
            if stored_or_none(&mut svc, block) != Some(0) { touched.push(block); }
        }
        if label != answer::OK {
            prop_assert!(touched.is_empty(), "refused {label}, touched {touched:?}");
        } else {
            prop_assert!(touched.iter().all(|b| (8..48).contains(b)), "wrote outside the range: {touched:?}");
        }
    }
}

fn stored_or_none(svc: &mut Service, block: u64) -> Option<u8> {
    let mut one = vec![0u8; 4096];
    svc.read(block, 1, &mut one).ok()?;
    Some(one[0])
}

/// Writes `extents` (first block, bytes) through `gather` and `send` into a
/// fake driver: the client's side of a batch, as `DiskDevice::write_many` does it.
fn write_through(svc: &mut Service, extents: &[(u64, usize)]) -> Result<usize, u32> {
    let capacity = WINDOW - 4096;
    let buf = std::cell::RefCell::new(vec![0u8; WINDOW]);
    let mut calls = 0;
    nacre_blk::gather(
        extents,
        1,
        capacity,
        |index, _within, offset, bytes| buf.borrow_mut()[offset..offset + bytes].fill(index as u8 + 1),
        |pack| {
            nacre_blk::send(pack, |rest| {
                calls += 1;
                let mut buf = buf.borrow_mut();
                for (i, entry) in rest.iter().enumerate() {
                    buf[i * EXTENT_BYTES..(i + 1) * EXTENT_BYTES].copy_from_slice(entry);
                }
                let (label, words) = svc.call(op::WRITEV, [rest.len() as u64, 0, 0, 0], &mut buf);
                (label, words[1])
            })
        },
    )?;
    Ok(calls)
}

#[test]
fn gather_splits_what_the_buffer_and_the_list_cannot_hold() {
    // One extent of 300 pages: three calls of at most 127 pages.
    let mut svc = service(600);
    assert_eq!(write_through(&mut svc, &[(10, 300 * 4096)]), Ok(3));
    assert!((10..310).all(|b| stored(&mut svc, b) == 1));
    assert_eq!(stored(&mut svc, 9), 0);
    assert_eq!(stored(&mut svc, 310), 0);
    // 150 one-page extents: the list holds 64.
    let mut svc = service(600);
    let extents: Vec<_> = (0..150u64).map(|i| (i * 2, 4096usize)).collect();
    assert_eq!(write_through(&mut svc, &extents), Ok(3));
    assert!((0..150u64).all(|i| stored(&mut svc, i * 2) == (i as u8 + 1)));
}

#[test]
fn a_budget_stop_is_resumed_from_the_first_extent_not_posted() {
    let mut svc = service(600);
    svc.stop_batches_after(Some(3));
    let extents: Vec<_> = (0..20u64).map(|i| (i * 2, 4096usize)).collect();
    // 20 extents, 3 a call: seven calls, every extent exactly once.
    assert_eq!(write_through(&mut svc, &extents), Ok(7));
    assert!((0..20u64).all(|i| stored(&mut svc, i * 2) == (i as u8 + 1)));
    // A driver that posts one extent a call is given up after the resumes.
    let mut svc = service(600);
    svc.stop_batches_after(Some(1));
    let extents: Vec<_> = (0..40u64).map(|i| (i * 2, 4096usize)).collect();
    assert_eq!(write_through(&mut svc, &extents), Err(answer::TIMEOUT));
}

#[test]
fn only_a_missing_session_looks_like_a_replaced_driver() {
    use nacre_blk::{instance_lost, Ended};
    let mut svc = service(64);
    let mut buf = buffer(&[(4096, 20, 0)]);
    let (label, _) = svc.call(op::WRITEV, [1, 0, 0, 0], &mut buf);
    assert_eq!(label, answer::BAD_LIST);
    assert!(!instance_lost(Ended::Answered(label)));
    assert!(!instance_lost(Ended::Answered(answer::AGAIN)));
    // No session: the driver does not know the caller, as a new instance.
    let features = VERSION_1 | ACCESS_PLATFORM | BLK_SIZE | FLUSH;
    let offer = Offer { features, logical: LOGICAL_4K, writeback: 0 };
    let mut bare = Service::start(Mark::Confined, offer, vec![0; 64 * 4096], [0; 20], 8).unwrap();
    let (label, _) = bare.call(op::WRITEV, [1, 0, 0, 0], &mut buf);
    assert_eq!(label, answer::INVALID);
    assert!(instance_lost(Ended::Answered(label)));
}
