use proptest::prelude::*;

use crate::fake::{Fake, World, decode};
use crate::mm::{BLOCK, Kind, Mapper, PAGE, Region, Table, index};
const POOL: usize = 0x4000_0000;

fn pool(tables: usize) -> Vec<Table> {
    (0..tables).map(|_| Table::EMPTY).collect()
}

fn region(start: usize, pages: usize, kind: Kind) -> Region {
    Region {
        start,
        end: start + pages * PAGE,
        kind,
    }
}

#[test]
fn the_index_picks_nine_bits_per_level() {
    let address = (1 << 39) * 3 + (1 << 30) * 5 + (1 << 21) * 7 + (1 << 12) * 9;
    assert_eq!(
        [0, 1, 2, 3].map(|depth| index(address, depth)),
        [3, 5, 7, 9]
    );
}

#[test]
fn a_page_is_mapped_where_asked_with_its_kind() {
    let mut tables = pool(8);
    let mut mapper = Mapper::<Fake>::new(&mut tables, POOL);
    assert_eq!(mapper.root(), POOL);
    mapper.map_at(region(0x20_0000 + PAGE, 3, Kind::Code), 0x7000_0000);
    for page in 0..3 {
        let entry = decode(mapper.lookup(0x7000_0000 + page * PAGE + 5).unwrap());
        assert_eq!(entry.address, 0x20_0000 + (page + 1) * PAGE);
        assert!(!entry.block && entry.executable && !entry.writable);
    }
    assert_eq!(mapper.lookup(0x7000_0000 + 3 * PAGE), None);
    assert_eq!(mapper.lookup(0x7000_0000 - PAGE), None);
}

#[test]
fn an_aligned_2_mib_run_becomes_a_block() {
    let mut tables = pool(8);
    let mut mapper = Mapper::<Fake>::new(&mut tables, POOL);
    mapper.map_at(region(4 * BLOCK, 512, Kind::Data), 8 * BLOCK);
    let entry = decode(mapper.lookup(8 * BLOCK + 0x1234).unwrap());
    assert!(entry.block && entry.writable && !entry.executable);
    assert_eq!(entry.address, 4 * BLOCK);
    // Root, and two levels of tables to reach a block: nothing for pages.
    assert_eq!(mapper.table_count(), 3);
}

#[test]
fn a_run_that_is_not_aligned_uses_pages() {
    let mut tables = pool(8);
    let mut mapper = Mapper::<Fake>::new(&mut tables, POOL);
    // Physical aligned, virtual not.
    mapper.map_at(region(BLOCK, 512, Kind::Data), 8 * BLOCK + PAGE);
    assert!(!decode(mapper.lookup(8 * BLOCK + PAGE).unwrap()).block);
}

#[test]
fn a_linked_table_hangs_below_empty_ones_and_is_not_walked() {
    let mut tables = pool(8);
    let mut mapper = Mapper::<Fake>::new(&mut tables, POOL);
    let at = 3 * BLOCK;
    mapper.link(at, 0x5000_0000);
    // Root, and two tables on the way; the linked table is outside the pool.
    assert_eq!(mapper.table_count(), 3);
    assert_eq!(mapper.lookup(at), None);
    // A neighbouring region shares those tables.
    mapper.map_at(region(BLOCK, 512, Kind::Data), at + BLOCK);
    assert_eq!(mapper.table_count(), 3);
}

#[test]
#[should_panic(expected = "overlapping regions")]
fn a_link_over_a_mapping_is_refused() {
    let mut tables = pool(8);
    let mut mapper = Mapper::<Fake>::new(&mut tables, POOL);
    mapper.map_at(region(BLOCK, 512, Kind::Data), 3 * BLOCK);
    mapper.link(3 * BLOCK, 0x5000_0000);
}

#[test]
fn map_uses_the_linear_offset() {
    let world = World::new(4);
    let mut tables = pool(8);
    let mut mapper = Mapper::<Fake>::new(&mut tables, POOL);
    mapper.map(region(PAGE, 1, Kind::ReadOnly));
    let at = <Fake as crate::arch::Arch>::linear(PAGE);
    assert_eq!(decode(mapper.lookup(at).unwrap()).address, PAGE);
    drop(world);
}

#[test]
#[should_panic(expected = "unaligned region")]
fn an_unaligned_region_is_refused() {
    let mut tables = pool(8);
    Mapper::<Fake>::new(&mut tables, POOL).map_at(
        Region {
            start: 0,
            end: PAGE + 1,
            kind: Kind::Data,
        },
        0x7000_0000,
    );
}

#[test]
#[should_panic(expected = "overlapping regions")]
fn overlapping_pages_are_refused() {
    let mut tables = pool(8);
    let mut mapper = Mapper::<Fake>::new(&mut tables, POOL);
    mapper.map_at(region(0, 4, Kind::Data), 0x7000_0000);
    mapper.map_at(region(0x10_0000, 1, Kind::Data), 0x7000_0000 + 3 * PAGE);
}

#[test]
#[should_panic(expected = "overlapping regions")]
fn a_page_inside_a_block_is_refused() {
    let mut tables = pool(8);
    let mut mapper = Mapper::<Fake>::new(&mut tables, POOL);
    mapper.map_at(region(BLOCK, 512, Kind::Data), 8 * BLOCK);
    mapper.map_at(region(0, 1, Kind::Data), 8 * BLOCK + PAGE);
}

#[test]
#[should_panic(expected = "out of page tables")]
fn running_out_of_tables_is_a_bug() {
    let mut tables = pool(3);
    Mapper::<Fake>::new(&mut tables, POOL).map_at(region(0, 1, Kind::Data), 0x7000_0000);
}

proptest! {
    /// Every page of every region translates back to the right physical page
    /// with the right kind, whether a block or a page maps it, and the page
    /// after a region is not mapped.
    #[test]
    fn what_is_mapped_translates_back(
        specs in prop::collection::vec((0..16usize, 1..=512usize, 0..4u8, 0..64usize), 0..8)
    ) {
        // One 4 MiB slot of virtual space per region, so they never overlap.
        let mut used = std::collections::BTreeSet::new();
        let mut tables = pool(128);
        let mut mapper = Mapper::<Fake>::new(&mut tables, POOL);
        let mut mapped = Vec::new();
        for (slot, pages, kind, physical) in specs {
            if !used.insert(slot) { continue; }
            let kind = [Kind::Code, Kind::ReadOnly, Kind::Data, Kind::Device][kind as usize];
            // Runs of 512 pages start on a block, so they can be one.
            let offset = if pages == 512 { 0 } else { (slot * 37 % (512 - pages + 1)) * PAGE };
            let at = 0x7000_0000 + slot * 2 * BLOCK + offset;
            // Aligned alike in both spaces, so that a run can be a block.
            let start = (physical + 1) * 4 * BLOCK + at % BLOCK;
            mapper.map_at(region(start, pages, kind), at);
            mapped.push((at, start, pages, kind));
        }
        for (at, start, pages, kind) in mapped {
            for page in 0..pages {
                let virt = at + page * PAGE;
                let d = decode(mapper.lookup(virt).expect("mapped"));
                let physical = d.address + if d.block { virt % BLOCK } else { 0 };
                prop_assert_eq!(physical, start + page * PAGE);
                prop_assert_eq!(d.writable, matches!(kind, Kind::Data | Kind::Device));
                prop_assert_eq!(d.executable, matches!(kind, Kind::Code));
                prop_assert_eq!(d.device, matches!(kind, Kind::Device));
                prop_assert!(!(d.writable && d.executable), "never both");
            }
            prop_assert_eq!(mapper.lookup(at + pages * PAGE), None);
        }
    }
}
