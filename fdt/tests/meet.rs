//! `ranges_meet`: what a device's registers may not share with RAM.
use fdt::ranges_meet;

#[test]
fn ranges_that_share_a_byte_meet() {
    assert!(ranges_meet(0x1000, 0x1000, 0x1fff, 1));
    assert!(ranges_meet(0x1000, 0x1000, 0x800, 0x1000));
    assert!(ranges_meet(0x1000, 0x10, 0x1000, 0x10));
}

#[test]
fn ranges_that_only_touch_do_not() {
    assert!(!ranges_meet(0x1000, 0x1000, 0x2000, 0x1000));
    assert!(!ranges_meet(0x2000, 0x1000, 0x1000, 0x1000));
}

#[test]
fn a_range_that_wraps_meets_everything() {
    assert!(ranges_meet(usize::MAX - 1, 8, 0x1000, 0x1000));
    assert!(ranges_meet(0x1000, 0x1000, usize::MAX, 2));
}
