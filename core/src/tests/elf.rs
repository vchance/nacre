use proptest::prelude::*;

use crate::fake::{Fake, World};
use crate::mm::PAGE;
use crate::space::{AddressSpace, USER_BASE, USER_END};

pub(super) const EXECUTE: u32 = 1;
pub(super) const WRITE: u32 = 2;

/// One program header's worth.
#[derive(Clone, Copy)]
pub(super) struct Segment {
    kind: u32,
    flags: u32,
    offset: u64,
    address: u64,
    file_size: u64,
    memory_size: u64,
}

fn put(image: &mut Vec<u8>, at: usize, bytes: &[u8]) {
    if image.len() < at + bytes.len() {
        image.resize(at + bytes.len(), 0);
    }
    image[at..at + bytes.len()].copy_from_slice(bytes);
}

/// An ELF image: the header, `segments` as program headers, then `payload`,
/// which each segment's `offset` counts from.
pub(super) fn image(entry: u64, machine: u16, segments: &[Segment], payload: &[u8]) -> Vec<u8> {
    let table_end = (64 + 56 * segments.len()) as u64;
    let mut image = vec![0u8; table_end as usize];
    put(&mut image, 0, b"\x7fELF\x02\x01\x01");
    put(&mut image, 16, &2u16.to_le_bytes());
    put(&mut image, 18, &machine.to_le_bytes());
    put(&mut image, 24, &entry.to_le_bytes());
    put(&mut image, 32, &64u64.to_le_bytes());
    put(&mut image, 54, &56u16.to_le_bytes());
    put(&mut image, 56, &(segments.len() as u16).to_le_bytes());
    for (i, s) in segments.iter().enumerate() {
        let h = 64 + 56 * i;
        put(&mut image, h, &s.kind.to_le_bytes());
        put(&mut image, h + 4, &s.flags.to_le_bytes());
        put(
            &mut image,
            h + 8,
            &s.offset.wrapping_add(table_end).to_le_bytes(),
        );
        put(&mut image, h + 16, &s.address.to_le_bytes());
        put(&mut image, h + 32, &s.file_size.to_le_bytes());
        put(&mut image, h + 40, &s.memory_size.to_le_bytes());
    }
    image.extend_from_slice(payload);
    image
}

pub(super) fn load_segment(
    flags: u32,
    address: usize,
    file_size: u64,
    memory_size: u64,
) -> Segment {
    Segment {
        kind: 1,
        flags,
        offset: 0,
        address: address as u64,
        file_size,
        memory_size,
    }
}

/// A space and the pages a program was loaded into, which are the test's.
struct Loaded {
    space: AddressSpace<Fake>,
    pages: Vec<crate::frames::Frame>,
}

impl std::ops::Deref for Loaded {
    type Target = AddressSpace<Fake>;
    fn deref(&self) -> &Self::Target {
        &self.space
    }
}

impl Drop for Loaded {
    fn drop(&mut self) {
        use crate::arch::Arch;
        for frame in self.pages.drain(..) {
            Fake::frames().free(frame);
        }
    }
}

fn space() -> Loaded {
    Loaded {
        space: AddressSpace::new().unwrap(),
        pages: Vec::new(),
    }
}

fn load(image: &[u8], into: &mut Loaded) -> Result<usize, &'static str> {
    let Loaded { space, pages } = into;
    crate::elf::load(image, space, |frame| pages.push(frame))
}

fn good() -> Vec<u8> {
    image(
        USER_BASE as u64 + 0x10,
        183,
        &[load_segment(EXECUTE, USER_BASE, 8, 8)],
        b"nacre!!!",
    )
}

#[test]
fn a_valid_program_loads_and_its_bytes_are_there() {
    let world = World::new(64);
    let mut space = space();
    let segments = [
        load_segment(EXECUTE, USER_BASE, 8, PAGE as u64 + 100),
        Segment {
            offset: 8,
            address: (USER_BASE + 4 * PAGE) as u64 + 10,
            ..load_segment(WRITE, 0, 4, 4)
        },
    ];
    let bytes = image(USER_BASE as u64 + 4, 183, &segments, b"codecodedata");
    let entry = load(&bytes, &mut space).unwrap();
    assert_eq!(entry, USER_BASE + 4);
    let mut out = [0u8; 8];
    assert!(space.read(USER_BASE, &mut out));
    assert_eq!(&out, b"codecode");
    // The zero fill past the file's end is mapped too.
    assert!(space.read(USER_BASE + PAGE + 50, &mut out));
    assert_eq!(out, [0; 8]);
    let mut data = [0u8; 4];
    assert!(space.read(USER_BASE + 4 * PAGE + 10, &mut data));
    assert_eq!(&data, b"data");
    assert_eq!(
        world.synced().len(),
        2,
        "code pages are synced, data is not"
    );
    drop(space);
    assert_eq!(world.free_count(), world.total());
}

fn rejects(bytes: &[u8], why: &str) {
    let world = World::new(64);
    let mut space = space();
    assert_eq!(load(bytes, &mut space), Err(why));
    drop(space);
    assert_eq!(
        world.free_count(),
        world.total(),
        "nothing leaks on failure"
    );
}

#[test]
fn the_header_is_checked() {
    let mut bytes = good();
    bytes[0] = b'X';
    rejects(&bytes, "not a 64-bit little-endian executable");
    let mut bytes = good();
    bytes[4] = 1;
    rejects(&bytes, "not a 64-bit little-endian executable");
    let mut bytes = good();
    put(&mut bytes, 16, &4u16.to_le_bytes());
    rejects(&bytes, "not a 64-bit little-endian executable");
    let mut bytes = good();
    put(&mut bytes, 18, &62u16.to_le_bytes());
    rejects(&bytes, "built for another architecture");
}

#[test]
fn the_entry_point_must_be_in_program_memory() {
    for entry in [0, USER_BASE as u64 - 1, USER_END as u64, u64::MAX] {
        let bytes = image(
            entry,
            183,
            &[load_segment(EXECUTE, USER_BASE, 8, 8)],
            b"nacre!!!",
        );
        rejects(&bytes, "entry point outside program memory");
    }
}

#[test]
fn segments_must_be_inside_program_memory_and_consistent() {
    let cases = [
        (
            load_segment(EXECUTE, USER_BASE - PAGE, 8, 8),
            "segment outside program memory",
        ),
        (
            load_segment(EXECUTE, USER_END - 4, 8, 8),
            "segment outside program memory",
        ),
        (
            load_segment(EXECUTE, USER_BASE, 9, 8),
            "segment outside program memory",
        ),
        (
            load_segment(EXECUTE, usize::MAX - 2, 8, 8),
            "segment too large",
        ),
        (
            load_segment(EXECUTE | WRITE, USER_BASE, 8, 8),
            "segment both writable and executable",
        ),
        (load_segment(EXECUTE, USER_BASE, 100, 100), "truncated"),
    ];
    for (segment, why) in cases {
        rejects(&image(USER_BASE as u64, 183, &[segment], b"nacre!!!"), why);
    }
}

#[test]
fn a_segment_whose_file_part_overflows_is_rejected() {
    let mut segment = load_segment(0, USER_BASE, 8, 8);
    segment.offset = u64::MAX - 130;
    segment.file_size = 16;
    segment.memory_size = 16;
    rejects(
        &image(USER_BASE as u64, 183, &[segment], b"nacre!!!"),
        "truncated",
    );
}

#[test]
fn two_segments_in_one_page_are_refused() {
    let segments = [
        load_segment(EXECUTE, USER_BASE, 4, 4),
        load_segment(WRITE, USER_BASE + 8, 4, 4),
    ];
    rejects(
        &image(USER_BASE as u64, 183, &segments, b"nacre!!!"),
        "out of memory, or segments share a page",
    );
}

#[test]
fn a_program_too_big_for_memory_fails_cleanly() {
    let world = World::new(16);
    let mut space = space();
    let bytes = image(
        USER_BASE as u64,
        183,
        &[load_segment(WRITE, USER_BASE, 0, 1 << 30)],
        b"",
    );
    assert!(load(&bytes, &mut space).is_err());
    drop(space);
    assert_eq!(world.free_count(), world.total());
}

#[test]
fn a_huge_program_header_table_does_not_overflow() {
    // The table's address plus an entry count times its entry size wraps.
    let mut bytes = good();
    put(&mut bytes, 32, &(u64::MAX - 10).to_le_bytes());
    put(&mut bytes, 54, &u16::MAX.to_le_bytes());
    put(&mut bytes, 56, &u16::MAX.to_le_bytes());
    let world = World::new(8);
    let mut space = space();
    assert!(load(&bytes, &mut space).is_err());
    drop(space);
    drop(world);
}

proptest! {
    /// Whatever the bytes are, loading returns, and the space still frees
    /// everything it took.
    #[test]
    fn arbitrary_bytes_never_panic(bytes in prop::collection::vec(any::<u8>(), 0..400)) {
        let world = World::new(32);
        let mut space = space();
        let _ = load(&bytes, &mut space);
        drop(space);
        prop_assert_eq!(world.free_count(), world.total());
    }

    /// The same with a header that gets past the first checks, so the program
    /// headers are read.
    #[test]
    fn arbitrary_program_headers_never_panic(
        entry in any::<u64>(),
        table in prop_oneof![Just(64u64), any::<u64>(), 0..300u64],
        entry_size in prop_oneof![Just(56u16), any::<u16>()],
        count in prop_oneof![0..4u16, any::<u16>()],
        tail in prop::collection::vec(any::<u8>(), 0..300),
    ) {
        let mut bytes = image(entry, 183, &[], &tail);
        put(&mut bytes, 32, &table.to_le_bytes());
        put(&mut bytes, 54, &entry_size.to_le_bytes());
        put(&mut bytes, 56, &count.to_le_bytes());
        let world = World::new(32);
        let mut space = space();
        let _ = load(&bytes, &mut space);
        drop(space);
        prop_assert_eq!(world.free_count(), world.total());
    }

    /// Single bytes changed in a good program, anywhere.
    #[test]
    fn a_damaged_program_never_panics(changes in prop::collection::vec((0..200usize, any::<u8>()), 1..6)) {
        let segments = [
            load_segment(EXECUTE, USER_BASE, 8, 20),
            Segment { address: (USER_BASE + PAGE) as u64, offset: 8, ..load_segment(WRITE, 0, 8, 8) },
        ];
        let mut bytes = image(USER_BASE as u64 + 4, 183, &segments, b"nacre!!!nacre!!!");
        for (at, byte) in changes {
            if let Some(b) = bytes.get_mut(at) { *b = byte; }
        }
        let world = World::new(32);
        let mut space = space();
        let _ = load(&bytes, &mut space);
        drop(space);
        prop_assert_eq!(world.free_count(), world.total());
    }
}

/// How the page at `address` is mapped, without where it is.
fn mapped_as(space: &Loaded, address: usize) -> u64 {
    use crate::arch::Arch;
    let entry = space.entry(address).expect("mapped");
    entry ^ Fake::table_address(entry) as u64
}

#[test]
fn what_is_read_only_after_relocation_is_mapped_read_only() {
    let (relro, data, plain) = (USER_BASE + PAGE, USER_BASE + 2 * PAGE, USER_BASE + 3 * PAGE);
    let segments = [
        load_segment(EXECUTE, USER_BASE, 8, 8),
        load_segment(WRITE, relro, 8, 8),
        load_segment(WRITE, data, 8, 8),
        // Read only as the file has it, to compare with.
        load_segment(0, plain, 8, 8),
        Segment {
            kind: 0x6474_e552,
            ..load_segment(0, relro, 8, 8)
        },
    ];
    let mut bytes = image(USER_BASE as u64, 183, &segments, b"nacre!!!");
    for position_independent in [false, true] {
        put(&mut bytes, 16, &(2 + u16::from(position_independent)).to_le_bytes());
        let world = World::new(64);
        let mut space = space();
        load(&bytes, &mut space).unwrap();
        assert_ne!(mapped_as(&space, data), mapped_as(&space, plain));
        // Only a position independent image has relocations to be read only after.
        let like = if position_independent { plain } else { data };
        assert_eq!(mapped_as(&space, relro), mapped_as(&space, like), "{position_independent}");
        drop(space);
        assert_eq!(world.free_count(), world.total());
    }
}
