use console::screen_bytes;

#[test]
fn a_screen_past_what_is_set_aside_is_no_screen() {
    const MOST: usize = 512 << 20;
    assert_eq!(screen_bytes(1024, 768, MOST), Some(1024 * 768 * 4));
    assert_eq!(screen_bytes(16_383, 8192, MOST), Some(16_383 * 8192 * 4));
    assert_eq!(screen_bytes(1 << 14, 1 << 13, MOST), Some(MOST));
    assert_eq!(screen_bytes(1 << 14, (1 << 13) + 1, MOST), None);
    assert_eq!(screen_bytes(16_383, 65_535, MOST), None);
    assert_eq!(screen_bytes(usize::MAX, 2, MOST), None);
}
