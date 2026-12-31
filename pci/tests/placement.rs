use pci::{Refusal, command_after, judge, judge_met, ram_like, unmeasured_beside};

const G: u64 = 1 << 30;
const RAM: [(u64, u64); 2] = [(0x10_0000, 0x7ff0_0000), (4 * G, 4 * G)];
const MACHINE: [(u64, u64); 2] = [(0xfee0_0000, 0x10_0000), (0xfec0_0000, 0x1000)];

fn bar(b: (u64, u64)) -> Result<(), Refusal> {
    judge(b, RAM, MACHINE, [])
}

#[test]
fn outside_everything_is_given() {
    assert_eq!(bar((0xc000_0000, 0x4000)), Ok(()));
    assert_eq!(bar((0x20_0000_0000, 0x10_0000)), Ok(()));
}

#[test]
fn inside_ram() {
    assert_eq!(bar((0x20_0000, 0x1000)), Err(Refusal::Ram));
    assert_eq!(bar((4 * G + 0x1000, 0x2000)), Err(Refusal::Ram));
}

#[test]
fn first_and_last_page_of_ram() {
    assert_eq!(bar((0x10_0000, 0x1000)), Err(Refusal::Ram));
    assert_eq!(bar((0x10_0000 + 0x7ff0_0000 - 0x1000, 0x1000)), Err(Refusal::Ram));
    assert_eq!(bar((8 * G - 0x1000, 0x1000)), Err(Refusal::Ram));
}

#[test]
fn one_page_over_each_end() {
    assert_eq!(bar((0x10_0000 - 0x2000, 0x2000 + 0x1000)), Err(Refusal::Ram));
    assert_eq!(bar((8 * G - 0x1000, 0x2000)), Err(Refusal::Ram));
    // Touching and not overlapping is fine.
    assert_eq!(bar((0x10_0000 - 0x1000, 0x1000)), Ok(()));
    assert_eq!(bar((8 * G, 0x1000)), Ok(()));
}

#[test]
fn around_all_of_ram() {
    assert_eq!(bar((0, 16 * G)), Err(Refusal::Ram));
}

#[test]
fn size_zero_is_refused() {
    assert_eq!(bar((0xc000_0000, 0)), Err(Refusal::Unsized));
}

#[test]
fn address_plus_size_wrapping() {
    assert_eq!(bar((u64::MAX - 0xfff, 0x2000)), Err(Refusal::Wraps));
    assert_eq!(bar((0xffff_ffff_ffff_0000, 0x10000)), Ok(()));
    assert_eq!(bar((u64::MAX, u64::MAX)), Err(Refusal::Wraps));
}

#[test]
fn bars_above_four_gib() {
    assert_eq!(bar((0x80_0000_0000, 0x100_0000)), Ok(()));
    assert_eq!(bar((0xffff_ffff_ffff_f000, 0x1000)), Ok(()));
}

#[test]
fn the_machines_own_registers() {
    assert_eq!(bar((0xfee0_0000, 0x1000)), Err(Refusal::Machine));
    assert_eq!(bar((0xfeef_f000, 0x1000)), Err(Refusal::Machine));
    assert_eq!(bar((0xfebf_f000, 0x2000)), Err(Refusal::Machine));
    assert_eq!(bar((0xfec0_0000 - 0x1000, 0x1000)), Ok(()));
}

#[test]
fn a_sub_page_bar_is_judged_by_its_page() {
    assert_eq!(bar((0x10_0000 - 0x10, 0x10)), Ok(()));
    assert_eq!(bar((0x10_0100, 0x10)), Err(Refusal::Ram));
}

#[test]
fn two_functions_with_overlapping_bars() {
    let other = [(0xc000_0000u64, 0x10000u64)];
    assert_eq!(judge((0xc000_8000, 0x1000), RAM, MACHINE, other), Err(Refusal::Neighbour));
    assert_eq!(judge((0xbfff_0000, 0x10000), RAM, MACHINE, other), Ok(()));
    assert_eq!(judge((0xbfff_0000, 0x10001), RAM, MACHINE, other), Err(Refusal::Neighbour));
    assert_eq!(judge((0xc000_0000, 0x10000), RAM, MACHINE, [(0xc000_8000, 0x1000)]), Err(Refusal::Neighbour));
}

#[test]
fn memory_map_kinds() {
    for kind in [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 13, 14] {
        assert!(ram_like(kind, 1), "{kind}");
    }
    assert!(!ram_like(11, 1 << 63 | 1));
    assert!(!ram_like(12, 1));
    assert!(!ram_like(0, 1 | 1 << 63));
    assert!(ram_like(0, 0xf));
    assert!(ram_like(15, 0xf));
    assert!(!ram_like(15, 1));
    assert!(ram_like(0x8000_0000, 0xf));
    assert!(!ram_like(11, 0xf));
}

#[test]
fn small_bars_in_one_page_do_not_clash_unless_their_bytes_do() {
    let other = [(0xc000_0f80u64, 0x80u64)];
    assert_eq!(judge((0xc000_0f00, 0x80), RAM, MACHINE, other), Ok(()));
    assert_eq!(judge((0xc000_0f40, 0x40), RAM, MACHINE, other), Ok(()));
    assert_eq!(judge((0xc000_0f60, 0x40), RAM, MACHINE, other), Err(Refusal::Neighbour));
    // A whole page beside a small BAR in it clashes.
    assert_eq!(judge((0xc000_0000, 0x1000), RAM, MACHINE, other), Err(Refusal::Neighbour));
    // A small BAR near the end of the page below RAM is judged by its true size.
    assert_eq!(bar((0x10_0000 - 0x80, 0x80)), Ok(()));
}

#[test]
fn what_a_claim_does_to_the_command_register() {
    assert_eq!(command_after(false, false, false), (2, 0));
    assert_eq!(command_after(false, false, true), (2 | 4, 0));
    // Refused: off, whatever firmware left on; trusted or not.
    assert_eq!(command_after(true, false, false), (0, 2 | 4));
    assert_eq!(command_after(true, false, true), (0, 2 | 4));
    // The screen's function is left alone.
    assert_eq!(command_after(true, true, false), (0, 0));
    assert_eq!(command_after(true, true, true), (0, 0));
}

#[test]
fn a_bar_of_no_known_size_is_at_most_what_its_base_allows() {
    use pci::at_most;
    assert_eq!(at_most(0xc000_0000), 4096);
    assert_eq!(at_most(0xc000_0f80), 128);
    assert_eq!(at_most(0xc000_1000), 4096);
    // A 128-byte BAR at 0xc0000f80 beside a page BAR at 0xc0001000 do not meet.
    let first = (0xc000_0f80, at_most(0xc000_0f80));
    assert_eq!(judge((0xc000_1000, 0x1000), RAM, MACHINE, [first]), Ok(()));
    // Taken as a page, the same neighbour was refused.
    assert_eq!(judge((0xc000_1000, 0x1000), RAM, MACHINE, [(0xc000_0f80, 4096)]), Err(Refusal::Neighbour));
}

#[test]
fn a_refusal_names_the_range_it_met() {
    assert_eq!(judge_met((0x20_0000, 0x1000), RAM, MACHINE, []), Err((Refusal::Ram, Some(RAM[0]))));
    // A reserved range that can be cached write-back is in `RAM` as the
    // memory map has it, and is named the same way.
    assert_eq!(judge_met((4 * G, 0x1000), RAM, MACHINE, []), Err((Refusal::Ram, Some(RAM[1]))));
    assert_eq!(judge_met((0xfee0_1000, 0x1000), RAM, MACHINE, []), Err((Refusal::Machine, Some(MACHINE[0]))));
    // A configuration window larger than the buses in use: a BAR just above
    // them is named as on the window, and is still refused.
    let window = [(0xe000_0000u64, 0x1000_0000u64)];
    assert_eq!(judge_met((0xe400_0000, 0x1000), RAM, window, []), Err((Refusal::Machine, Some(window[0]))));
    let other = [(0xc000_0000u64, 0x10000u64)];
    assert_eq!(judge_met((0xc000_8000, 0x1000), RAM, MACHINE, other), Err((Refusal::Neighbour, Some(other[0]))));
    assert_eq!(judge_met((0xc000_0000, 0), RAM, MACHINE, []), Err((Refusal::Unsized, None)));
    assert_eq!(judge_met((u64::MAX, u64::MAX), RAM, MACHINE, []), Err((Refusal::Wraps, None)));
    assert_eq!(judge_met((0xc000_0000, 0x4000), RAM, MACHINE, []), Ok(()));
}

#[test]
fn an_unmeasured_neighbour_at_the_start_of_the_page_does_not_bar_a_small_bar_later_in_it() {
    // Read and not measured: a page, as far as `at_most` can tell.
    let unmeasured = (0xc000_0000u64, 4096u64);
    let small = (0xc000_0100u64, 0x100u64);
    // Taken as a page, it clashed.
    assert_eq!(judge(small, RAM, MACHINE, [unmeasured]), Err(Refusal::Neighbour));
    // By where it begins, it does not; it is judged again at its own claim.
    assert_eq!(judge(small, RAM, MACHINE, [unmeasured_beside(small, unmeasured)]), Ok(()));
    // But one that begins inside the small BAR does clash.
    let inside = (0xc000_0180u64, 4096u64);
    assert_eq!(judge(small, RAM, MACHINE, [unmeasured_beside(small, inside)]), Err(Refusal::Neighbour));
    // Beside a BAR of a page or more nothing changes.
    let page = (0xc000_0000u64, 0x1000u64);
    assert_eq!(unmeasured_beside(page, unmeasured), unmeasured);
    assert_eq!(judge(page, RAM, MACHINE, [unmeasured_beside(page, unmeasured)]), Err(Refusal::Neighbour));
    // An unknown size (0) is not taken as small.
    assert_eq!(unmeasured_beside((0xc000_0000, 0), unmeasured), unmeasured);
}

#[test]
fn measured_at_its_own_claim_the_neighbour_is_judged_against_the_true_size_of_the_small_bar() {
    // Claimed later and measured: a page BAR over the small one clashes with
    // what the small one's claim recorded.
    let small = [(0xc000_0100u64, 0x100u64)];
    assert_eq!(judge((0xc000_0000, 0x1000), RAM, MACHINE, small), Err(Refusal::Neighbour));
    // Measured as small too, it does not.
    assert_eq!(judge((0xc000_0000, 0x80), RAM, MACHINE, small), Ok(()));
}

#[test]
fn a_neighbour_16_kib_on_meets_only_what_reaches_it() {
    // Two USB controllers of 16 KiB each, one behind the other. Before a claim
    // the size of the first is not known: 64 KiB from its base were judged, and
    // it was refused. The range to the end of the page that is read is judged.
    let (base, next) = (0xc111_0000, (0xc111_4000, 4096));
    assert_eq!(judge((base, 0x1_0000), RAM, MACHINE, [next]), Err(Refusal::Neighbour));
    for page in 0..4 {
        assert_eq!(judge((base, (page + 1) * 4096), RAM, MACHINE, [next]), Ok(()));
    }
    // A page past the neighbour's first is refused too, which on its own it
    // would not be, as the neighbour's size is not known either.
    assert_eq!(judge((base + 0x5000, 4096), RAM, MACHINE, [next]), Ok(()));
    assert_eq!(judge((base, 0x6000), RAM, MACHINE, [next]), Err(Refusal::Neighbour));
}
