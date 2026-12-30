use loader::Limits;
use loader::place::{place, placeable};

const GIB: u64 = 1 << 30;

#[test]
fn what_can_be_placed_is_placed_whatever_the_random_words_are() {
    let limits = Limits::NACRE;
    let base = limits.user_base;
    let spans = [
        ((base, base + 4096), true),
        ((base, base + 63 * GIB), true),
        // Two small segments far apart: it could not be moved, and must not
        // be loaded where it was linked for that.
        ((base, base + 70 * GIB), false),
        // Linked so high that some slides would be negative.
        ((base + 100 * GIB, base + 101 * GIB), false),
    ];
    for (span, wanted) in spans {
        assert_eq!(placeable(&limits, span, 64), wanted, "{span:x?}");
        if wanted {
            for word in [0, 1 << 63, u64::MAX] {
                assert!(place([word; 4], &limits, span, 64).is_some());
            }
        }
    }
}
