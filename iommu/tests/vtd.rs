//! The register sequences of `iommu::vtd`, against the model unit.

mod common;

use common::{Event, Model, Options};
use iommu::vtd::{
    CONTEXTS, Caps, Contexts, Failure, Fault, Interrupt, Memory, Refusal, Registers, Unit, entry,
    entry_address, message_address, table_entry,
};
use proptest::prelude::*;

/// The source ID of the test device, 00:03.0, and of another, 00:04.0.
const DEVICE: u16 = 0x18;
const OTHER: u16 = 0x20;
const DOMAIN: u16 = 1;

struct Rig {
    model: Model,
    unit: Unit,
    context: u64,
    levels: u8,
}

fn rig(options: Options) -> Rig {
    let model = Model::new(options);
    let caps = Caps::read(&model);
    assert_eq!(caps.usable(8), Ok(()));
    let levels = caps.levels().unwrap();
    assert_eq!(levels, if options.four_levels { 4 } else { 3 });
    let mut unit = Unit::new(caps);
    let (root, context) = (model.frame(), model.frame());
    model.write(root, 0, context | 1);
    let queue = options.queued.then(|| (model.frame(), model.frame()));
    unit.start(&model, &model, root, queue).unwrap();
    Rig {
        model,
        unit,
        context,
        levels,
    }
}

impl Rig {
    /// Writes the second-stage entry for `address` in the tables at `root`,
    /// making tables on the way: what a DMA space does.
    fn set(&self, root: u64, address: u64, value: u64) {
        let m = &self.model;
        let mut table = root;
        for level in (1..u32::from(self.levels)).rev() {
            let index = (address >> (12 + 9 * level)) as usize & 0x1ff;
            let found = m.read(table, index);
            table = if found == 0 {
                let new = m.frame();
                m.write(table, index, table_entry(new));
                new
            } else {
                entry_address(found)
            };
        }
        m.write(table, (address >> 12) as usize & 0x1ff, value);
    }

    fn attach(&mut self, source: u16, domain: u16, tables: u64) -> Result<(), Failure> {
        self.unit
            .attach(&self.model, &self.model, self.context, source as u8, domain, tables, self.levels)
    }

    fn detach(&mut self, source: u16, domain: u16) -> Result<(), Failure> {
        self.unit.detach(&self.model, &self.model, self.context, source as u8, domain)
    }

    fn faults(&mut self) -> (Vec<Fault>, bool) {
        let mut found = Vec::new();
        let (count, lost) = self.unit.faults(&self.model, |fault| found.push(fault));
        assert_eq!(count, found.len());
        (found, lost)
    }
}

fn every_kind() -> Vec<Options> {
    let mut kinds = Vec::new();
    for bits in 0..32 {
        kinds.push(Options {
            queued: bits & 1 != 0,
            caching: bits & 2 != 0,
            four_levels: bits & 4 != 0,
            page_selective: bits & 8 != 0,
            buffered: bits & 16 != 0,
            ..Options::default()
        });
    }
    kinds
}

#[test]
fn a_unit_the_kernel_cannot_drive_is_refused() {
    let caps = |capability, extended, version| Caps {
        version,
        capability,
        extended,
    };
    let good = Model::new(Options::default());
    let (c, e) = (good.capability(), good.extended());
    assert_eq!(caps(c, e, 0x10).usable(8), Ok(()));
    assert_eq!(caps(c & !(0x1f << 8), e, 0x10).usable(8), Err(Refusal::Width));
    // Five levels only.
    assert_eq!(caps(c & !(0x1f << 8) | 8 << 8, e, 0x10).usable(8), Err(Refusal::Width));
    assert_eq!(caps(c & !(1 << 54), e, 0x10).usable(8), Err(Refusal::Draining));
    assert_eq!(caps(c & !(1 << 55), e, 0x10).usable(8), Err(Refusal::Draining));
    // Sixteen domain numbers, of which 0 is not used.
    assert_eq!(caps(c & !7, e, 0x10).usable(15), Ok(()));
    assert_eq!(caps(c & !7, e, 0x10).usable(16), Err(Refusal::Domains));
    assert_eq!(caps(c, e & !2, 0x60).usable(8), Err(Refusal::Invalidation));
    assert_eq!(caps(c, e & !2, 0x50).usable(8), Ok(()));
    // Fault records and IOTLB registers must be in the registers it has.
    let with = |records: u64, at: u64, extended| {
        caps(c & !(0x3ff << 24 | 0xff << 40) | at / 16 << 24 | (records - 1) << 40, extended, 0x10)
    };
    assert_eq!(with(1, 0x220, e).within(4096), Ok(()));
    assert_eq!(with(1, 0xff0, e).within(4096), Ok(()));
    assert_eq!(with(2, 0xff0, e).within(4096), Err(Refusal::Registers));
    assert_eq!(with(2, 0xff0, e).within(8192), Ok(()));
    assert_eq!(with(256, 0x1000, e).within(0x1fff), Err(Refusal::Registers));
    // Without a queue the IOTLB registers count too: bits 17:8 of the extended word.
    let at = |offset: u64| e & !2 & !(0x3ff << 8) | offset / 16 << 8;
    assert_eq!(with(1, 0x220, at(0x108)).within(4096), Ok(()));
    assert_eq!(with(1, 0x220, at(0x1000)).within(4096), Err(Refusal::Registers));
    assert_eq!(with(1, 0x220, at(0x1000)).within(8192), Ok(()));
    // With a queue they are not used.
    assert_eq!(with(1, 0x220, e & !(0x3ff << 8) | 0x1000 / 16 << 8).within(4096), Ok(()));
    assert_eq!(caps(c, e, 0x60).usable(8), Ok(()));
}

#[test]
fn once_started_every_device_is_blocked_and_its_faults_are_recorded() {
    for options in every_kind() {
        let mut rig = rig(options);
        let events = rig.model.take_events();
        // The root pointer, then the context cache, then the IOTLB, and only
        // then translation.
        let order: Vec<_> = events.iter().filter(|e| !matches!(e, Event::Wait)).collect();
        assert!(matches!(order[0], Event::RootSet(_)), "{events:?}");
        assert_eq!(*order[1], Event::ContextInvalidation);
        assert!(matches!(order[2], Event::Invalidation(1, ..)));
        assert_eq!(*order[3], Event::Translation(true));
        assert_eq!(rig.model.device_write(DEVICE, 0x5000, 7), Err(2));
        assert_eq!(rig.model.device_read(OTHER, 0x9000), Err(2));
        let (faults, lost) = rig.faults();
        // One record: the second fault was lost and said so.
        assert_eq!(
            faults,
            [Fault {
                source: DEVICE,
                reason: 2,
                address: 0x5000,
                read: false
            }]
        );
        assert!(lost);
        assert_eq!(rig.faults(), (vec![], false));
    }
}

#[test]
fn a_device_reaches_what_its_tables_map_and_nothing_else() {
    for options in every_kind() {
        let mut rig = rig(options);
        let m = &rig.model;
        let tables = m.frame();
        let (data, read_only) = (m.frame(), m.frame());
        rig.set(tables, 0x20_0000, entry(data, true));
        rig.set(tables, 0x7f_ffff_f000, entry(read_only, false));
        rig.attach(DEVICE, DOMAIN, tables).unwrap();
        let m = &rig.model;
        assert_eq!(m.device_write(DEVICE, 0x20_0000, 42), Ok(()));
        assert_eq!(m.read(data, 0), 42);
        assert_eq!(m.device_read(DEVICE, 0x20_0000), Ok(42));
        assert_eq!(m.device_read(DEVICE, 0x7f_ffff_f000), Ok(0));
        // Read-only, unmapped, beyond the tables' width, another device.
        assert_eq!(m.device_write(DEVICE, 0x7f_ffff_f000, 1), Err(5));
        assert_eq!(m.read(read_only, 0), 0);
        assert_eq!(m.device_read(DEVICE, 0x20_1000), Err(6));
        if !options.four_levels {
            assert_eq!(m.device_read(DEVICE, 1 << 39), Err(4));
        }
        assert_eq!(m.device_read(OTHER, 0x20_0000), Err(2));
        // Attached twice.
        assert_eq!(rig.attach(DEVICE, DOMAIN, tables), Err(Failure::Busy));
        assert!(!rig.unit.failed());
    }
}

#[test]
fn an_unmapped_page_is_reachable_until_the_invalidation_and_never_after() {
    for options in every_kind() {
        let mut rig = rig(options);
        let tables = rig.model.frame();
        let data = rig.model.frame();
        for page in 0..8 {
            rig.set(tables, 0x40_0000 + page * 4096, entry(data, true));
        }
        rig.attach(DEVICE, DOMAIN, tables).unwrap();
        // The device uses a page, so the unit caches the translation.
        assert_eq!(rig.model.device_write(DEVICE, 0x40_3000, 1), Ok(()));
        rig.set(tables, 0x40_3000, 0);
        rig.model.take_events();
        // The entry is gone and the device still gets through: this is why
        // the frame must not be reused yet.
        assert_eq!(rig.model.device_write(DEVICE, 0x40_3000, 2), Ok(()));
        rig.unit.unmapped(&rig.model, &rig.model, DOMAIN, 0x40_3000, 1).unwrap();
        assert_eq!(rig.model.device_write(DEVICE, 0x40_3000, 3), Err(5));
        assert_eq!(rig.model.read(data, 0), 2);
        // It asked for both drains, for these pages or for the domain, and
        // (with a queue) waited.
        let events = rig.model.take_events();
        let expected = if options.page_selective {
            Event::Invalidation(3, DOMAIN, 0x40_3000, 0, true)
        } else {
            Event::Invalidation(2, DOMAIN, 0, 0, true)
        };
        assert_eq!(events[0], expected);
        assert_eq!(events.get(1) == Some(&Event::Wait), options.queued);
        // The other pages were not touched.
        assert_eq!(rig.model.device_write(DEVICE, 0x40_2000, 4), Ok(()));
    }
}

#[test]
fn a_range_is_invalidated_by_the_smallest_block_that_holds_it() {
    let mut rig = rig(Options::default());
    let mut check = |address: u64, pages: u64, expected: Event| {
        rig.model.take_events();
        rig.unit.unmapped(&rig.model, &rig.model, DOMAIN, address, pages).unwrap();
        assert_eq!(rig.model.take_events()[0], expected, "{address:#x} {pages}");
    };
    check(0x1000, 1, Event::Invalidation(3, DOMAIN, 0x1000, 0, true));
    check(0x4000, 4, Event::Invalidation(3, DOMAIN, 0x4000, 2, true));
    // Not aligned: the block grows until it holds both ends.
    check(0x3000, 2, Event::Invalidation(3, DOMAIN, 0, 3, true));
    check(0x1f_e000, 2, Event::Invalidation(3, DOMAIN, 0x1f_e000, 1, true));
    // Two pages either side of 2 MiB need 4 MiB, more than the unit's
    // largest block (2^9 pages in the model): the whole domain.
    check(0x1f_f000, 2, Event::Invalidation(2, DOMAIN, 0, 0, true));
    check(0x20_0000, 512, Event::Invalidation(3, DOMAIN, 0x20_0000, 9, true));
    check(0x1f_f000, 512, Event::Invalidation(2, DOMAIN, 0, 0, true));
}

#[test]
fn a_unit_that_caches_absence_is_told_of_every_new_page() {
    for queued in [false, true] {
        let mut rig = rig(Options {
            queued,
            caching: true,
            ..Options::default()
        });
        let tables = rig.model.frame();
        let data = rig.model.frame();
        rig.attach(DEVICE, DOMAIN, tables).unwrap();
        assert_eq!(rig.model.device_read(DEVICE, 0x8000), Err(6));
        rig.set(tables, 0x8000, entry(data, false));
        // The unit remembers that nothing was there.
        assert_eq!(rig.model.device_read(DEVICE, 0x8000), Err(6));
        rig.unit.mapped(&rig.model, &rig.model, DOMAIN, 0x8000, 1).unwrap();
        assert_eq!(rig.model.device_read(DEVICE, 0x8000), Ok(0));
    }
}

#[test]
fn a_unit_that_buffers_writes_is_flushed_after_a_map() {
    let mut rig = rig(Options {
        buffered: true,
        ..Options::default()
    });
    let tables = rig.model.frame();
    let data = rig.model.frame();
    rig.attach(DEVICE, DOMAIN, tables).unwrap();
    rig.set(tables, 0x8000, entry(data, true));
    assert_eq!(rig.model.device_read(DEVICE, 0x8000), Err(6));
    rig.model.take_events();
    rig.unit.mapped(&rig.model, &rig.model, DOMAIN, 0x8000, 1).unwrap();
    assert_eq!(rig.model.take_events(), [Event::WriteFlush]);
    assert_eq!(rig.model.device_read(DEVICE, 0x8000), Ok(0));
}

#[test]
fn a_detached_device_is_blocked_after_the_caches_are_emptied_in_order() {
    for options in every_kind() {
        let mut rig = rig(options);
        let tables = rig.model.frame();
        let data = rig.model.frame();
        rig.set(tables, 0x1000, entry(data, true));
        rig.attach(DEVICE, DOMAIN, tables).unwrap();
        assert_eq!(rig.model.device_write(DEVICE, 0x1000, 9), Ok(()));
        rig.model.take_events();
        rig.detach(DEVICE, DOMAIN).unwrap();
        let events: Vec<_> = rig.model.take_events().into_iter().filter(|e| *e != Event::Wait).collect();
        assert_eq!(events, [Event::ContextInvalidation, Event::Invalidation(2, DOMAIN, 0, 0, true)]);
        assert_eq!(rig.model.device_write(DEVICE, 0x1000, 10), Err(2));
        assert_eq!(rig.model.read(data, 0), 9);
        // And it can be attached again, to other tables.
        let empty = rig.model.frame();
        rig.attach(DEVICE, 2, empty).unwrap();
        assert_eq!(rig.model.device_read(DEVICE, 0x1000), Err(6));
    }
}

/// docs/design-nvme.md K2: a bus behind a root port has a context table of
/// its own, given before the unit starts; a function on it is attached in
/// that table, reaches its window and nothing else, and the same device and
/// function number on another bus, with or without a table, reach nothing.
#[test]
fn a_function_behind_a_root_port_is_attached_in_its_buses_table() {
    // 05:00.0, as the laptop's drive; 00:00.0 and 06:00.0 share its number.
    const DRIVE: u16 = 0x0500;
    const BUS_0: u16 = 0x0000;
    const BUS_6: u16 = 0x0600;
    for options in every_kind() {
        let model = Model::new(options);
        let caps = Caps::read(&model);
        let levels = caps.levels().unwrap();
        let mut unit = Unit::new(caps);
        let root = model.frame();
        let mut contexts = Contexts::new();
        assert!(contexts.add(&model, root, 0, model.frame()));
        assert!(contexts.add(&model, root, 5, model.frame()));
        // Once a bus; never an unaligned or absent frame.
        assert!(!contexts.add(&model, root, 5, model.frame()));
        assert!(!contexts.add(&model, root, 7, 0));
        assert!(!contexts.add(&model, root, 7, model.frame() | 8));
        assert_eq!(contexts.of(6), None);
        let queue = options.queued.then(|| (model.frame(), model.frame()));
        unit.start(&model, &model, root, queue).unwrap();

        // Started: everything blocked, on every bus.
        for source in [DRIVE, BUS_0, BUS_6] {
            assert_eq!(model.device_read(source, 0x1000), Err(2), "{source:#x}");
        }

        let tables = model.frame();
        let data = model.frame();
        let set = |address: u64, value| {
            let mut table = tables;
            for level in (1..u32::from(levels)).rev() {
                let index = (address >> (12 + 9 * level)) as usize & 0x1ff;
                let found = model.read(table, index);
                table = if found == 0 {
                    let new = model.frame();
                    model.write(table, index, table_entry(new));
                    new
                } else {
                    entry_address(found)
                };
            }
            model.write(table, (address >> 12) as usize & 0x1ff, value);
        };
        set(0x1000, entry(data, true));
        let context = contexts.of(5).unwrap();
        unit.attach(&model, &model, context, DRIVE as u8, DOMAIN, tables, levels).unwrap();
        assert_eq!(model.device_write(DRIVE, 0x1000, 5), Ok(()));
        assert_eq!(model.read(data, 0), 5);
        // Outside its window.
        assert_eq!(model.device_read(DRIVE, 0x2000), Err(6));
        assert_eq!(model.device_write(DRIVE, 0x20_0000, 1), Err(5));
        // Its number on bus 0 (a table, no entry) and on bus 6 (no table).
        assert_eq!(model.device_read(BUS_0, 0x1000), Err(2));
        assert_eq!(model.device_read(BUS_6, 0x1000), Err(2));
        // Detached: blocked again.
        unit.detach(&model, &model, context, DRIVE as u8, DOMAIN).unwrap();
        assert_eq!(model.device_read(DRIVE, 0x1000), Err(2));
        assert_eq!(model.read(data, 0), 5);
        assert!(!unit.failed());
    }
    // Room for `CONTEXTS` buses, then no more.
    let model = Model::new(Options::default());
    let root = model.frame();
    let mut contexts = Contexts::new();
    for bus in 0..CONTEXTS as u8 {
        assert!(!contexts.full());
        assert!(contexts.add(&model, root, bus, model.frame()));
    }
    assert!(contexts.full());
    assert!(!contexts.add(&model, root, 200, model.frame()));
    assert_eq!(model.read(root, 400), 0);
    assert_eq!(contexts.each().count(), CONTEXTS);
}

#[test]
fn a_unit_that_does_not_confirm_is_failed_for_good() {
    for queued in [false, true] {
        let mut rig = rig(Options {
            queued,
            ..Options::default()
        });
        let tables = rig.model.frame();
        rig.attach(DEVICE, DOMAIN, tables).unwrap();
        rig.model.stuck.set(true);
        assert_eq!(
            rig.unit.unmapped(&rig.model, &rig.model, DOMAIN, 0x1000, 1),
            Err(Failure::Timeout)
        );
        assert!(rig.unit.failed());
        rig.model.stuck.set(false);
        assert_eq!(rig.unit.unmapped(&rig.model, &rig.model, DOMAIN, 0x1000, 1), Err(Failure::Failed));
        assert_eq!(rig.detach(DEVICE, DOMAIN), Err(Failure::Failed));
        assert_eq!(rig.attach(OTHER, 2, tables), Err(Failure::Failed));
    }
}

#[test]
fn a_queue_error_fails_the_unit() {
    let mut rig = rig(Options::default());
    rig.model.queue_error.set(1 << 4);
    assert_eq!(
        rig.unit.unmapped(&rig.model, &rig.model, DOMAIN, 0, 1),
        Err(Failure::Queue(1 << 4))
    );
    assert!(rig.unit.failed());
    // The error was acknowledged.
    assert_eq!(rig.model.read32(0x34) & 0x70, 0);
}

#[test]
fn faults_are_read_once_each_and_a_storm_can_be_silenced() {
    let mut rig = rig(Options {
        records: 4,
        ..Options::default()
    });
    rig.unit.fault_interrupt(&rig.model, 0xfee0_0000, 0, 0x2f);
    for page in 0..6 {
        let _ = rig.model.device_read(DEVICE, page << 12);
    }
    assert_eq!(rig.model.interrupts.get(), 6);
    let (faults, lost) = rig.faults();
    assert_eq!(faults.len(), 4);
    assert!(lost);
    assert!(faults.iter().all(|f| f.source == DEVICE && f.read && f.reason == 2));
    assert_eq!(rig.faults(), (vec![], false));
    // Silenced, while not present: the device is still refused, unrecorded.
    rig.unit.quiet(&rig.model, &rig.model, rig.context, DEVICE as u8).unwrap();
    assert_eq!(rig.model.device_read(DEVICE, 0), Err(2));
    assert_eq!(rig.faults(), (vec![], false));
    // Another device's faults are recorded as before.
    assert_eq!(rig.model.device_read(OTHER, 0), Err(2));
    assert_eq!(rig.faults().0.len(), 1);
    // Attaching the device turns its recording on again.
    let tables = rig.model.frame();
    rig.attach(DEVICE, DOMAIN, tables).unwrap();
    assert_eq!(rig.model.device_read(DEVICE, 0), Err(6));
    assert_eq!(rig.faults().0.len(), 1);
}

#[test]
fn interrupts_are_remapped_only_as_the_table_says() {
    let mut rig = rig(Options::default());
    let table = rig.model.frame();
    assert!(rig.model.old_interrupt());
    assert!(!rig.unit.remapping());
    rig.unit.remap_interrupts(&rig.model, &rig.model, table, false).unwrap();
    assert!(rig.unit.remapping());
    // The old format is blocked, and no entry is present.
    assert!(!rig.model.old_interrupt());
    assert_eq!(rig.model.interrupt(0xff00, 4), None);
    let line = Interrupt {
        vector: 0x34,
        destination: 2,
        level: false,
        source: Some(0xff00),
    };
    rig.unit.interrupt(&rig.model, &rig.model, table, 4, Some(line)).unwrap();
    assert_eq!(rig.model.interrupt(0xff00, 4), Some((0x34, 2)));
    // A device that names the I/O APIC's entry is not the I/O APIC.
    assert_eq!(rig.model.interrupt(DEVICE, 4), None);
    assert_eq!(rig.model.interrupt(DEVICE, 5), None);
    // Sent to another core: the unit forgets the old entry.
    let moved = Interrupt {
        destination: 3,
        ..line
    };
    rig.unit.interrupt(&rig.model, &rig.model, table, 4, Some(moved)).unwrap();
    assert_eq!(rig.model.interrupt(0xff00, 4), Some((0x34, 3)));
    rig.unit.interrupt(&rig.model, &rig.model, table, 4, None).unwrap();
    assert_eq!(rig.model.interrupt(0xff00, 4), None);
}

#[test]
fn a_message_address_names_its_table_entry() {
    let address = message_address(24);
    assert_eq!(address >> 20, 0xFEE);
    assert_eq!(address >> 4 & 1, 1, "remappable format");
    assert_eq!(address >> 3 & 1, 0, "no subhandle");
    let index = ((address >> 2 & 1) << 15) | (address >> 5 & 0x7fff);
    assert_eq!(index, 24);
}

#[test]
fn interrupt_remapping_needs_the_queue_and_the_capability() {
    for options in [
        Options {
            queued: false,
            ..Options::default()
        },
        Options {
            interrupts: false,
            ..Options::default()
        },
    ] {
        let mut rig = rig(options);
        let table = rig.model.frame();
        assert_eq!(
            rig.unit.remap_interrupts(&rig.model, &rig.model, table, false),
            Err(Failure::Unsupported)
        );
        assert!(!rig.unit.failed() && !rig.unit.remapping());
    }
    // 32-bit destinations where the unit has none.
    let mut rig = rig(Options::default());
    let table = rig.model.frame();
    assert_eq!(
        rig.unit.remap_interrupts(&rig.model, &rig.model, table, true),
        Err(Failure::Unsupported)
    );
}

/// What a test does to a space and its device.
#[derive(Clone, Debug)]
enum Step {
    Map(u64, bool),
    Unmap(u64),
    Attach,
    Detach,
    Probe(u64, bool),
}

fn step() -> impl Strategy<Value = Step> {
    let page = 0u64..24;
    prop_oneof![
        (page.clone(), any::<bool>()).prop_map(|(p, w)| Step::Map(p, w)),
        page.clone().prop_map(Step::Unmap),
        Just(Step::Attach),
        Just(Step::Detach),
        (page, any::<bool>()).prop_map(|(p, w)| Step::Probe(p, w)),
    ]
}

proptest! {
    /// Whatever is mapped, unmapped, attached and detached, with the driver
    /// telling the unit as the kernel does, the device reaches exactly what a
    /// plain table of the pages says, on every kind of unit.
    #[test]
    fn the_device_sees_what_a_model_of_the_space_says(
        kind in 0usize..32,
        steps in prop::collection::vec(step(), 1..80),
    ) {
        let mut rig = rig(every_kind()[kind]);
        let tables = rig.model.frame();
        let mut pages = std::collections::HashMap::<u64, (u64, bool)>::new();
        let mut attached = false;
        // Pages spread over more than one last-level table.
        let address = |page: u64| page * 0x3_f000;
        for step in steps {
            match step {
                Step::Map(page, write) => {
                    if pages.contains_key(&page) {
                        continue;
                    }
                    let frame = rig.model.frame();
                    rig.set(tables, address(page), entry(frame, write));
                    if attached {
                        rig.unit.mapped(&rig.model, &rig.model, DOMAIN, address(page), 1).unwrap();
                    }
                    pages.insert(page, (frame, write));
                }
                Step::Unmap(page) => {
                    if pages.remove(&page).is_none() {
                        continue;
                    }
                    rig.set(tables, address(page), 0);
                    if attached {
                        rig.unit.unmapped(&rig.model, &rig.model, DOMAIN, address(page), 1).unwrap();
                    }
                }
                Step::Attach if !attached => {
                    rig.attach(DEVICE, DOMAIN, tables).unwrap();
                    attached = true;
                }
                Step::Detach if attached => {
                    rig.detach(DEVICE, DOMAIN).unwrap();
                    attached = false;
                }
                Step::Attach | Step::Detach => {}
                Step::Probe(page, write) => {
                    let got = rig.model.translate(DEVICE, address(page), write);
                    let expected = match pages.get(&page) {
                        _ if !attached => Err(2),
                        Some(&(frame, writable)) if writable || !write => Ok(frame),
                        _ => Err(if write { 5 } else { 6 }),
                    };
                    prop_assert_eq!(got, expected);
                    rig.faults();
                }
            }
        }
    }
}

/// Registers that answer whatever they are told to: a broken or hostile
/// unit.
struct Hostile(std::cell::RefCell<proptest::test_runner::TestRng>);

impl Registers for Hostile {
    fn read32(&self, _: usize) -> u32 {
        self.0.borrow_mut().next_u32()
    }
    fn write32(&self, _: usize, _: u32) {}
    fn read64(&self, _: usize) -> u64 {
        self.0.borrow_mut().next_u64()
    }
    fn write64(&self, _: usize, _: u64) {}
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    /// Whatever a unit's registers say, every sequence ends, without a
    /// panic, in a bounded number of reads.
    #[test]
    fn hostile_registers_cannot_wedge_or_crash_the_driver(seed in any::<[u8; 32]>(), queued in any::<bool>()) {
        use proptest::test_runner::{RngAlgorithm, TestRng};
        let registers = Hostile(std::cell::RefCell::new(TestRng::from_seed(RngAlgorithm::ChaCha, &seed)));
        let memory = Model::new(Options::default());
        let caps = Caps::read(&registers);
        let _ = caps.usable(8);
        let _ = caps.levels();
        let mut unit = Unit::new(caps);
        let (root, context, table) = (memory.frame(), memory.frame(), memory.frame());
        let queue = queued.then(|| (memory.frame(), memory.frame()));
        let _ = unit.start(&registers, &memory, root, queue);
        let _ = unit.attach(&registers, &memory, context, 0x18, 1, root, 3);
        let _ = unit.mapped(&registers, &memory, 1, 0x1000, 3);
        let _ = unit.unmapped(&registers, &memory, 1, 0x1000, 512);
        let mut seen = 0;
        let (count, _) = unit.faults(&registers, |_| seen += 1);
        prop_assert!(count <= 256 && seen == count);
        let _ = unit.quiet(&registers, &memory, context, 0x18);
        let _ = unit.remap_interrupts(&registers, &memory, table, false);
        let _ = unit.interrupt(&registers, &memory, table, 300, None);
        let _ = unit.detach(&registers, &memory, context, 0x18, 1);
    }
}
