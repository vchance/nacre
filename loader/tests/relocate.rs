//! Position independent images: what may be relocated, and how far an image
//! may be moved.

mod common;
#[path = "common/invariants.rs"]
mod invariants;

use common::*;
use loader::{Access, ElfError, Limits, PAGE, Plan, Stack, machine, parse};
use proptest::prelude::*;

const L: Limits = Limits::NACRE;
/// Where the pieces of the images made here are: code, then the table, then
/// what is constant once relocated, then data, each on a page of its own.
const CODE: u64 = BASE;
const TABLE: u64 = BASE + PAGE;
const RELRO: u64 = BASE + 2 * PAGE;
const DATA: u64 = BASE + 3 * PAGE;
const RELATIVE: u64 = 1027;

/// A position independent image with 32 bytes each of constant and data,
/// its table `relocations` (target, kind, value) and its dynamic section
/// `tags`, after which come `headers`.
struct Made {
    relocations: Vec<(u64, u64, u64)>,
    tags: Vec<(u64, u64)>,
    headers: Vec<Seg>,
    relro: (u64, u64),
}

fn made(relocations: &[(u64, u64, u64)]) -> Made {
    Made {
        tags: vec![(7, TABLE), (8, relocations.len() as u64 * 24), (9, 24)],
        relocations: relocations.to_vec(),
        headers: Vec::new(),
        relro: (RELRO, 32),
    }
}

impl Made {
    fn bytes(&self) -> Vec<u8> {
        let mut payload = b"codecode".to_vec();
        let table = payload.len() as u64;
        for &(target, kind, value) in &self.relocations {
            for word in [target, kind, value] {
                payload.extend_from_slice(&word.to_le_bytes());
            }
        }
        let table_size = payload.len() as u64 - table;
        let constant = payload.len() as u64;
        payload.extend_from_slice(&[0; 32]);
        let data = payload.len() as u64;
        payload.extend_from_slice(&[0; 32]);
        let dynamic = payload.len() as u64;
        for &(tag, value) in self.tags.iter().chain(&[(0, 0)]) {
            payload.extend_from_slice(&tag.to_le_bytes());
            payload.extend_from_slice(&value.to_le_bytes());
        }
        let dynamic_size = payload.len() as u64 - dynamic;
        let at = |offset, segment: Seg| Seg { offset, ..segment };
        let mut segments = vec![
            seg(R | X, CODE, 8, 8),
            at(table, seg(R, TABLE, table_size, table_size)),
            at(constant, seg(R | W, RELRO, 32, 32)),
            at(data, seg(R | W, DATA, 32, 64)),
            Seg { kind: 2, ..at(dynamic, seg(R, 0, dynamic_size, dynamic_size)) },
            Seg { kind: 0x6474_e552, ..at(constant, seg(R, self.relro.0, self.relro.1, self.relro.1)) },
        ];
        segments.extend(self.headers.iter().copied());
        let mut bytes = image(CODE, &segments, &payload);
        put(&mut bytes, 16, &3u16.to_le_bytes());
        bytes
    }

    fn refused(&self) -> ElfError {
        parse(&self.bytes(), machine::AARCH64, &L).expect_err("accepted")
    }
}

fn good() -> Made {
    made(&[(RELRO, RELATIVE, CODE + 4), (RELRO + 8, RELATIVE, DATA), (DATA + 16, RELATIVE, DATA + 64)])
}

#[test]
fn relocations_are_the_slide_added_to_what_the_table_says() {
    let bytes = good().bytes();
    let image = parse(&bytes, machine::AARCH64, &L).unwrap();
    assert!(image.position_independent());
    assert_eq!(image.span(), (CODE, DATA + PAGE));
    for slide in [0, PAGE, 1 << 36] {
        let moved = image.slid(slide).unwrap();
        assert_eq!(moved.entry(), CODE + slide);
        let segments: Vec<_> = moved.segments().collect();
        let found: Vec<_> = segments
            .iter()
            .map(|s| (s.address - slide, s.access, s.relocations.iter().collect::<Vec<_>>()))
            .collect();
        assert_eq!(
            found,
            [
                (CODE, Access::ReadExecute, vec![]),
                (TABLE, Access::ReadOnly, vec![]),
                // Written by the parent, and only read by the program.
                (RELRO, Access::ReadOnly, vec![(0, CODE + 4 + slide), (8, DATA + slide)]),
                (DATA, Access::ReadWrite, vec![(16, DATA + 64 + slide)]),
            ]
        );
        let plan = Plan::new(&moved, Stack::at_default(&L, 4), &L);
        // Moved far enough, it meets the stack where it is by default.
        assert!(plan.is_ok() || slide == 0 || slide > PAGE);
    }
    invariants::check(&bytes);
}

#[test]
fn an_image_that_cannot_move_is_not_moved() {
    let fixed = image(BASE, &[seg(R | X, BASE, 8, 8)], b"nacre!!!");
    let fixed = parse(&fixed, machine::AARCH64, &L).unwrap();
    assert!(!fixed.position_independent());
    assert!(fixed.slid(0).is_ok());
    assert_eq!(fixed.slid(PAGE).err(), Some(ElfError::Slide));

    let bytes = good().bytes();
    let image = parse(&bytes, machine::AARCH64, &L).unwrap();
    let room = L.user_end - (DATA + PAGE);
    assert!(image.slid(room).is_ok());
    for slide in [1, PAGE + 8, room + PAGE, u64::MAX - PAGE + 1, 1 << 63] {
        assert_eq!(image.slid(slide).err(), Some(ElfError::Slide), "{slide:#x}");
    }
    // A value that the slide takes past the end of program memory, or past
    // the end of the numbers.
    for value in [L.user_end, u64::MAX - 8] {
        let bytes = made(&[(RELRO, RELATIVE, value)]).bytes();
        let image = parse(&bytes, machine::AARCH64, &L).unwrap();
        assert_eq!(image.slid(PAGE).err(), Some(ElfError::Slide), "{value:#x}");
    }
}

#[test]
fn every_other_kind_of_relocation_is_refused() {
    // The x86-64 relative relocation, the absolute ones, a symbol.
    for kind in [8, 0, 257, 1025, 1026, 1032, RELATIVE | 1 << 32] {
        assert_eq!(made(&[(DATA, kind, DATA)]).refused(), ElfError::RelocationKind, "{kind}");
    }
    for tag in [2, 17, 18, 22, 23, 35, 36] {
        let mut image = good();
        image.tags.push((tag, 8));
        assert_eq!(image.refused(), ElfError::RelocationKind, "tag {tag}");
    }
    let mut image = good();
    image.tags.push((30, 4));
    assert_eq!(image.refused(), ElfError::RelocationKind);
    // Android's packed tables.
    for tag in [0x6000_000f, 0x6000_0010, 0x6000_0011, 0x6000_0012, 0x6fff_e000, 0x6fff_e001] {
        let mut image = good();
        image.tags.push((tag, 8));
        assert_eq!(image.refused(), ElfError::RelocationKind, "tag {tag:#x}");
    }
    // A library, and what would be run before or after the program.
    for tag in [1, 12, 13, 25, 26, 32] {
        let mut image = good();
        image.tags.push((tag, 8));
        assert_eq!(image.refused(), ElfError::Needs, "tag {tag}");
    }
}

#[test]
fn a_target_is_aligned_bytes_of_the_file_in_a_writable_segment() {
    let targets = [
        CODE,
        CODE - 8,
        TABLE,
        RELRO + 4,
        RELRO + 32,
        RELRO - 8,
        DATA + 28,
        // In the segment, past its file's bytes.
        DATA + 32,
        DATA + 4 * PAGE,
        0,
        u64::MAX - 7,
    ];
    for target in targets {
        assert_eq!(made(&[(target, RELATIVE, DATA)]).refused(), ElfError::RelocationTarget, "{target:#x}");
    }
    // Twice, or out of order.
    for pair in [[DATA, DATA], [DATA + 8, DATA]] {
        let table = pair.map(|target| (target, RELATIVE, DATA));
        assert_eq!(made(&table).refused(), ElfError::RelocationTarget);
    }
}

#[test]
fn the_table_is_whole_aligned_and_in_what_is_only_read() {
    let tables: [(u64, u64, u64); 9] = [
        (TABLE + 4, 24, 24),
        (TABLE, 23, 24),
        (TABLE, 96, 24),
        (TABLE, 24, 16),
        // In code, in data, outside every segment, past the numbers.
        (CODE, 24, 24),
        (DATA, 24, 24),
        (BASE + 9 * PAGE, 24, 24),
        (u64::MAX - 7, 24, 24),
        (TABLE, u64::MAX - 15, 24),
    ];
    for (at, size, entry) in tables {
        let mut image = good();
        image.tags = vec![(7, at), (8, size), (9, entry)];
        assert_eq!(image.refused(), ElfError::RelocationTable, "{at:#x} {size} {entry}");
    }
    // Part of what names it, or one of them twice.
    for tags in [vec![(7, TABLE)], vec![(8, 24), (9, 24)], vec![(7, TABLE), (7, TABLE), (8, 24), (9, 24)]] {
        let mut image = good();
        image.tags = tags;
        assert_eq!(image.refused(), ElfError::RelocationTable);
    }
    let mut image = good();
    image.headers.push(Seg { kind: 2, ..seg(R, 0, 0, 0) });
    assert_eq!(image.refused(), ElfError::RelocationTable);
    // A dynamic section outside the image.
    let mut image = good();
    image.headers.push(Seg { kind: 2, offset: 1 << 40, ..seg(R, 0, 16, 16) });
    assert_eq!(image.refused(), ElfError::RelocationTable);
    // None at all is an image with nothing to relocate.
    let mut image = good();
    image.tags = Vec::new();
    assert!(parse(&image.bytes(), machine::AARCH64, &L).is_ok());
}

#[test]
fn what_is_read_only_after_relocation_is_one_whole_segment() {
    for relro in [(RELRO + 8, 8), (RELRO, 16), (RELRO, PAGE + 8), (CODE, 8), (TABLE, 72), (RELRO, u64::MAX)] {
        let mut image = good();
        image.relro = relro;
        assert_eq!(image.refused(), ElfError::Relro, "{relro:x?}");
    }
    let mut image = good();
    image.headers.push(Seg { kind: 0x6474_e552, ..seg(R, DATA, 0, 64) });
    assert_eq!(image.refused(), ElfError::Relro);
}

fn anywhere() -> impl Strategy<Value = u64> {
    prop_oneof![
        (0..5u64, 0..80u64).prop_map(|(page, at)| BASE + page * PAGE + at),
        (0..5u64, 0..8u64).prop_map(|(page, at)| BASE + page * PAGE + at * 8),
        (0..200u64),
        any::<u64>(),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4000))]

    #[test]
    fn arbitrary_tables(
        relocations in prop::collection::vec((anywhere(), prop_oneof![Just(RELATIVE), 0..40u64], anywhere()), 0..6),
        extra in prop::collection::vec((prop_oneof![0..40u64, any::<u64>()], anywhere()), 0..3),
        named in prop::option::of((anywhere(), anywhere())),
        relro in prop::option::of((anywhere(), anywhere())),
        sorted in any::<bool>(),
    ) {
        let mut relocations = relocations;
        if sorted {
            relocations.sort_unstable();
        }
        let mut image = made(&relocations);
        if let Some((at, size)) = named {
            image.tags = vec![(7, at), (8, size), (9, 24)];
        }
        image.tags.extend(extra);
        image.relro = relro.unwrap_or(image.relro);
        invariants::check(&image.bytes());
    }

    #[test]
    fn a_damaged_position_independent_image(changes in prop::collection::vec((0..700usize, any::<u8>()), 1..6)) {
        let mut bytes = good().bytes();
        for (at, byte) in changes {
            if let Some(b) = bytes.get_mut(at) {
                *b = byte;
            }
        }
        invariants::check(&bytes);
    }
}
