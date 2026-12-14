//! Damaged and random images: the loader never panics and never accepts what
//! it must not.

mod common;
#[path = "common/invariants.rs"]
mod invariants;

use common::*;
use invariants::check;
use loader::PAGE;
use proptest::prelude::*;

fn address() -> impl Strategy<Value = u64> {
    prop_oneof![
        (0..8u64).prop_map(|p| BASE + p * PAGE),
        (0..8 * PAGE).prop_map(|a| BASE + a),
        Just(loader::Limits::NACRE.user_end - PAGE),
        any::<u64>(),
    ]
}

fn size() -> impl Strategy<Value = u64> {
    prop_oneof![0..64u64, 0..3 * PAGE, any::<u64>()]
}

fn segment() -> impl Strategy<Value = Seg> {
    (
        0..8u32,
        address(),
        size(),
        size(),
        0..48u64,
        prop_oneof![Just(0u64), Just(1), Just(16), any::<u64>()],
    )
        .prop_map(
            |(flags, address, file_size, memory_size, offset, align)| Seg {
                offset,
                align,
                ..seg(flags, address, file_size, memory_size)
            },
        )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    #[test]
    fn arbitrary_bytes(bytes in prop::collection::vec(any::<u8>(), 0..400)) {
        check(&bytes);
    }

    #[test]
    fn arbitrary_segments(
        segments in prop::collection::vec(segment(), 1..5),
        entry in address(),
        tail in prop::collection::vec(any::<u8>(), 0..128),
    ) {
        check(&image(entry, &segments, &tail));
    }

    #[test]
    fn a_damaged_image(changes in prop::collection::vec((0..190usize, any::<u8>()), 1..6)) {
        let segments = [
            seg(R | X, BASE, 8, 20),
            Seg { offset: 8, ..seg(R | W, BASE + PAGE, 8, 8) },
        ];
        let mut bytes = image(BASE + 4, &segments, b"nacre!!!nacre!!!");
        for (at, byte) in changes {
            if let Some(b) = bytes.get_mut(at) {
                *b = byte;
            }
        }
        check(&bytes);
    }
}
