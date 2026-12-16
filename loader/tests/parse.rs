mod common;

use common::*;
use loader::{Access, ElfError, Limits, PAGE, machine, parse};

const L: Limits = Limits::NACRE;

fn good() -> Vec<u8> {
    image(BASE, &[seg(R | X, BASE, 8, 8)], b"nacre!!!")
}

fn refused(bytes: &[u8]) -> ElfError {
    parse(bytes, machine::AARCH64, &L).expect_err("accepted")
}

#[test]
fn the_limits_are_the_kernels() {
    assert_eq!(L.user_base, nacre_core::space::USER_BASE as u64);
    assert_eq!(L.user_end, nacre_core::space::USER_END as u64);
    assert_eq!(PAGE, nacre_core::mm::PAGE as u64);
    // The loader has no limit on an object's size; the kernel's is all a
    // program's memory and more, so a plan never asks for too much.
    let program = (L.user_end - L.user_base) / PAGE;
    type Tree = nacre_core::frames::PageTree<nacre_core::fake::Fake>;
    assert!(Tree::most(Tree::FAN_LOG) as u64 >= program - 3 * 512 * 512, "{program}");
}

#[test]
fn a_good_image_parses() {
    let segments = [
        seg(R | X, BASE, 8, PAGE + 100),
        Seg {
            offset: 8,
            ..seg(R | W, BASE + 4 * PAGE + 10, 4, 4)
        },
        Seg {
            kind: 0x6474_e551,
            ..seg(R | W | X, 0, 9, 1)
        },
        seg(R, BASE + 8 * PAGE, 0, 0),
    ];
    let bytes = image(BASE + 4, &segments, b"codecodedata");
    let parsed = parse(&bytes, machine::AARCH64, &L).unwrap();
    assert_eq!(parsed.entry(), BASE + 4);
    let segments: Vec<_> = parsed.segments().collect();
    let [code, data] = &segments[..] else {
        panic!("{segments:?}")
    };
    assert_eq!(
        (code.data, code.access),
        (&b"codecode"[..], Access::ReadExecute)
    );
    assert_eq!((data.data, data.access), (&b"data"[..], Access::ReadWrite));
}

#[test]
fn the_header_is_checked() {
    use ElfError::*;
    let cases: [(usize, &[u8], ElfError); 11] = [
        (0, b"X", NotElf64Le),
        (4, &[1], NotElf64Le),
        (5, &[2], NotElf64Le),
        (6, &[0], Version),
        (20, &[2], Version),
        (16, &[3], NotExecutable),
        (18, &[62], WrongMachine),
        (52, &[63], HeaderSize),
        (54, &[57], HeaderSize),
        (56, &[0], ProgramHeaders),
        (56, &[0xff, 0xff], ProgramHeaders),
    ];
    for (at, value, why) in cases {
        let mut bytes = good();
        put(&mut bytes, at, value);
        assert_eq!(refused(&bytes), why, "byte {at}");
    }
    assert_eq!(refused(&good()[..63]), Truncated);
    for table in [u64::MAX - 10, 100] {
        let mut bytes = good();
        put(&mut bytes, 32, &table.to_le_bytes());
        assert_eq!(refused(&bytes), ProgramHeaders);
    }
    let unaligned = Limits {
        user_end: L.user_end - 1,
        ..L
    };
    assert_eq!(
        parse(&good(), machine::AARCH64, &unaligned).unwrap_err(),
        BadLimits
    );
}

#[test]
fn segments_are_checked() {
    use ElfError::*;
    let end = L.user_end;
    let cases = [
        (seg(X, BASE - PAGE, 8, 8), OutsideUserMemory),
        (seg(X, end - 4, 8, 8), OutsideUserMemory),
        (seg(X, u64::MAX - 2, 8, 8), OutsideUserMemory),
        (seg(X, BASE, 8, u64::MAX), OutsideUserMemory),
        (seg(X, BASE, 9, 8), FileLargerThanMemory),
        (seg(X, BASE, 100, 100), FileRange),
        (
            Seg {
                offset: u64::MAX - 130,
                ..seg(X, BASE, 16, 16)
            },
            FileRange,
        ),
        (seg(X | W, BASE, 8, 8), WritableAndExecutable),
        (seg(X | W, BASE, 0, 0), WritableAndExecutable),
        (
            Seg {
                align: 3,
                ..seg(X, BASE, 8, 8)
            },
            Alignment,
        ),
        (
            Seg {
                align: PAGE,
                ..seg(X, BASE, 8, 8)
            },
            Alignment,
        ),
    ];
    for (i, (segment, why)) in cases.into_iter().enumerate() {
        assert_eq!(refused(&image(BASE, &[segment], b"nacre!!!")), why, "{i}");
    }
    // The last page of program memory is usable.
    let last = image(end - PAGE, &[seg(X, end - PAGE, 8, PAGE)], b"nacre!!!");
    parse(&last, machine::AARCH64, &L).unwrap();
}

#[test]
fn segments_may_not_share_a_page() {
    for second in [BASE + 8, BASE + 1, BASE + PAGE - 1] {
        let bytes = image(
            BASE,
            &[seg(X, BASE, 4, 4), seg(W, second, 4, 4)],
            b"nacre!!!",
        );
        assert_eq!(refused(&bytes), ElfError::Overlap);
    }
}

#[test]
fn the_entry_must_be_in_an_executable_segment() {
    let segments = [seg(X, BASE, 8, 8), seg(W, BASE + PAGE, 8, 8)];
    for entry in [0, BASE - 1, BASE + 8, BASE + PAGE, L.user_end, u64::MAX] {
        let bytes = image(entry, &segments, b"nacre!!!");
        assert_eq!(refused(&bytes), ElfError::Entry, "{entry:#x}");
    }
}

/// No table holds the segments, so their number has no limit but the image
/// (a program header count is 16 bits); and since they come in ascending
/// order, checking them against each other is one pass.
#[test]
fn an_image_has_as_many_segments_as_its_file_holds() {
    let segments: Vec<Seg> = (0..5_000u64).map(|i| seg(X, BASE + i * PAGE, 0, 1)).collect();
    let bytes = image(BASE, &segments, b"");
    let parsed = parse(&bytes, machine::AARCH64, &L).unwrap();
    assert_eq!(parsed.segments().count(), 5_000);
    let last = parsed.segments().last().unwrap();
    assert_eq!(last.address, BASE + 4_999 * PAGE);
}

#[test]
fn segments_come_in_ascending_order() {
    let bytes = image(
        BASE + 2 * PAGE,
        &[seg(X, BASE + 2 * PAGE, 4, 4), seg(W, BASE, 4, 4)],
        b"nacre!!!",
    );
    assert_eq!(refused(&bytes), ElfError::Unordered);
    // Not against the one before the last only: a third between the first
    // two is below the second.
    let bytes = image(
        BASE,
        &[seg(X, BASE, 4, 4), seg(W, BASE + 4 * PAGE, 4, 4), seg(W, BASE + 2 * PAGE, 4, 4)],
        b"nacre!!!",
    );
    assert_eq!(refused(&bytes), ElfError::Unordered);
    // One that loads nothing is no segment, wherever it says it is.
    let bytes = image(
        BASE + 2 * PAGE,
        &[seg(X, BASE + 2 * PAGE, 4, 4), seg(W, BASE, 0, 0), seg(W, BASE + 3 * PAGE, 4, 4)],
        b"nacre!!!",
    );
    assert_eq!(parse(&bytes, machine::AARCH64, &L).unwrap().segments().count(), 2);
}
