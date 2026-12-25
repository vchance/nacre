//! Feeds the vectored admit of the block service (`READV`/`WRITEV`,
//! `docs/design-storage-perf.md` section 9) hostile lists: overlong counts,
//! overflowing blocks and offsets, overlaps, empty extents, unaligned data,
//! extents outside the range or the window, and the words of the call itself.
//!
//! Nothing may panic. A list that is admitted must hold: at most 64 extents,
//! each non-empty, its data on a page boundary past the list page and inside
//! the window, its blocks inside the range, no two extents sharing a byte of
//! the buffer, and for a write no two sharing a block of the device. The same
//! list through the fake driver must change nothing outside the range, and
//! nothing at all when it is refused.
//!
//! Run with `cargo +nightly fuzz run blk_vector` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_blk::{
    admit, answer, features_of, op, plan, Action, Limits, Mark, Offer, Service, ACCESS_PLATFORM, BLK_SIZE, EXTENT_BYTES,
    FLUSH, LIST_BYTES, MAX_EXTENTS, VERSION_1,
};

fn word(data: &[u8], at: usize) -> u64 {
    let mut w = [0u8; 8];
    for (i, b) in w.iter_mut().enumerate() {
        *b = data.get(at + i).copied().unwrap_or(0);
    }
    u64::from_le_bytes(w)
}

fn meet(a: u64, a_len: u64, b: u64, b_len: u64) -> bool {
    a < b + b_len && b < a + a_len
}

fuzz_target!(|data: &[u8]| {
    // Head: the session and the call; the rest is the list.
    let knobs = data.first().copied().unwrap_or(0);
    let logical = if knobs & 1 == 0 { 512 } else { 4096 };
    let write = knobs & 2 != 0;
    let limits = Limits {
        logical,
        blocks: 1 + word(data, 1) % 5000,
        window: (1 + word(data, 9) % 130) * 4096,
        max_transfer: nacre_blk::MAX_TRANSFER,
        writes_refused: knobs & 4 != 0,
        flush: true,
        open: knobs & 8 == 0,
        gone: knobs & 16 != 0,
        range_start: word(data, 17) % 64,
        range_blocks: word(data, 25) % 5000,
        range_write: knobs & 32 == 0,
    };
    // Counts straddling the limit, and the arbitrary.
    let count = match knobs >> 6 {
        0 => word(data, 33) % (MAX_EXTENTS as u64 + 3),
        1 => word(data, 33),
        _ => 1 + word(data, 33) % 8,
    };
    let list = data.get(41..).unwrap_or(&[]);

    // The call's own words are admitted or refused without panicking.
    let words = [count, word(data, 49) % 3, word(data, 57) % 3, word(data, 65) % 3];
    let _ = admit(&limits, if write { op::WRITEV } else { op::READV }, words);

    let result = plan(&limits, write, count, list);
    if let Ok(p) = &result {
        assert!(p.len >= 1 && p.len <= MAX_EXTENTS && p.len as u64 == count);
        assert!(!limits.gone && limits.open);
        assert!(!write || (!limits.writes_refused && limits.range_write));
        for (i, e) in p.list().iter().enumerate() {
            assert!(e.count != 0 && e.bytes != 0);
            assert_eq!(u64::from(e.bytes), e.count * u64::from(logical));
            assert!(e.offset % 4096 == 0 && e.offset >= LIST_BYTES);
            assert!(e.offset + u64::from(e.bytes) <= limits.window);
            assert!(e.block >= limits.range_start && e.block + e.count <= limits.range_start + limits.range_blocks);
            for f in &p.list()[..i] {
                assert!(!meet(e.offset, u64::from(e.bytes), f.offset, u64::from(f.bytes)));
                assert!(!write || !meet(e.block, e.count, f.block, f.count));
            }
        }
    }

    // The fake driver on the same bytes.
    let offer = Offer { features: VERSION_1 | ACCESS_PLATFORM | BLK_SIZE | FLUSH, logical: 4096, writeback: 0 };
    assert!(features_of(Mark::Confined, offer).is_ok());
    let blocks = 48u64;
    let mut svc = Service::start(Mark::Confined, offer, vec![0; blocks as usize * 4096], [0; 20], 8).unwrap();
    let pages = 1 + word(data, 73) % 130;
    assert_eq!(svc.call(op::OPEN, [pages, 0, 0, 0], &mut []).0, answer::OK);
    // A range of 16..32 for writes, made by the client's own `DERIVE`.
    assert_eq!(svc.call(op::DERIVE, [16, 16, 1, 0], &mut []).0, answer::OK);
    let mut buf = vec![0xeeu8; pages as usize * 4096];
    let n = list.len().min(buf.len()).min(LIST_BYTES as usize);
    buf[..n].copy_from_slice(&list[..n]);
    let mut buffer = buf.clone();
    let (label, _) = svc.call(if write { op::WRITEV } else { op::READV }, [count, 0, 0, 0], &mut buffer);
    let mut after = vec![0u8; 4096];
    for block in 0..blocks {
        svc.read(block, 1, &mut after).unwrap();
        let moved = after.iter().any(|b| *b != 0);
        if write && label != answer::OK {
            assert!(!moved, "a refused or failed write changed block {block}");
        }
        if moved {
            assert!(write && (16..32).contains(&block), "block {block} changed outside the range");
        }
    }
    if !write {
        assert!(label != answer::OK || buffer[..LIST_BYTES as usize] == buf[..LIST_BYTES as usize]);
    }
    let _ = EXTENT_BYTES;
    let _ = Action::Info;
});
