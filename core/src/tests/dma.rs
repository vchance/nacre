//! PCI functions and DMA spaces (`docs/iommu.md` sections 11 and 12), on the
//! fake machine's IOMMU (`fake_dma`), which translates a device's accesses
//! through a cache that only an invalidation empties.

use std::collections::BTreeMap;

use proptest::prelude::*;

use super::harness::{Outcome, Rig, failed};
use crate::cap::{ObjectId, rights};
use crate::dma::{self, quality, reason};
use crate::fake::{DEVICE_BASE, Fake};
use crate::fake_dma::{self, Event};
use crate::mm::PAGE;
use crate::scheduler::{BUDGET_SLOT, call, status};

const BUDGET: usize = 1600;
const B: u64 = BUDGET_SLOT as u64;
const CONTROL: u64 = 0;
/// 00:03.0, 00:04.0, 00:05.0 and 00:06.0.
const EDU: u32 = 3 << 3;
const WEAK: u32 = 4 << 3;
const TRUSTED: u32 = 5 << 3;
const REFUSED: u32 = 6 << 3;
const READ: u64 = dma::access::READ;
const WRITE: u64 = dma::access::WRITE;
const P: u64 = PAGE as u64;

struct World {
    rig: Rig,
    p: usize,
    budget: ObjectId,
}

fn world() -> World {
    on(Rig::new(4096))
}

/// As `world`, on a machine that holds memory of 513 pages and one of 512:
/// under Miri `world`'s has 512 frames of memory.
fn roomy() -> World {
    on(Rig::large(4096))
}

fn on(mut rig: Rig) -> World {
    fake_dma::add_function(EDU, quality::CONFINED, 0xfea0_0000, 256);
    fake_dma::add_function(WEAK, quality::CONFINED | quality::WEAKER, 0, 0);
    fake_dma::add_function(TRUSTED, quality::TRUSTED, 0, 0);
    fake_dma::add_function(REFUSED, reason::MULTI_FUNCTION << quality::REASON_SHIFT, 0, 0);
    let control = rig.control();
    let budget = rig.budget(BUDGET);
    let p = rig.spawn(&[(control, rights::CONTROL)], budget);
    World { rig, p, budget }
}

impl World {
    fn ok(&mut self, number: u64, args: [u64; 4]) -> [u64; 3] {
        let answer = self.rig.ok(self.p, number, args);
        self.rig.check();
        answer
    }

    fn refused(&mut self, number: u64, args: [u64; 4], status: u64) {
        assert_eq!(self.rig.call(self.p, number, args), failed(status), "call {number} {args:x?}");
        self.rig.check();
    }

    /// A free slot of the program's table, from the top.
    fn free_slot(&self) -> u64 {
        let d = self.rig.domain(self.p);
        (8..crate::cap::SLOTS as u64)
            .rev()
            .find(|&slot| slot != B && self.rig.scheduler.capability_of(d, slot).is_none())
            .expect("a free slot")
    }

    /// Claims the function at `address`: its slot and its mark.
    fn claim(&mut self, address: u32) -> (u64, u64) {
        let slot = self.free_slot();
        let args = [CONTROL, u64::from(address), slot, 0];
        match self.rig.call_exact(self.p, call::PCI_CLAIM, args) {
            Outcome::Reply([status::OK, mark, _]) => (slot, mark),
            other => panic!("PCI_CLAIM gave {other:?}"),
        }
    }

    fn space(&mut self) -> u64 {
        self.ok(call::DMA_CREATE, [B, 0, 0, 0])[1]
    }

    fn memory(&mut self, pages: u64) -> u64 {
        self.ok(call::ALLOCATE, [B, pages, 0, 0])[1]
    }

    /// The physical address of page `page` of the memory object in `slot`.
    fn frame(&self, slot: u64, page: usize) -> usize {
        let object = self.rig.object_in(self.p, slot).expect("a capability");
        self.rig.scheduler.global().objects.get(object).expect("an object").page_address(page)
    }

    /// A space with the confined function attached: space, function.
    fn attached(&mut self) -> (u64, u64) {
        let space = self.space();
        let (device, _) = self.claim(EDU);
        self.ok(call::DMA_ATTACH, [space, device, 0, 0]);
        (space, device)
    }

    fn left(&self) -> usize {
        self.rig.left(self.budget)
    }

    fn free(&self) -> usize {
        self.rig.world.free_count() + self.rig.world.kernel_free_count()
    }
}

fn reads(address: u32, at: u64) -> Option<usize> {
    fake_dma::device_access(address, at, false)
}

fn writes(address: u32, at: u64) -> Option<usize> {
    fake_dma::device_access(address, at, true)
}

#[test]
fn functions_are_listed_with_what_the_rule_says_of_them() {
    let mut w = world();
    let info = |w: &mut World, index: u64, bar: u64| {
        w.rig.call8(w.p, call::PCI_INFO, [CONTROL, index, bar, 0, 0, 0, 0, 0]);
        w.rig.answer(w.p)
    };
    let edu = info(&mut w, 0, 0);
    assert_eq!(edu[..6], [status::OK, u64::from(EDU), 0x1000_ff00_11e8_1234, quality::CONFINED, 0xfea0_0000, 256]);
    assert_eq!(info(&mut w, 0, 1)[4..6], [0, 0]);
    assert_eq!(info(&mut w, 1, 0)[3], quality::CONFINED | quality::WEAKER);
    assert_eq!(info(&mut w, 2, 0)[3], quality::TRUSTED);
    assert_eq!(info(&mut w, 3, 0)[3], reason::MULTI_FUNCTION << quality::REASON_SHIFT);
    w.refused(call::PCI_INFO, [CONTROL, 4, 0, 0], status::INVALID);
    w.refused(call::PCI_INFO, [CONTROL, 0, 6, 0], status::INVALID);
    w.refused(call::PCI_INFO, [CONTROL, u64::MAX, 0, 0], status::INVALID);
    // Only the holder of the device control asks.
    w.refused(call::PCI_INFO, [B, 0, 0, 0], status::NO_CAPABILITY);
    w.refused(call::PCI_INFO, [9, 0, 0, 0], status::NO_CAPABILITY);
    // Held, it says so; and what it faulted.
    let (device, _) = w.claim(EDU);
    assert_eq!(info(&mut w, 0, 0)[3], quality::CONFINED | quality::CLAIMED);
    w.ok(call::DELETE, [device, 0, 0, 0]);
    assert_eq!(info(&mut w, 0, 0)[3], quality::CONFINED | quality::SPENT);
}

#[test]
fn pci_info_names_a_virtio_region_without_a_claim() {
    let mut w = world();
    fake_dma::set_virtio(EDU, 2, 4, 0x3000, 0x1000, 4);
    w.rig.call8(w.p, call::PCI_INFO, [CONTROL, 0, 9, 2, 0, 0, 0, 0]);
    let notify = w.rig.answer(w.p);
    assert_eq!(notify[0], status::OK);
    assert_eq!(notify[1], u64::from(EDU));
    assert_eq!(notify[3] & quality::CLAIMED, 0);
    assert_eq!(notify[4..], [4, 0x3000, 0x1000, 4]);
    // No common structure was installed. A multiplier of zero is not how
    // that is said: the length is zero.
    w.rig.call8(w.p, call::PCI_INFO, [CONTROL, 0, 0, 1, 0, 0, 0, 0]);
    assert_eq!(w.rig.answer(w.p)[4..], [0, 0, 0, 0]);
    w.refused(call::PCI_INFO, [CONTROL, 0, 0, 6], status::INVALID);
    // `which` zero still rejects a BAR number.
    w.refused(call::PCI_INFO, [CONTROL, 0, 6, 0], status::INVALID);
}

#[test]
fn a_function_is_handed_out_as_the_rule_says_marked_and_once() {
    let mut w = world();
    let slot = w.free_slot();
    w.refused(call::PCI_CLAIM, [B, u64::from(EDU), slot, 0], status::NO_CAPABILITY);
    assert_eq!(
        w.rig.call_exact(w.p, call::PCI_CLAIM, [CONTROL, 0x777, slot, 0]),
        failed(status::INVALID)
    );
    assert_eq!(
        w.rig.call_exact(w.p, call::PCI_CLAIM, [CONTROL, 1 << 40, slot, 0]),
        failed(status::INVALID)
    );
    assert_eq!(
        w.rig.call_exact(w.p, call::PCI_CLAIM, [CONTROL, u64::from(REFUSED), slot, 0]),
        failed(status::NOT_PERMITTED)
    );
    // A destination that is taken: nothing is claimed.
    assert_eq!(
        w.rig.call_exact(w.p, call::PCI_CLAIM, [CONTROL, u64::from(EDU), CONTROL, 0]),
        failed(status::OCCUPIED)
    );
    assert!(fake_dma::take_events().is_empty());

    let used = w.rig.frames_used();
    let left = w.left();
    let (device, mark) = w.claim(EDU);
    assert_eq!(mark, quality::CONFINED);
    assert_eq!(w.rig.rights_in(w.p, device), Some(rights::CONTROL));
    // Paid for by nobody, as other device objects are.
    assert_eq!(w.left(), left);
    assert!(w.rig.frames_used() <= used + 1);
    assert_eq!(w.claim(WEAK).1, quality::CONFINED | quality::WEAKER);
    let (trusted, mark) = w.claim(TRUSTED);
    assert_eq!(mark, quality::TRUSTED);
    assert_eq!(
        fake_dma::take_events(),
        [
            Event::Prepared(EDU),
            Event::Claimed(EDU),
            Event::Prepared(WEAK),
            Event::Claimed(WEAK),
            Event::Prepared(TRUSTED),
            Event::Claimed(TRUSTED)
        ]
    );
    // The marks reach the log.
    let log = w.rig.world.log().join("\n");
    assert!(log.contains("pci 0000:00:03.0: handed out, confined"), "{log}");
    assert!(log.contains("pci 0000:00:04.0: handed out, confined, WEAKER"), "{log}");
    assert!(log.contains("pci 0000:00:05.0: handed out, TRUSTED"), "{log}");
    // Held: nobody else gets it.
    let slot = w.free_slot();
    assert_eq!(
        w.rig.call_exact(w.p, call::PCI_CLAIM, [CONTROL, u64::from(EDU), slot, 0]),
        failed(status::FULL)
    );
    // A confined function reaches nothing until it is attached; a trusted one
    // masters the bus from the start, and is never attached.
    assert!(!fake_dma::with(|iommu| iommu.mastering.contains(&EDU)));
    assert!(fake_dma::with(|iommu| iommu.mastering.contains(&TRUSTED)));
    let space = w.space();
    w.refused(call::DMA_ATTACH, [space, trusted, 0, 0], status::REFUSED);
    assert_eq!(w.ok(call::DMA_INFO, [device, 0, 0, 0])[1], quality::CONFINED | quality::CLAIMED);
    assert_eq!(w.ok(call::DMA_INFO, [trusted, 0, 0, 0])[1], quality::TRUSTED | quality::CLAIMED);
    w.refused(call::DMA_INFO, [space, 0, 0, 0], status::NO_CAPABILITY);

    // Released, it masters the bus no longer and is not handed out again.
    w.ok(call::DELETE, [trusted, 0, 0, 0]);
    w.ok(call::DELETE, [device, 0, 0, 0]);
    assert_eq!(fake_dma::take_events(), [Event::Released(TRUSTED), Event::Released(EDU)]);
    assert!(!fake_dma::with(|iommu| iommu.mastering.contains(&TRUSTED)));
    let slot = w.free_slot();
    assert_eq!(
        w.rig.call_exact(w.p, call::PCI_CLAIM, [CONTROL, u64::from(EDU), slot, 0]),
        failed(status::NOT_PERMITTED)
    );
    w.rig.check();
}

#[test]
fn a_claim_that_fails_its_own_checks_sets_nothing_up() {
    let mut w = world();
    // A destination that is taken, or out of the table.
    for (destination, why) in [(CONTROL, status::OCCUPIED), (u64::MAX, status::INVALID)] {
        assert_eq!(
            w.rig.call_exact(w.p, call::PCI_CLAIM, [CONTROL, u64::from(EDU), destination, 0]),
            failed(why)
        );
        assert_eq!(fake_dma::take_events(), [], "destination {destination:#x}");
    }
    // A function another capability holds.
    let (device, _) = w.claim(EDU);
    assert_eq!(fake_dma::take_events(), [Event::Prepared(EDU), Event::Claimed(EDU)]);
    let slot = w.free_slot();
    assert_eq!(
        w.rig.call_exact(w.p, call::PCI_CLAIM, [CONTROL, u64::from(EDU), slot, 0]),
        failed(status::FULL)
    );
    assert_eq!(fake_dma::take_events(), []);
    w.ok(call::DELETE, [device, 0, 0, 0]);
    fake_dma::take_events();
    // A path that cannot be set up: refused, nothing claimed, and the
    // function is not spent.
    fake_dma::with(|iommu| iommu.unprepared.insert(WEAK));
    let slot = w.free_slot();
    assert_eq!(
        w.rig.call_exact(w.p, call::PCI_CLAIM, [CONTROL, u64::from(WEAK), slot, 0]),
        failed(status::NOT_PERMITTED)
    );
    assert_eq!(fake_dma::take_events(), [Event::Prepared(WEAK)]);
    let log = w.rig.world.log().join("\n");
    // What a stage says goes into the kernel's log, ahead of its outcome.
    let said = format!("fake: preparing {WEAK:#x}\npci 0000:00:04.0: claim refused: unprepared");
    assert!(log.contains(&said), "{log}");
    assert!(w.rig.scheduler.capability_of(w.rig.domain(w.p), slot).is_none());
    fake_dma::with(|iommu| iommu.unprepared.remove(&WEAK));
    assert_eq!(w.claim(WEAK).1, quality::CONFINED | quality::WEAKER);
    let said = format!("fake: preparing {WEAK:#x}\nfake: measuring {WEAK:#x}\npci 0000:00:04.0: handed out");
    let log = w.rig.world.log().join("\n");
    assert!(log.contains(&said), "{log}");
    w.rig.check();
}

#[test]
fn a_device_reaches_its_windows_and_nothing_else() {
    let mut w = world();
    let space = w.space();
    let (device, _) = w.claim(EDU);
    let both = w.memory(3);
    let read = w.memory(1);
    w.ok(call::DMA_MAP, [space, both, 0x10_0000, WRITE]);
    // Not attached: it cannot even ask, so nothing faults.
    assert_eq!(reads(EDU, 0x10_0000), None);
    assert_eq!(w.ok(call::DMA_INFO, [device, 0, 0, 0]), [status::OK, quality::CONFINED | quality::CLAIMED, 0]);
    w.ok(call::DMA_ATTACH, [space, device, 0, 0]);
    let root = match fake_dma::take_events()[..] {
        [Event::Prepared(EDU), Event::Claimed(EDU), Event::Attached(EDU, 1, root)] => root,
        ref other => panic!("{other:?}"),
    };
    assert!(root != 0);
    // Mapped after the attachment: the IOMMU is told.
    w.ok(call::DMA_MAP, [space, read, 0x7f_ffff_f000, READ]);
    assert_eq!(fake_dma::take_events(), [Event::Mapped(1, 0x7f_ffff_f000, 1)]);

    for page in 0..3 {
        let at = 0x10_0000 + page as u64 * P;
        assert_eq!(reads(EDU, at + 8), Some(w.frame(both, page) + 8));
        assert_eq!(writes(EDU, at), Some(w.frame(both, page)));
    }
    assert_eq!(reads(EDU, 0x7f_ffff_fff8), Some(w.frame(read, 0) + 0xff8));
    // A read-only window is not written; nothing else is reached at all.
    assert_eq!(writes(EDU, 0x7f_ffff_f000), None);
    for outside in [0, 0xf_f000, 0x10_3000, 0x7f_ffff_e000, 1 << 39, 1 << 47, u64::MAX] {
        assert_eq!(reads(EDU, outside), None, "{outside:#x}");
        assert_eq!(writes(EDU, outside), None, "{outside:#x}");
    }
    // Each refusal was counted, and the holder can ask.
    let info = w.rig.ok(w.p, call::DMA_INFO, [device, 0, 0, 0]);
    assert_eq!(info, [status::OK, quality::CONFINED | quality::CLAIMED | quality::ATTACHED, 15]);
    assert_eq!(w.rig.answer(w.p)[3], 2);
    // Another function reaches none of it.
    let (other, _) = w.claim(WEAK);
    assert_eq!(reads(WEAK, 0x10_0000), None);
    // What happened is counted.
    let counts = w.rig.scheduler.dma_counts();
    assert_eq!((counts.confined, counts.weaker, counts.trusted), (1, 1, 0));
    assert_eq!((counts.mapped, counts.pages_mapped, counts.unmapped, counts.attached), (2, 4, 0, 1));
    // One function a space, one space a function.
    w.refused(call::DMA_ATTACH, [space, other, 0, 0], status::OCCUPIED);
    let second = w.space();
    w.refused(call::DMA_ATTACH, [second, device, 0, 0], status::OCCUPIED);
    w.ok(call::DMA_ATTACH, [second, other, 0, 0]);
    assert_eq!(reads(WEAK, 0x10_0000), None);
    w.rig.check();
}

#[test]
fn what_a_window_may_be() {
    let mut w = roomy();
    let (space, _) = w.attached();
    let memory = w.memory(2);
    let big = w.memory(513);
    let whole = w.memory(512);
    for (address, status) in [
        (0x1001, status::INVALID),
        (0x800, status::INVALID),
        ((1 << 39) - P, status::INVALID),
        (1 << 39, status::INVALID),
        (u64::MAX & !(P - 1), status::INVALID),
        // The interrupt range, touched from below, inside and at its end.
        (0xfee0_0000 - P, status::INVALID),
        (0xfee0_0000, status::INVALID),
        (0xfeef_f000, status::INVALID),
    ] {
        w.refused(call::DMA_MAP, [space, memory, address, WRITE], status);
    }
    w.refused(call::DMA_MAP, [space, big, 0, WRITE], status::INVALID);
    w.refused(call::DMA_MAP, [space, memory, 0, 0], status::INVALID);
    w.refused(call::DMA_MAP, [space, memory, 0, 2], status::INVALID);
    w.refused(call::DMA_MAP, [space, memory, 0, 7], status::INVALID);
    w.refused(call::DMA_MAP, [memory, memory, 0, WRITE], status::NO_CAPABILITY);
    w.refused(call::DMA_MAP, [space, space, 0, WRITE], status::NO_CAPABILITY);
    w.refused(call::DMA_MAP, [space, B, 0, WRITE], status::NO_CAPABILITY);
    // A device's registers are not RAM: one device is not let drive another.
    let registers = w.ok(call::DEVICE_MEMORY, [CONTROL, DEVICE_BASE as u64, 1, 0])[1];
    w.refused(call::DMA_MAP, [space, registers, 0, READ], status::NO_CAPABILITY);
    // The capability's rights bound what the device may do.
    let read_only = w.ok(call::DERIVE, [memory, rights::READ, 0, 0])[1];
    w.refused(call::DMA_MAP, [space, read_only, 0, WRITE], status::NOT_PERMITTED);
    let no_read = w.ok(call::DERIVE, [memory, rights::WRITE, 0, 0])[1];
    w.refused(call::DMA_MAP, [space, no_read, 0, READ], status::NOT_PERMITTED);
    // Right next to the interrupt range, and at the very top, are fine.
    w.ok(call::DMA_MAP, [space, memory, 0xfee0_0000 - 2 * P, WRITE]);
    w.ok(call::DMA_MAP, [space, read_only, 0xfef0_0000, READ]);
    w.ok(call::DMA_MAP, [space, whole, (1 << 39) - 512 * P, WRITE]);
    assert_eq!(writes(EDU, (1 << 39) - 8), Some(w.frame(whole, 511) + 0xff8));
    assert_eq!(writes(EDU, 0xfef0_0000), None);
    // Windows do not overlap: before, across, inside, after.
    for address in [0xfee0_0000 - 3 * P, 0xfee0_0000 - 2 * P, (1 << 39) - 2 * P, (1 << 39) - 513 * P] {
        w.refused(call::DMA_MAP, [space, memory, address, WRITE], status::OCCUPIED);
    }
    w.refused(call::DMA_UNMAP, [space, 0xfee0_0000 - P, 0, 0], status::INVALID);
    w.refused(call::DMA_UNMAP, [space, 0, 0, 0], status::INVALID);
    w.refused(call::DMA_UNMAP, [memory, 0, 0, 0], status::NO_CAPABILITY);
    // The same object twice, elsewhere, is two windows.
    w.ok(call::DMA_MAP, [space, memory, 0x4000, READ]);
    assert_eq!(reads(EDU, 0x5000), Some(w.frame(memory, 1)));
    assert_eq!(writes(EDU, 0x5000), None);
    // DMA_PHYSICAL is for trusted functions alone.
    let (trusted, _) = w.claim(TRUSTED);
    let device = w.free_slot() + 1;
    let _ = device;
    assert_eq!(
        w.ok(call::DMA_PHYSICAL, [trusted, memory, 1, 0])[1],
        w.frame(memory, 1) as u64
    );
    w.refused(call::DMA_PHYSICAL, [trusted, memory, 2, 0], status::INVALID);
    w.refused(call::DMA_PHYSICAL, [trusted, read_only, 0, 0], status::NOT_PERMITTED);
    w.refused(call::DMA_PHYSICAL, [trusted, registers, 0, 0], status::NO_CAPABILITY);
    w.refused(call::DMA_PHYSICAL, [space, memory, 0, 0], status::NO_CAPABILITY);
}

#[test]
fn a_space_and_its_tables_are_paid_for_by_its_budget_and_given_back() {
    let mut w = world();
    let (left, used) = (w.left(), w.rig.frames_used());
    let space = w.space();
    // Its list and its root, and (at first) a chunk for its object.
    let cost = left - w.left();
    assert!((2..=3).contains(&cost), "{cost}");
    let left = w.left();
    let memory = w.memory(2);
    let paid = left - w.left();
    // Two tables for the first window; none for one beside it; one for a
    // window 2 MiB on; two for one in another gigabyte.
    for (address, tables) in [(0x1000, 2), (0x8000, 0), (0x20_0000, 1), (0x4000_0000, 2)] {
        let before = w.left();
        w.ok(call::DMA_MAP, [space, memory, address, WRITE]);
        assert_eq!(before - w.left(), tables, "{address:#x}");
    }
    // A window across two tables that fails for want of a slot costs what
    // tables it made, which stay.
    w.ok(call::DMA_UNMAP, [space, 0x8000, 0, 0]);
    assert_eq!(left - paid - w.left(), 5);
    // Out of budget: nothing is mapped and nothing is lost.
    let poor = w.ok(call::SPLIT, [B, 3, 0, 0])[1];
    let small = w.ok(call::DMA_CREATE, [poor, 0, 0, 0])[1];
    w.refused(call::DMA_MAP, [small, memory, 0, WRITE], status::NO_MEMORY);
    let none = w.ok(call::SPLIT, [B, 1, 0, 0])[1];
    w.refused(call::DMA_CREATE, [none, 0, 0, 0], status::NO_MEMORY);
    w.refused(call::DMA_CREATE, [memory, 0, 0, 0], status::NO_CAPABILITY);
    w.ok(call::DELETE, [small, 0, 0, 0]);
    w.ok(call::DELETE, [poor, 0, 0, 0]);
    w.ok(call::DELETE, [none, 0, 0, 0]);
    // Everything comes back with the space.
    w.ok(call::DELETE, [space, 0, 0, 0]);
    w.ok(call::DELETE, [memory, 0, 0, 0]);
    assert_eq!(w.left(), left + cost);
    assert_eq!(w.rig.frames_used(), used);
}

#[test]
fn there_are_only_so_many_spaces_and_windows() {
    let mut w = world();
    let spaces: Vec<u64> = (0..dma::SPACES).map(|_| w.space()).collect();
    w.refused(call::DMA_CREATE, [B, 0, 0, 0], status::FULL);
    w.ok(call::DELETE, [spaces[3], 0, 0, 0]);
    let again = w.space();
    let memory = w.memory(1);
    for n in 0..dma::WINDOWS as u64 {
        w.rig.ok(w.p, call::DMA_MAP, [again, memory, n * 2 * P, READ]);
    }
    w.rig.check();
    w.refused(call::DMA_MAP, [again, memory, 0x100_0000, READ], status::FULL);
    w.ok(call::DMA_UNMAP, [again, 10 * P, 0, 0]);
    w.ok(call::DMA_MAP, [again, memory, 0x100_0000, READ]);
    // One capability's windows, all 64, go with it.
    let left = w.left();
    w.ok(call::DELETE, [memory, 0, 0, 0]);
    // Its page, and perhaps the chunk its object was in.
    assert!(w.left() > left);
    assert_eq!(w.rig.scheduler.global().dma.windows, 0);
}

/// The frames free when the IOMMU confirmed each unmapping or detachment.
fn confirmations() -> Vec<usize> {
    fake_dma::take_events()
        .into_iter()
        .filter_map(|event| match event {
            Event::Unmapped(.., free) | Event::Detached(.., free) => Some(free),
            _ => None,
        })
        .collect()
}

/// The rule of `crate::dma`, each way a window can go: the device, which has
/// the translation cached, cannot reach the frames once they are free, and
/// they were not free when the IOMMU confirmed it.
#[test]
fn memory_is_free_only_after_the_iommu_confirms_the_device_cannot_reach_it() {
    for way in 0..6 {
        let mut w = world();
        let (space, device) = w.attached();
        let parent = w.memory(4);
        let memory = w.ok(call::DERIVE, [parent, rights::READ | rights::WRITE, 0, 0])[1];
        w.ok(call::DMA_MAP, [space, memory, 0x2000, WRITE]);
        let frame = w.frame(memory, 3);
        assert_eq!(writes(EDU, 0x5000), Some(frame));
        fake_dma::take_events();
        let free = w.free();
        let gone = |w: &mut World| {
            assert_eq!(writes(EDU, 0x5000), None, "way {way}: still reached");
            assert_eq!(reads(EDU, 0x2000), None, "way {way}: still reached");
            w.rig.check();
        };
        match way {
            // `DMA_UNMAP`: the window goes, the memory stays.
            0 => {
                w.ok(call::DMA_UNMAP, [space, 0x2000, 0, 0]);
                assert_eq!(confirmations(), [free]);
                gone(&mut w);
                assert_eq!(w.free(), free);
                w.ok(call::DELETE, [memory, 0, 0, 0]);
                w.ok(call::DELETE, [parent, 0, 0, 0]);
            }
            // `DELETE` of the capability it was made through: the window
            // goes, though another capability keeps the memory.
            1 => {
                w.ok(call::DELETE, [memory, 0, 0, 0]);
                assert_eq!(confirmations(), [free]);
                gone(&mut w);
                assert_eq!(w.free(), free);
                w.ok(call::DELETE, [parent, 0, 0, 0]);
            }
            // The other capability goes first: the window keeps the memory.
            2 => {
                w.ok(call::DELETE, [parent, 0, 0, 0]);
                assert_eq!(writes(EDU, 0x5000), Some(frame));
                assert_eq!(w.free(), free);
                w.ok(call::DELETE, [memory, 0, 0, 0]);
                assert_eq!(confirmations(), [free]);
                gone(&mut w);
            }
            // `REVOKE` of its parent.
            3 => {
                w.ok(call::REVOKE, [parent, 0, 0, 0]);
                assert_eq!(confirmations(), [free]);
                gone(&mut w);
                w.ok(call::DELETE, [parent, 0, 0, 0]);
            }
            // The space's last capability: the window, then the device.
            4 => {
                w.ok(call::DELETE, [space, 0, 0, 0]);
                assert_eq!(confirmations(), [free, free]);
                gone(&mut w);
                assert_eq!(w.ok(call::DMA_INFO, [device, 0, 0, 0])[1], quality::CONFINED | quality::CLAIMED);
                w.ok(call::DELETE, [memory, 0, 0, 0]);
                w.ok(call::DELETE, [parent, 0, 0, 0]);
            }
            // The function's capability: it is detached, and blocked.
            _ => {
                w.ok(call::DELETE, [device, 0, 0, 0]);
                assert_eq!(confirmations(), [free]);
                gone(&mut w);
                // The window is still the space's; nothing reaches it.
                assert_eq!(w.rig.scheduler.global().dma.windows, 1);
                w.ok(call::DELETE, [memory, 0, 0, 0]);
                w.ok(call::DELETE, [parent, 0, 0, 0]);
            }
        }
        assert!(w.free() >= free + 4, "way {way}: the memory was not freed");
        gone(&mut w);
    }
}

#[test]
fn a_budget_destroyed_takes_its_windows_spaces_and_functions_in_bounded_steps() {
    let mut w = world();
    let (left, used) = (w.left(), w.rig.frames_used());
    let sub = w.ok(call::SPLIT, [B, 400, 0, 0])[1];
    // The space and the memory are paid for by the budget; the function is
    // nobody's, and stays.
    let (device_here, _) = w.claim(EDU);
    let space = w.ok(call::DMA_CREATE, [sub, 0, 0, 0])[1];
    w.ok(call::DMA_ATTACH, [space, device_here, 0, 0]);
    let mut frames = Vec::new();
    for n in 0..6u64 {
        let memory = w.ok(call::ALLOCATE, [sub, 8, 0, 0])[1];
        w.ok(call::DMA_MAP, [space, memory, n << 30, WRITE]);
        assert_eq!(writes(EDU, n << 30), Some(w.frame(memory, 0)));
        frames.push(memory);
    }
    // One of the windows is of memory another budget paid for.
    let mine = w.memory(2);
    w.ok(call::DMA_MAP, [space, mine, 0x7_0000, WRITE]);
    assert_eq!(writes(EDU, 0x7_0000), Some(w.frame(mine, 0)));
    fake_dma::take_events();
    {
        let mut global = w.rig.scheduler.global();
        global.unmap_step = (2, 16);
        global.table_step = (64, 2);
    }
    w.rig.paused = true;
    assert_eq!(w.rig.call(w.p, call::DESTROY, [sub, 0, 0, 0]), Outcome::Blocked);
    let mut steps = 0;
    loop {
        let free = w.free();
        let outcome = w.rig.step(w.p);
        // What the IOMMU confirmed in this step, it confirmed before the
        // step freed anything.
        let confirmed = confirmations();
        assert!(confirmed.len() <= 2, "a step unmapped {} windows", confirmed.len());
        if let Some(&first) = confirmed.first() {
            assert_eq!(first, free);
        }
        steps += 1;
        if outcome != Outcome::Blocked {
            assert_eq!(outcome, Outcome::Reply([status::OK, 0, 0]));
            break;
        }
        assert!(steps < 10_000);
    }
    assert!(steps > 8, "{steps} steps");
    for n in 0..6u64 {
        assert_eq!(writes(EDU, n << 30), None);
    }
    assert_eq!(writes(EDU, 0x7_0000), None);
    let global = w.rig.scheduler.global();
    assert!(global.dma.spaces.iter().all(Option::is_none));
    assert_eq!(global.dma.windows, 0);
    drop(global);
    // The space's capability names nothing; the function is held, detached.
    w.refused(call::DMA_MAP, [space, mine, 0, WRITE], status::GONE);
    assert_eq!(w.ok(call::DMA_INFO, [device_here, 0, 0, 0])[1], quality::CONFINED | quality::CLAIMED);
    for slot in [space, device_here, sub, mine] {
        w.ok(call::DELETE, [slot, 0, 0, 0]);
    }
    for slot in frames {
        w.ok(call::DELETE, [slot, 0, 0, 0]);
    }
    assert_eq!(w.left(), left);
    assert_eq!(w.rig.frames_used(), used);
}

#[test]
fn a_domain_that_ends_takes_its_windows_and_its_space_in_bounded_steps() {
    let mut w = world();
    let (left, used) = (w.left(), w.rig.frames_used());
    let (space, device) = w.attached();
    // Another program holds the function too, so it stays attached while
    // this one's windows go.
    let other = w.rig.budget(100);
    let q = w.rig.spawn(&[], other);
    let kept = w.rig.scheduler.give(w.rig.domain(w.p), device, w.rig.domain(q), rights::CONTROL);
    let mut reached = Vec::new();
    for n in 0..5u64 {
        let memory = w.memory(16);
        w.ok(call::DMA_MAP, [space, memory, n << 30 | 0x3000, WRITE]);
        assert!(writes(EDU, n << 30 | 0x3000).is_some());
        reached.push(n << 30 | 0x3000);
    }
    fake_dma::take_events();
    {
        let mut global = w.rig.scheduler.global();
        global.unmap_step = (2, 32);
        global.table_step = (64, 2);
    }
    assert_eq!(w.rig.call(w.p, call::EXIT, [0; 4]), Outcome::Ended);
    // The exit's own hold removed no window, they go in the steps after; it
    // blocked the device, before any client could be woken.
    assert_eq!(confirmations().len(), 1);
    assert_eq!(writes(EDU, 0x3000), None);
    let u = w.rig.undertaker().expect("a thread to free the domain");
    let mut steps = 0;
    loop {
        let free = w.free();
        let outcome = w.rig.step(u);
        let confirmed = confirmations();
        assert!(confirmed.len() <= 2, "a step unmapped {} windows", confirmed.len());
        if let Some(&first) = confirmed.first() {
            assert_eq!(first, free);
        }
        steps += 1;
        if outcome != Outcome::Blocked {
            break;
        }
        assert!(steps < 10_000);
    }
    assert!(steps > 4, "{steps} steps");
    for at in reached {
        assert_eq!(writes(EDU, at), None);
    }
    w.rig.check();
    assert!(w.rig.scheduler.global().dma.spaces.iter().all(Option::is_none));
    // Everything is back, what the program itself cost too.
    assert!(w.left() > left);
    assert_eq!(w.left(), BUDGET);
    // The other program still holds the function, which is attached to
    // nothing; when it lets go, the function is released.
    assert_eq!(w.rig.ok(q, call::DMA_INFO, [kept, 0, 0, 0])[1], quality::CONFINED | quality::CLAIMED);
    assert!(!fake_dma::with(|iommu| iommu.spent.contains(&EDU)));
    w.rig.ok(q, call::DELETE, [kept, 0, 0, 0]);
    assert!(fake_dma::with(|iommu| iommu.spent.contains(&EDU)));
    assert_eq!(w.rig.call(q, call::EXIT, [0; 4]), Outcome::Ended);
    w.rig.check();
    assert!(w.rig.frames_used() <= used + 1);
}

#[test]
fn a_function_goes_with_the_budget_of_the_program_that_claimed_it() {
    let mut w = world();
    let sub = w.ok(call::SPLIT, [B, 300, 0, 0])[1];
    let control = w.rig.control();
    let paying = w.rig.object_in(w.p, sub).unwrap();
    let q = w.rig.spawn(&[(control, rights::CONTROL)], paying);
    assert_eq!(
        w.rig.call_exact(q, call::PCI_CLAIM, [CONTROL, u64::from(EDU), 9, 0]),
        Outcome::Reply([status::OK, quality::CONFINED, 0])
    );
    // This program holds it too, and attaches it to a space of its own.
    let here = w.rig.scheduler.give(w.rig.domain(q), 9, w.rig.domain(w.p), rights::CONTROL);
    let space = w.space();
    let memory = w.memory(1);
    w.ok(call::DMA_ATTACH, [space, here, 0, 0]);
    w.ok(call::DMA_MAP, [space, memory, 0, WRITE]);
    assert!(writes(EDU, 0).is_some());
    fake_dma::take_events();
    let mut outcome = w.rig.call(w.p, call::DESTROY, [sub, 0, 0, 0]);
    for _ in 0..1000 {
        if outcome != Outcome::Blocked {
            break;
        }
        // The other program's thread leaves its core.
        if w.rig.alive(q) {
            let id = w.rig.scheduler.id(q);
            w.rig.scheduler.interrupted(id);
        }
        outcome = w.rig.step(w.p);
    }
    assert_eq!(outcome, Outcome::Reply([status::OK, 0, 0]));
    w.rig.check();
    let events = fake_dma::take_events();
    assert!(matches!(events[..], [Event::Detached(EDU, 1, _), Event::Released(EDU)]), "{events:?}");
    assert_eq!(writes(EDU, 0), None);
    w.refused(call::DMA_INFO, [here, 0, 0, 0], status::GONE);
    // The space is whole, and takes another function.
    let (other, _) = w.claim(WEAK);
    w.ok(call::DMA_ATTACH, [space, other, 0, 0]);
    assert!(writes(WEAK, 0).is_some());
}

/// How a driver's domain ends in the tests of order.
#[derive(Clone, Copy, Debug)]
enum End {
    Exit,
    Fault,
    /// Its budget is destroyed by the program that split it off.
    Destroy,
}

/// A driver `q` that receives at an endpoint and has claimed `functions`,
/// each attached to a space of its own with one window; two clients wait for
/// it, one queued at the endpoint and one received (bound to the driver's
/// reply object). `p` is a boss that split the driver's budget off.
struct Driven {
    w: World,
    q: usize,
    sub: u64,
    spaces: Vec<u64>,
    /// Where the driver holds each function.
    functions: Vec<u64>,
    clients: [usize; 2],
    reached: Vec<(u32, u64)>,
}

fn driven(functions: &[u32]) -> Driven {
    let mut w = world();
    let sub = w.ok(call::SPLIT, [B, 400, 0, 0])[1];
    let paying = w.rig.object_in(w.p, sub).unwrap();
    let control = w.rig.control();
    let endpoint = w.rig.endpoint();
    let q = w.rig.spawn(&[(control, rights::CONTROL), (endpoint, rights::RECEIVE)], paying);
    w.rig.ok(q, call::CREATE, [B, 2, 0, 0]);
    let mut clients = [0; 2];
    for client in &mut clients {
        let budget = w.rig.budget(300);
        *client = w.rig.spawn(&[(endpoint, rights::SEND)], budget);
        w.rig.ok(*client, call::CREATE, [B, 2, 0, 0]);
    }
    assert_eq!(w.rig.call(clients[0], call::CALL, [0, 7, crate::scheduler::NONE, crate::timer::NEVER]), Outcome::Blocked);
    // The driver takes the first call; the second client queues behind it.
    let received = w.rig.call8(q, call::RECEIVE, [1 | 2 << 16, 0, crate::scheduler::NONE, crate::timer::NEVER, 0, 0, 0, 0]);
    assert!(matches!(received, Outcome::Reply([status::OK, ..])), "{received:?}");
    assert_eq!(w.rig.call(clients[1], call::CALL, [0, 8, crate::scheduler::NONE, crate::timer::NEVER]), Outcome::Blocked);
    let mut spaces = Vec::new();
    let mut slots = Vec::new();
    let mut reached = Vec::new();
    for (n, &address) in functions.iter().enumerate() {
        let space = w.rig.ok(q, call::DMA_CREATE, [B, 0, 0, 0])[1];
        let slot = (8..B).rev().find(|&s| w.rig.scheduler.capability_of(w.rig.domain(q), s).is_none()).unwrap();
        let claimed = w.rig.call_exact(q, call::PCI_CLAIM, [CONTROL, u64::from(address), slot, 0]);
        assert!(matches!(claimed, Outcome::Reply([status::OK, ..])), "{claimed:?}");
        w.rig.ok(q, call::DMA_ATTACH, [space, slot, 0, 0]);
        let memory = w.rig.ok(q, call::ALLOCATE, [B, 4, 0, 0])[1];
        let at = (n as u64) << 30 | 0x3000;
        w.rig.ok(q, call::DMA_MAP, [space, memory, at, WRITE]);
        assert!(writes(address, at).is_some());
        spaces.push(space);
        slots.push(slot);
        reached.push((address, at));
    }
    w.rig.check();
    Driven { w, q, sub, spaces, functions: slots, clients, reached }
}

impl Driven {
    /// Ends the driver, and returns what happened in the IOMMU and to the
    /// scheduler, in order, until the call came back.
    fn end(&mut self, how: End) -> Vec<fake_dma::Step> {
        fake_dma::with(|iommu| iommu.order.clear());
        match how {
            End::Exit => assert_eq!(self.w.rig.call(self.q, call::EXIT, [0; 4]), Outcome::Ended),
            End::Fault => assert_eq!(self.w.rig.fault(self.q), Outcome::Ended),
            End::Destroy => {
                let mut outcome = self.w.rig.call(self.w.p, call::DESTROY, [self.sub, 0, 0, 0]);
                for _ in 0..10_000 {
                    if outcome != Outcome::Blocked {
                        break;
                    }
                    if self.w.rig.alive(self.q) {
                        let id = self.w.rig.scheduler.id(self.q);
                        self.w.rig.scheduler.interrupted(id);
                    }
                    outcome = self.w.rig.step(self.w.p);
                }
                assert_eq!(outcome, Outcome::Reply([status::OK, 0, 0]));
            }
        }
        fake_dma::with(|iommu| iommu.order.clone())
    }

    /// Both clients were told `GONE`.
    fn gone(&mut self) {
        for client in self.clients {
            assert_eq!(self.w.rig.woken(client), Some([status::GONE, 0, 0]), "client {client}");
        }
    }
}

/// The rule this closes (`docs/restart-r5.md`, "Ordering"): when a driver's
/// domain ends, no client is made runnable (not by the endpoint closing, not
/// by the reply object going) before the device is blocked, whichever way the
/// domain ends.
#[test]
fn a_clients_gone_is_never_before_the_drivers_device_is_blocked() {
    use fake_dma::Step;
    for how in [End::Exit, End::Fault, End::Destroy] {
        let mut d = driven(&[EDU]);
        let order = d.end(how);
        assert_eq!(order.first(), Some(&Step::Detached(EDU)), "{how:?}: {order:?}");
        assert_eq!(order.iter().filter(|&&s| s == Step::Detached(EDU)).count(), 1, "{how:?}");
        assert!(order.contains(&Step::Runnable), "{how:?}: the clients were woken: {order:?}");
        d.gone();
        // Already, before any step frees its windows, the device reaches nothing.
        let (address, at) = d.reached[0];
        assert_eq!(writes(address, at), None, "{how:?}");
        assert!(!fake_dma::with(|iommu| iommu.mastering.contains(&EDU)));
        assert_eq!(d.w.rig.scheduler.global().dma.counts.detached, 1, "{how:?}");
        d.w.rig.check();
        // The rest goes in steps, with no second detachment and no fault.
        if let Some(u) = d.w.rig.undertaker() {
            for _ in 0..10_000 {
                if d.w.rig.step(u) != Outcome::Blocked {
                    break;
                }
            }
        }
        for _ in 0..10_000 {
            if d.w.rig.scheduler.global().dma.spaces.iter().all(Option::is_none) {
                break;
            }
            if let Some(u) = d.w.rig.undertaker() {
                d.w.rig.step(u);
            } else {
                break;
            }
        }
        d.w.rig.check();
        assert!(d.w.rig.scheduler.global().dma.spaces.iter().all(Option::is_none), "{how:?}");
        assert_eq!(d.w.rig.scheduler.global().dma.counts.detached, 1, "{how:?}: not counted twice");
        assert_eq!(fake_dma::with(|iommu| iommu.faults.values().sum::<u64>()), 0);
        assert!(fake_dma::with(|iommu| iommu.spent.contains(&EDU)), "{how:?}: released");
    }
}

#[test]
fn every_space_of_an_ending_driver_is_blocked_before_any_client_is_woken() {
    use fake_dma::Step;
    for how in [End::Exit, End::Fault, End::Destroy] {
        let mut d = driven(&[EDU, WEAK]);
        // One of its spaces is held twice by the driver itself.
        let copy = d.w.rig.ok(d.q, call::DERIVE, [d.spaces[1], rights::CONTROL, 0, 0])[1];
        assert_ne!(copy, d.spaces[1]);
        let order = d.end(how);
        let first_runnable = order.iter().position(|&s| s == Step::Runnable).expect("a client woke");
        for address in [EDU, WEAK] {
            let at = order.iter().position(|&s| s == Step::Detached(address)).expect("detached");
            assert!(at < first_runnable, "{how:?}: {order:?}");
        }
        assert_eq!(first_runnable, 2, "{how:?}: {order:?}");
        d.gone();
        for (address, at) in d.reached.clone() {
            assert_eq!(writes(address, at), None, "{how:?}");
        }
        assert_eq!(d.w.rig.scheduler.global().dma.counts.detached, 2, "{how:?}");
        d.w.rig.check();
    }
}

/// The driver's end does not take what a live program still holds: if that
/// program holds the space and the function both, the device stays attached
/// and the clients' `GONE` is no business of the device; if it holds only
/// the space, the function goes with the driver and is blocked first.
#[test]
fn a_space_and_function_another_domain_holds_keep_their_device_until_it_lets_go_of_the_space() {
    use fake_dma::Step;
    let mut d = driven(&[EDU]);
    let other = d.w.rig.budget(100);
    let r = d.w.rig.spawn(&[], other);
    let from = d.w.rig.domain(d.q);
    let to = d.w.rig.domain(r);
    let space = d.w.rig.scheduler.give(from, d.spaces[0], to, rights::CONTROL);
    let function = d.w.rig.scheduler.give(from, d.functions[0], to, rights::CONTROL);
    let order = d.end(End::Exit);
    // The clients are woken, and the device stays: the holder may use it.
    assert!(order.contains(&Step::Runnable));
    assert!(!order.iter().any(|s| matches!(s, Step::Detached(_))), "{order:?}");
    d.gone();
    let mastering = || fake_dma::with(|iommu| iommu.mastering.contains(&EDU));
    assert!(mastering());
    d.w.rig.check();
    if let Some(u) = d.w.rig.undertaker() {
        for _ in 0..1000 {
            if d.w.rig.step(u) != Outcome::Blocked {
                break;
            }
        }
    }
    assert!(mastering(), "the driver's end did not take the holder's space");
    // The holder lets go of the space: the function, still held, stays attached.
    d.w.rig.ok(r, call::DELETE, [space, 0, 0, 0]);
    assert!(!mastering(), "the last capability to the space emptied it");
    assert_eq!(d.w.rig.scheduler.global().dma.counts.detached, 1);
    d.w.rig.ok(r, call::DELETE, [function, 0, 0, 0]);
    assert_eq!(d.w.rig.scheduler.global().dma.counts.detached, 1, "not twice");
    d.w.rig.check();
}

#[test]
fn a_space_another_domain_holds_alone_is_blocked_with_the_driver_before_any_wake() {
    use fake_dma::Step;
    let mut d = driven(&[EDU]);
    let other = d.w.rig.budget(100);
    let r = d.w.rig.spawn(&[], other);
    let (from, to) = (d.w.rig.domain(d.q), d.w.rig.domain(r));
    let space = d.w.rig.scheduler.give(from, d.spaces[0], to, rights::CONTROL);
    let order = d.end(End::Exit);
    assert_eq!(order.first(), Some(&Step::Detached(EDU)), "{order:?}");
    d.gone();
    let (address, at) = d.reached[0];
    assert_eq!(writes(address, at), None);
    d.w.rig.check();
    // The space is whole and its holder goes on to unmap and free it.
    d.w.rig.ok(r, call::DELETE, [space, 0, 0, 0]);
    d.w.rig.check();
    assert_eq!(d.w.rig.scheduler.global().dma.counts.detached, 1);
}

/// A holder of the driver's space and function that a `DESTROY` has doomed
/// too, in a domain of its own: on the driver's budget, or on one below it.
/// The steps of the `DESTROY` end one domain at a time and let go of the lock
/// between, so the driver's end must not wait on the holder's.
#[test]
fn a_co_doomed_holder_does_not_keep_the_device_open_past_the_clients_wake() {
    use fake_dma::Step;
    for nested in [false, true] {
        for copies_first in [false, true] {
            let mut d = driven(&[EDU]);
            let paying = d.w.rig.object_in(d.w.p, d.sub).unwrap();
            let budget = if nested {
                let slot = d.w.rig.ok(d.q, call::SPLIT, [B, 100, 0, 0])[1];
                d.w.rig.object_in(d.q, slot).unwrap()
            } else {
                paying
            };
            let c = d.w.rig.spawn(&[], budget);
            let (from, to) = (d.w.rig.domain(d.q), d.w.rig.domain(c));
            let (space, function) = if copies_first {
                let f = d.w.rig.scheduler.give(from, d.functions[0], to, rights::CONTROL);
                (d.w.rig.scheduler.give(from, d.spaces[0], to, rights::CONTROL), f)
            } else {
                let sp = d.w.rig.scheduler.give(from, d.spaces[0], to, rights::CONTROL);
                (sp, d.w.rig.scheduler.give(from, d.functions[0], to, rights::CONTROL))
            };
            let _ = (space, function);
            let order = d.end(End::Destroy);
            let first_wake = order.iter().position(|&s| s == Step::Runnable).expect("a client woke");
            let detached = order.iter().position(|&s| s == Step::Detached(EDU)).expect("detached");
            assert!(detached < first_wake, "nested {nested}: {order:?}");
            d.gone();
            assert_eq!(d.w.rig.scheduler.global().dma.counts.detached, 1);
            d.w.rig.check();
            assert!(fake_dma::with(|iommu| iommu.faults.values().sum::<u64>()) == 0);
        }
    }
}

/// A trusted function has no IOMMU in front of it: all the kernel can do
/// before the clients are woken is stop it mastering the bus.
#[test]
fn a_trusted_function_stops_mastering_before_the_clients_are_woken() {
    use fake_dma::Step;
    for how in [End::Exit, End::Fault, End::Destroy] {
        let mut d = driven(&[]);
        let slot = (8..B).rev().find(|&s| d.w.rig.scheduler.capability_of(d.w.rig.domain(d.q), s).is_none()).unwrap();
        let claimed = d.w.rig.call_exact(d.q, call::PCI_CLAIM, [CONTROL, u64::from(TRUSTED), slot, 0]);
        assert!(matches!(claimed, Outcome::Reply([status::OK, ..])), "{claimed:?}");
        assert!(fake_dma::with(|iommu| iommu.mastering.contains(&TRUSTED)));
        let order = d.end(how);
        assert_eq!(order.first(), Some(&Step::Quiesced(TRUSTED)), "{how:?}: {order:?}");
        assert!(order.contains(&Step::Runnable));
        d.gone();
        assert!(!fake_dma::with(|iommu| iommu.mastering.contains(&TRUSTED)));
        d.w.rig.check();
    }
}

#[test]
fn a_trusted_function_another_domain_holds_is_left_mastering() {
    use fake_dma::Step;
    let mut d = driven(&[]);
    let slot = (8..B).rev().find(|&s| d.w.rig.scheduler.capability_of(d.w.rig.domain(d.q), s).is_none()).unwrap();
    d.w.rig.call_exact(d.q, call::PCI_CLAIM, [CONTROL, u64::from(TRUSTED), slot, 0]);
    let other = d.w.rig.budget(100);
    let r = d.w.rig.spawn(&[], other);
    d.w.rig.scheduler.give(d.w.rig.domain(d.q), slot, d.w.rig.domain(r), rights::CONTROL);
    let order = d.end(End::Exit);
    assert!(!order.contains(&Step::Quiesced(TRUSTED)), "{order:?}");
    assert!(fake_dma::with(|iommu| iommu.mastering.contains(&TRUSTED)));
}

/// A holder in a budget marked dying whose `DESTROY` was dropped (nothing
/// will end it) is a live holder: it keeps its device.
#[test]
fn a_holder_in_a_budget_whose_destroy_was_abandoned_keeps_its_device() {
    use fake_dma::Step;
    let mut d = driven(&[EDU]);
    let slot = d.w.rig.ok(d.q, call::SPLIT, [B, 100, 0, 0])[1];
    let nested = d.w.rig.object_in(d.q, slot).unwrap();
    let x = d.w.rig.spawn(&[], nested);
    let (from, to) = (d.w.rig.domain(d.q), d.w.rig.domain(x));
    d.w.rig.scheduler.give(from, d.spaces[0], to, rights::CONTROL);
    d.w.rig.scheduler.give(from, d.functions[0], to, rights::CONTROL);
    // Marked, with no thread doing the `DESTROY`.
    {
        let global = d.w.rig.scheduler.global();
        let Some(crate::object::Object::Budget { dying, .. }) = global.objects.get(nested) else { panic!() };
        dying.store(true, std::sync::atomic::Ordering::Release);
    }
    let order = d.end(End::Exit);
    assert!(order.contains(&Step::Runnable));
    assert!(!order.iter().any(|s| matches!(s, Step::Detached(_))), "{order:?}");
    assert!(fake_dma::with(|iommu| iommu.mastering.contains(&EDU)));
    d.gone();
    d.w.rig.check();
}

/// A holder a `DESTROY` has doomed and not yet ended cannot attach the device
/// again once the driver's end has blocked it.
#[test]
fn a_doomed_holder_cannot_attach_the_device_again() {
    use fake_dma::Step;
    let mut d = driven(&[EDU]);
    let paying = d.w.rig.object_in(d.w.p, d.sub).unwrap();
    let x = d.w.rig.spawn(&[], paying);
    let (from, to) = (d.w.rig.domain(d.q), d.w.rig.domain(x));
    let space = d.w.rig.scheduler.give(from, d.spaces[0], to, rights::CONTROL);
    let function = d.w.rig.scheduler.give(from, d.functions[0], to, rights::CONTROL);
    fake_dma::with(|iommu| iommu.order.clear());
    // The first step of the `DESTROY` ends the driver, the next ones X.
    d.w.rig.paused = true;
    let outcome = d.w.rig.call(d.w.p, call::DESTROY, [d.sub, 0, 0, 0]);
    assert_eq!(outcome, Outcome::Blocked);
    let order = fake_dma::with(|iommu| iommu.order.clone());
    assert_eq!(order.first(), Some(&Step::Detached(EDU)), "{order:?}");
    assert!(d.w.rig.alive(x), "X is doomed and still there");
    d.gone();
    assert_eq!(d.w.rig.call(x, call::DMA_ATTACH, [space, function, 0, 0]), failed(status::GONE));
    assert_eq!(d.w.rig.call(x, call::DMA_MAP, [space, 0, 0x9000, WRITE]), failed(status::GONE));
    assert!(!fake_dma::with(|iommu| iommu.mastering.contains(&EDU)));
}

/// Two `DELETE`s abandoned half way, of the last capability to a space and of
/// the last to its function, leave both in their tables, being deleted, with
/// the device attached: not what a domain's end leaves, and not an error.
#[test]
fn abandoned_deletes_of_a_space_and_its_function_are_not_a_violation() {
    let mut d = driven(&[EDU]);
    let q = d.w.rig.domain(d.q);
    d.w.rig.scheduler.abandon_delete(q, d.spaces[0] as usize);
    d.w.rig.scheduler.abandon_delete(q, d.functions[0] as usize);
    d.w.rig.check();
}

/// A function, and a mapping of memory, whose capability has more derived from
/// it than one hold hands up: the thread that deletes it is stopped after the
/// first. The capability keeps nothing: what it mapped for the device is gone,
/// and the function is let go with the last of the others.
#[test]
fn a_delete_that_is_never_finished_keeps_no_function_and_no_window() {
    let mut w = world();
    let (space, device) = w.attached();
    let memory = w.memory(1);
    w.ok(call::DMA_MAP, [space, memory, 0, WRITE]);
    w.rig.scheduler.global().drop_step = (16, 4);
    let budget = w.rig.budget(300);
    let q = w.rig.spawn(&[], budget);
    let (mine, theirs) = (w.rig.domain(w.p), w.rig.domain(q));
    let give = |slot| (0..10).map(|_| w.rig.scheduler.give(mine, slot, theirs, rights::ALL)).collect::<Vec<_>>();
    let (_, devices) = (give(memory), give(device));
    let p = w.p;
    let thread = w.rig.second_thread(p);
    w.rig.delete_and_stop(p, thread, memory, |_| {
        assert_eq!(writes(EDU, 0), None, "unmapped in the first hold");
    });
    let thread = w.rig.second_thread(p);
    w.rig.delete_and_stop(p, thread, device, |_| {});
    fake_dma::take_events();
    for slot in devices {
        w.rig.ok(q, call::DELETE, [slot, 0, 0, 0]);
    }
    // Nobody holds the function: it is detached and released, and the space
    // takes another.
    let events = fake_dma::take_events();
    assert!(matches!(events[..], [Event::Detached(EDU, 1, _), Event::Released(EDU)]), "{events:?}");
    let (other, _) = w.claim(WEAK);
    w.ok(call::DMA_ATTACH, [space, other, 0, 0]);
    w.ok(call::DELETE, [device, 0, 0, 0]);
    w.ok(call::DELETE, [memory, 0, 0, 0]);
    w.rig.check();
}

#[test]
fn a_space_held_twice_goes_with_its_last_capability() {
    let mut w = world();
    let (space, _) = w.attached();
    let memory = w.memory(1);
    w.ok(call::DMA_MAP, [space, memory, 0, WRITE]);
    let copy = w.ok(call::DERIVE, [space, rights::CONTROL, 0, 0])[1];
    w.ok(call::DELETE, [space, 0, 0, 0]);
    assert!(writes(EDU, 0).is_some());
    w.ok(call::DMA_MAP, [copy, memory, 0x1000, WRITE]);
    w.ok(call::DELETE, [copy, 0, 0, 0]);
    assert_eq!(writes(EDU, 0), None);
    assert_eq!(writes(EDU, 0x1000), None);
    assert!(w.rig.scheduler.global().dma.spaces.iter().all(Option::is_none));
}

#[test]
fn four_levels_of_tables_work_as_three_do() {
    let mut w = world();
    fake_dma::with(|iommu| iommu.levels = 4);
    let (left, used) = (w.left(), w.rig.frames_used());
    let (space, _) = w.attached();
    let memory = w.memory(2);
    w.ok(call::DMA_MAP, [space, memory, 0x7f_c000_0000, WRITE]);
    assert_eq!(writes(EDU, 0x7f_c000_1000), Some(w.frame(memory, 1)));
    assert_eq!(writes(EDU, 0x80_c000_1000), None);
    assert_eq!(writes(EDU, 0), None);
    w.ok(call::DELETE, [memory, 0, 0, 0]);
    assert_eq!(writes(EDU, 0x7f_c000_1000), None);
    w.ok(call::DELETE, [space, 0, 0, 0]);
    // The function object's share of a kernel chunk is not the budget's.
    assert_eq!(w.left(), left);
    assert!(w.rig.frames_used() <= used + 1);
}

#[test]
#[should_panic(expected = "the IOMMU did not confirm an invalidation")]
fn an_iommu_that_does_not_confirm_stops_the_kernel_before_memory_is_reused() {
    let mut w = world();
    let (space, _) = w.attached();
    let memory = w.memory(1);
    w.ok(call::DMA_MAP, [space, memory, 0, WRITE]);
    fake_dma::with(|iommu| iommu.broken = true);
    w.rig.call(w.p, call::DELETE, [memory, 0, 0, 0]);
}

#[test]
fn every_table_written_is_synced_before_the_iommu_is_told() {
    let mut w = world();
    let (space, _) = w.attached();
    let memory = w.memory(3);
    let before = fake_dma::with(|iommu| iommu.synced);
    w.ok(call::DMA_MAP, [space, memory, 0x1f_f000, WRITE]);
    // Two new last-level tables and their parent's entries, and the entries
    // written in each.
    assert!(fake_dma::with(|iommu| iommu.synced) - before >= 4);
    let before = fake_dma::with(|iommu| iommu.synced);
    w.ok(call::DMA_UNMAP, [space, 0x1f_f000, 0, 0]);
    assert!(fake_dma::with(|iommu| iommu.synced) - before >= 2);
}

#[derive(Clone, Debug)]
enum Op {
    /// Allocate an object of these pages.
    Allocate(u64),
    /// Map object `.0` at slot `.1` of a small set of addresses, in space `.2`.
    Map(usize, usize, usize, bool),
    Unmap(usize, usize),
    /// Delete the capability of object `.0`.
    Delete(usize),
    /// The device of space `.0` touches address slot `.1`, page `.2`.
    Touch(usize, usize, u64, bool),
    /// Delete space `.0` and make another in its place, attached again.
    Renew(usize),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        (1u64..9).prop_map(Op::Allocate),
        (0usize..6, 0usize..8, 0usize..2, any::<bool>()).prop_map(|(o, a, s, w)| Op::Map(o, a, s, w)),
        (0usize..8, 0usize..2).prop_map(|(a, s)| Op::Unmap(a, s)),
        (0usize..6).prop_map(Op::Delete),
        (0usize..2, 0usize..8, 0u64..9, any::<bool>()).prop_map(|(s, a, p, w)| Op::Touch(s, a, p, w)),
        (0usize..2).prop_map(Op::Renew),
    ]
}

/// Addresses close enough to overlap, across a table and across a gigabyte.
const PLACES: [u64; 8] = [
    0,
    4 * P,
    8 * P,
    0x1f_c000,
    0x20_0000,
    0x3fff_e000,
    0x4000_0000,
    0x7f_ffff_8000,
];

/// Whatever is done, each device reaches exactly what a plain model of
/// its space's windows says, through its cache or not; the budget pays
/// for exactly the frames in use; and at the end everything comes back.
fn model_of_the_windows(ops: Vec<Op>) -> Result<(), TestCaseError> {
    let mut w = world();
    let (left, used) = (w.left(), w.rig.frames_used());
    let devices = [EDU, WEAK];
    let mut spaces = Vec::new();
    for address in devices {
        let space = w.space();
        let (device, _) = w.claim(address);
        w.ok(call::DMA_ATTACH, [space, device, 0, 0]);
        spaces.push((space, device));
    }
    // Slot and pages of each object; per space, place to (object, write).
    let mut objects: Vec<Option<(u64, u64)>> = vec![None; 6];
    let mut model: [BTreeMap<usize, (usize, bool)>; 2] = [BTreeMap::new(), BTreeMap::new()];
    for op in ops {
        match op {
            Op::Allocate(pages) => {
                if let Some(free) = objects.iter().position(Option::is_none) {
                    objects[free] = Some((w.memory(pages), pages));
                }
            }
            Op::Map(object, place, space, write) => {
                let Some((slot, pages)) = objects[object] else { continue };
                let overlaps = model[space].iter().any(|(&other, &(o, _))| {
                    let (a, b) = (PLACES[place], PLACES[other]);
                    let length = objects[o].unwrap().1 * P;
                    a < b + length && b < a + pages * P
                });
                let access = if write { WRITE } else { READ };
                let outcome = w.rig.call(w.p, call::DMA_MAP, [spaces[space].0, slot, PLACES[place], access]);
                if PLACES[place] + pages * P > 1 << 39 {
                    prop_assert_eq!(outcome, failed(status::INVALID));
                } else if overlaps {
                    prop_assert_eq!(outcome, failed(status::OCCUPIED));
                } else {
                    prop_assert_eq!(outcome, Outcome::Reply([status::OK, 0, 0]));
                    model[space].insert(place, (object, write));
                }
            }
            Op::Unmap(place, space) => {
                let outcome = w.rig.call(w.p, call::DMA_UNMAP, [spaces[space].0, PLACES[place], 0, 0]);
                if model[space].remove(&place).is_some() {
                    prop_assert_eq!(outcome, Outcome::Reply([status::OK, 0, 0]));
                } else {
                    prop_assert_eq!(outcome, failed(status::INVALID));
                }
            }
            Op::Delete(object) => {
                if let Some((slot, _)) = objects[object].take() {
                    w.rig.ok(w.p, call::DELETE, [slot, 0, 0, 0]);
                    for windows in &mut model {
                        windows.retain(|_, &mut (o, _)| o != object);
                    }
                }
            }
            Op::Touch(space, place, page, write) => {
                let at = PLACES[place] + page * P + 0x10;
                let expected = model[space].iter().find_map(|(&other, &(o, writable))| {
                    let (slot, pages) = objects[o].unwrap();
                    let base = PLACES[other];
                    (at >= base && at < base + pages * P && (writable || !write))
                        .then(|| w.frame(slot, ((at - base) / P) as usize) + 0x10)
                });
                prop_assert_eq!(fake_dma::device_access(devices[space], at, write), expected);
            }
            Op::Renew(space) => {
                w.rig.ok(w.p, call::DELETE, [spaces[space].0, 0, 0, 0]);
                model[space].clear();
                spaces[space].0 = w.space();
                w.rig.ok(w.p, call::DMA_ATTACH, [spaces[space].0, spaces[space].1, 0, 0]);
            }
        }
        w.rig.check();
        // Whatever the device has cached, it reaches nothing but windows.
        for (space, &device) in devices.iter().enumerate() {
            for (place, &base) in PLACES.iter().enumerate() {
                let reached = fake_dma::device_access(device, base, false);
                prop_assert_eq!(reached.is_some(), model[space].contains_key(&place)
                    || model[space].iter().any(|(&other, &(o, _))| {
                        let b = PLACES[other];
                        base >= b && base < b + objects[o].unwrap().1 * P
                    }));
            }
        }
    }
    for (space, device) in spaces {
        w.rig.ok(w.p, call::DELETE, [space, 0, 0, 0]);
        w.rig.ok(w.p, call::DELETE, [device, 0, 0, 0]);
    }
    for (slot, _) in objects.into_iter().flatten() {
        w.rig.ok(w.p, call::DELETE, [slot, 0, 0, 0]);
    }
    w.rig.check();
    prop_assert_eq!(w.left(), left);
    prop_assert!(w.rig.frames_used() <= used + 1);
    let _ = Fake;
    Ok(())
}

#[cfg(not(miri))]
proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn a_device_reaches_what_a_model_of_its_windows_says(ops in prop::collection::vec(op(), 1..80)) {
        model_of_the_windows(ops)?;
    }
}

// Under Miri the two cases are two tests: one took an hour.
#[cfg(miri)]
fn a_case_of_the_windows(name: &'static str, replay: bool) {
    let ops = prop::collection::vec(op(), 1..80);
    super::harness::half_under_miri(file!(), name, 1, replay, ops, model_of_the_windows);
}

#[cfg(miri)]
#[test]
fn a_device_reaches_what_a_model_of_its_windows_says() {
    a_case_of_the_windows(concat!(module_path!(), "::a_device_reaches_what_a_model_of_its_windows_says"), true);
}

#[cfg(miri)]
#[test]
fn a_device_reaches_what_a_model_of_its_windows_says_a_second_case() {
    a_case_of_the_windows(concat!(module_path!(), "::a_device_reaches_what_a_model_of_its_windows_says"), false);
}

/// A refused attach may mean that others are no longer held up either (a port
/// device changed): they are cut off in the same call.
#[test]
fn a_refused_attach_cuts_off_what_the_change_takes_with_it() {
    let mut w = world();
    let space = w.space();
    let (other, _) = w.claim(WEAK);
    w.ok(call::DMA_ATTACH, [space, other, 0, 0]);
    let (device, _) = w.claim(EDU);
    let second = w.space();
    fake_dma::with(|iommu| {
        iommu.changed.insert(EDU);
        iommu.with_changed.push(WEAK);
    });
    assert_eq!(
        w.rig.call_exact(w.p, call::DMA_ATTACH, [second, device, 0, 0]),
        failed(status::NOT_PERMITTED)
    );
    fake_dma::with(|iommu| assert!(!iommu.attached.contains_key(&WEAK)));
    let log = w.rig.world.log().join("\n");
    assert!(
        log.contains("pci 0000:00:04.0: what its claim rests on changed: its DMA is cut off"),
        "{log}"
    );
    w.rig.check();
}

/// The machine can change under a claim, as when a driver resets its device
/// through the device's own registers: that refuses the attach and no more.
/// An IOMMU that does not confirm still stops the kernel.
#[test]
fn an_attach_of_a_function_that_changed_is_refused() {
    let mut w = world();
    let space = w.space();
    let (device, _) = w.claim(EDU);
    fake_dma::with(|iommu| iommu.changed.insert(EDU));
    w.refused(call::DMA_ATTACH, [space, device, 0, 0], status::NOT_PERMITTED);
    assert!(!fake_dma::with(|iommu| iommu.attached.contains_key(&EDU)));
    assert_eq!(w.rig.scheduler.global().dma.counts.attached, 0);
}

// --- A shared group (`docs/iommu.md` 11.10) ---

/// 00:07.0, a function that may be handed out, and 00:07.2, its sibling.
const SHARED: u32 = 7 << 3;
const SIBLING: u32 = 7 << 3 | 2;
/// Where `SHARED`'s own registers are.
const REGISTERS: u64 = 0xfeb0_0000;

/// `world` with a group of two functions of one device, both marked `SHARED`.
fn sharing() -> World {
    let w = world();
    fake_dma::add_function(SHARED, quality::CONFINED | quality::SHARED, REGISTERS, 4);
    fake_dma::add_function(SIBLING, quality::CONFINED | quality::SHARED, 0xfec0_0000, 1);
    fake_dma::add_group(&[SHARED, SIBLING]);
    w
}

impl World {
    /// `PCI_CLAIM` of `address` by a program that takes `accept`.
    fn claim_accepting(&mut self, address: u32, accept: u64) -> Result<(u64, u64), u64> {
        let slot = self.free_slot();
        let args = [CONTROL, u64::from(address), slot, accept];
        let answer = self.rig.call_exact(self.p, call::PCI_CLAIM, args);
        self.rig.check();
        match answer {
            Outcome::Reply([status::OK, mark, _]) => Ok((slot, mark)),
            Outcome::Reply([status, ..]) => Err(status),
            other => panic!("PCI_CLAIM gave {other:?}"),
        }
    }

    /// The function `SHARED`, claimed and attached: space, function.
    fn shared_attached(&mut self) -> (u64, u64) {
        let space = self.space();
        let (device, _) = self.claim_accepting(SHARED, dma::accept::SHARED).expect("claimed");
        self.ok(call::DMA_ATTACH, [space, device, 0, 0]);
        (space, device)
    }

    /// The `state` word and the four of `PCI_INFO`'s `which`, of the function
    /// at `address`.
    fn info(&mut self, address: u32, which: u64) -> (u64, [u64; 4]) {
        let index = (0..)
            .find(|&index| {
                self.rig.call8(self.p, call::PCI_INFO, [CONTROL, index, 0, 0, 0, 0, 0, 0]);
                let answer = self.rig.answer(self.p);
                assert_eq!(answer[0], status::OK, "no function {address:#x}");
                answer[1] == u64::from(address)
            })
            .unwrap();
        self.rig.call8(self.p, call::PCI_INFO, [CONTROL, index, 0, which, 0, 0, 0, 0]);
        let answer = self.rig.answer(self.p);
        assert_eq!(answer[0], status::OK);
        (answer[3], [answer[4], answer[5], answer[6], answer[7]])
    }

    fn state_of(&mut self, address: u32) -> u64 {
        self.info(address, 0).0
    }
}

#[test]
fn a_shared_function_is_given_only_to_a_program_that_takes_it() {
    let mut w = sharing();
    assert_eq!(w.claim_accepting(SHARED, 0), Err(status::NOT_PERMITTED));
    // A bit that means nothing is refused, with the one that does or without.
    for accept in [2, dma::accept::SHARED | 2, 1 << 63] {
        assert_eq!(w.claim_accepting(SHARED, accept), Err(status::INVALID));
    }
    // Nothing was touched, and the group is still anyone's.
    assert_eq!(fake_dma::take_events(), []);
    assert_eq!(w.state_of(SIBLING), quality::CONFINED | quality::SHARED);
    let (_, mark) = w.claim_accepting(SIBLING, dma::accept::SHARED).expect("claimed");
    assert_eq!(mark, quality::CONFINED | quality::SHARED);
}

#[test]
fn the_claim_of_a_shared_function_holds_the_others_off_for_the_boot() {
    let mut w = sharing();
    assert_eq!(w.info(SHARED, 5).1, [0, 2, 0, 0]);
    let (device, mark) = w.claim_accepting(SHARED, dma::accept::SHARED).expect("claimed");
    assert_eq!(mark, quality::CONFINED | quality::SHARED);
    assert_eq!(w.info(SIBLING, 5).1, [0, 2, 1 << 2, 1 << 0]);
    // A held-off member gets no entry at the IOMMU, ever: only what is
    // attached has one, and a held-off member cannot be claimed to be.
    let space = w.space();
    w.ok(call::DMA_ATTACH, [space, device, 0, 0]);
    assert!(fake_dma::with(|iommu| iommu.attached.contains_key(&SHARED) && !iommu.attached.contains_key(&SIBLING)));
    // A function alone has no group, and nothing past `which` 5 is asked.
    assert_eq!(w.info(EDU, 5).1, [0; 4]);
    assert_eq!(w.state_of(SIBLING), reason::HELD_OFF << quality::REASON_SHIFT);
    let looks = fake_dma::with(|iommu| iommu.looks);
    assert_eq!(w.claim_accepting(SIBLING, dma::accept::SHARED), Err(status::NOT_PERMITTED));
    // The claim that is refused still read the group again.
    assert_eq!(fake_dma::with(|iommu| iommu.looks), looks + 1);
    assert_eq!(w.claim_accepting(SHARED, dma::accept::SHARED), Err(status::FULL));
    assert_eq!(w.rig.ok(w.p, call::DMA_INFO, [device, 0, 0, 0])[1] & quality::SHARED, quality::SHARED);
    let counts = w.rig.scheduler.global().dma.counts;
    assert_eq!((counts.confined, counts.shared), (1, 1));
    // Its holder lets go: it is spent, and the sibling stays off.
    w.ok(call::DELETE, [device, 0, 0, 0]);
    assert_eq!(w.claim_accepting(SIBLING, dma::accept::SHARED), Err(status::NOT_PERMITTED));
    assert_eq!(w.claim_accepting(SHARED, dma::accept::SHARED), Err(status::NOT_PERMITTED));
    assert_eq!(w.info(SIBLING, 5).1, [0, 2, 1 << 2, 0]);
}

#[test]
fn no_window_lies_on_the_registers_of_a_shared_function() {
    let mut w = sharing();
    let (space, device) = w.shared_attached();
    let memory = w.memory(2);
    for at in [REGISTERS, REGISTERS - P, REGISTERS + 3 * P] {
        w.refused(call::DMA_MAP, [space, memory, at, WRITE], status::INVALID);
    }
    w.ok(call::DMA_MAP, [space, memory, REGISTERS - 2 * P, WRITE]);
    w.ok(call::DMA_UNMAP, [space, REGISTERS - 2 * P, 0, 0]);
    w.ok(call::DMA_MAP, [space, memory, REGISTERS + 4 * P, WRITE]);
    // The other order: the window first, in a space nothing is attached to.
    w.ok(call::DELETE, [device, 0, 0, 0]);
    drop(w);
    let mut w = sharing();
    let space = w.space();
    let memory = w.memory(2);
    w.ok(call::DMA_MAP, [space, memory, REGISTERS + P, WRITE]);
    let (device, _) = w.claim_accepting(SHARED, dma::accept::SHARED).expect("claimed");
    w.refused(call::DMA_ATTACH, [space, device, 0, 0], status::INVALID);
    w.ok(call::DMA_UNMAP, [space, REGISTERS + P, 0, 0]);
    w.ok(call::DMA_ATTACH, [space, device, 0, 0]);
    // A function that shares nothing may have a window there.
    let other = w.space();
    w.ok(call::DMA_MAP, [other, memory, 0xfea0_0000, WRITE]);
    let (edu, _) = w.claim(EDU);
    w.ok(call::DMA_ATTACH, [other, edu, 0, 0]);
}

#[test]
fn a_driver_is_cut_off_when_a_claim_finds_its_group_changed() {
    let mut w = sharing();
    let (space, device) = w.shared_attached();
    let memory = w.memory(1);
    w.ok(call::DMA_MAP, [space, memory, 0x10_0000, WRITE]);
    assert!(writes(SHARED, 0x10_0000).is_some());
    fake_dma::with(|iommu| iommu.groups[0].disturbed = true);
    // Nothing watches: it goes on until something reads the group again.
    assert!(writes(SHARED, 0x10_0000).is_some());
    assert_eq!(w.claim_accepting(SIBLING, dma::accept::SHARED), Err(status::NOT_PERMITTED));
    assert!(fake_dma::take_events().iter().any(|e| matches!(e, Event::Detached(SHARED, ..))));
    assert!(writes(SHARED, 0x10_0000).is_none());
    for address in [SHARED, SIBLING] {
        assert_eq!(w.state_of(address) & !quality::CLAIMED, reason::GROUP_CHANGED << quality::REASON_SHIFT);
    }
    w.refused(call::DMA_ATTACH, [space, device, 0, 0], status::NOT_PERMITTED);
    assert!(!fake_dma::with(|iommu| iommu.attached.contains_key(&SHARED)));
    assert_eq!(w.claim_accepting(SIBLING, dma::accept::SHARED), Err(status::NOT_PERMITTED));
    w.ok(call::DELETE, [device, 0, 0, 0]);
    w.ok(call::DELETE, [space, 0, 0, 0]);
}

#[test]
fn an_attach_reads_the_group_again() {
    let mut w = sharing();
    let space = w.space();
    let (device, _) = w.claim_accepting(SHARED, dma::accept::SHARED).expect("claimed");
    fake_dma::with(|iommu| iommu.groups[0].disturbed = true);
    w.refused(call::DMA_ATTACH, [space, device, 0, 0], status::NOT_PERMITTED);
    assert!(!fake_dma::with(|iommu| iommu.attached.contains_key(&SHARED)));
}

#[test]
fn a_group_that_changed_before_the_claim_is_given_to_nobody() {
    let mut w = sharing();
    fake_dma::with(|iommu| iommu.groups[0].disturbed = true);
    assert_eq!(w.claim_accepting(SHARED, dma::accept::SHARED), Err(status::NOT_PERMITTED));
    assert_eq!(w.state_of(SIBLING), reason::GROUP_CHANGED << quality::REASON_SHIFT);
    assert!(!fake_dma::take_events().iter().any(|e| matches!(e, Event::Claimed(_))));
}

#[test]
fn message_takes_only_the_two_kinds_and_checks_before_it_asks_the_machine() {
    let mut w = world();
    let (function, _) = w.claim(EDU);
    let slot = w.free_slot();
    fake_dma::take_events();
    // Anything but 0 and 1 is refused first: before the function is looked
    // up (a bad slot gives the same answer) and before the machine is asked.
    for how in [2, 3, u64::MAX] {
        w.refused(call::MESSAGE, [function, slot, how, 0], status::INVALID);
        w.refused(call::MESSAGE, [7, slot, how, 0], status::INVALID);
    }
    assert_eq!(fake_dma::take_events(), []);
    // Both kinds reach the machine with the choice, and a machine that
    // cannot answers NOT_PERMITTED; the destination slot stays free.
    w.refused(call::MESSAGE, [function, slot, 0, 0], status::NOT_PERMITTED);
    w.refused(call::MESSAGE, [function, slot, 1, 0], status::NOT_PERMITTED);
    assert_eq!(fake_dma::take_events(), [Event::Message(EDU, false), Event::Message(EDU, true)]);
    let d = w.rig.domain(w.p);
    assert!(w.rig.scheduler.capability_of(d, slot).is_none());
    // A destination that is taken is refused before the machine is asked
    // (nothing is programmed for a call that cannot be completed).
    assert_eq!(
        w.rig.call_exact(w.p, call::MESSAGE, [function, function, 1, 0]),
        failed(status::OCCUPIED)
    );
    assert_eq!(fake_dma::take_events(), []);
}

/// A window that cannot be finished is taken back as an unmap is: with a
/// device attached, the unit is told, so that nothing it read of the entries
/// written before the failure outlives the frames (the module's one rule).
#[test]
fn a_window_that_fails_half_way_is_invalidated_when_a_device_is_attached() {
    use crate::dma::{MapError, Space, Window};
    use crate::fake::Fake;
    let mut w = world();
    let budget = w.budget;
    for attached in [true, false] {
        fake_dma::take_events();
        let mut space = Space::<Fake>::new(1, budget).expect("a space");
        if attached {
            space.attach(EDU);
        }
        // Room for the first page's two tables, and not for a second leaf.
        space.set_limit(space.table_count() + 2);
        let window = Window { address: 0x20_0000 - P, object: budget, via: 0, pages: 2, write: true };
        assert_eq!(space.map(window, |page| 0x10_0000 + page * PAGE), Err(MapError::NoMemory));
        assert_eq!(space.window_count(), 0);
        let events = fake_dma::take_events();
        let told: Vec<_> = events.iter().filter(|e| matches!(e, Event::Unmapped(..))).collect();
        if attached {
            assert!(matches!(told[..], [Event::Unmapped(1, at, 1, _)] if *at == 0x20_0000 - P), "{events:?}");
            space.detach();
        } else {
            assert!(told.is_empty(), "{events:?}");
        }
        drop(space);
    }
}

/// A live program that holds a space and a function attaches the device again
/// between any two steps of the `DESTROY` of the budget that pays for the
/// space: refused, or every step would only detach it, for ever.
#[test]
fn a_holder_of_a_space_cannot_keep_its_destroy_going() {
    let mut w = world();
    let sub = w.ok(call::SPLIT, [B, 400, 0, 0])[1];
    let space = w.ok(call::DMA_CREATE, [sub, 0, 0, 0])[1];
    let object = w.rig.object_in(w.p, space).expect("made");
    let (function, _) = w.claim(EDU);
    w.ok(call::DMA_ATTACH, [space, function, 0, 0]);
    let budget = w.rig.budget(300);
    let x = w.rig.spawn(&[], budget);
    let (from, to) = (w.rig.domain(w.p), w.rig.domain(x));
    let theirs = w.rig.scheduler.give(from, space, to, rights::CONTROL);
    let device = w.rig.scheduler.give(from, function, to, rights::CONTROL);
    w.rig.paused = true;
    let p = w.p;
    let mut outcome = w.rig.call(p, call::DESTROY, [sub, 0, 0, 0]);
    let mut steps = 0;
    while outcome == Outcome::Blocked {
        assert!(steps < 60, "the DESTROY does not end");
        let again = w.rig.call(x, call::DMA_ATTACH, [theirs, device, 0, 0]);
        assert!(matches!(again, Outcome::Reply([status::OK | status::GONE | status::OCCUPIED, ..])), "{again:?}");
        outcome = w.rig.step(p);
        steps += 1;
    }
    assert_eq!(outcome, Outcome::Reply([status::OK, 0, 0]));
    assert!(!w.rig.exists(object));
    w.rig.check();
    // The function is free for another space.
    let other = w.ok(call::DMA_CREATE, [B, 0, 0, 0])[1];
    w.ok(call::DMA_ATTACH, [other, function, 0, 0]);
}

/// The same with memory: a live program makes a window of it in a space of
/// its own again between any two steps, each of which would take that away.
#[test]
fn a_holder_of_memory_cannot_keep_its_destroy_going_with_windows() {
    let mut w = world();
    let sub = w.ok(call::SPLIT, [B, 40, 0, 0])[1];
    let memory = w.ok(call::ALLOCATE, [sub, 1, 0, 0])[1];
    let object = w.rig.object_in(w.p, memory).expect("made");
    let budget = w.rig.budget(300);
    let x = w.rig.spawn(&[], budget);
    let theirs = w.rig.scheduler.give(w.rig.domain(w.p), memory, w.rig.domain(x), rights::ALL);
    let space = w.rig.ok(x, call::DMA_CREATE, [B, 0, 0, 0])[1];
    w.rig.ok(x, call::DMA_MAP, [space, theirs, 0x3000, WRITE]);
    w.rig.paused = true;
    let p = w.p;
    let mut outcome = w.rig.call(p, call::DESTROY, [sub, 0, 0, 0]);
    let mut steps = 0;
    while outcome == Outcome::Blocked {
        assert!(steps < 60, "the DESTROY does not end");
        let again = w.rig.call(x, call::DMA_MAP, [space, theirs, 0x3000, WRITE]);
        assert!(matches!(again, Outcome::Reply([status::OK | status::GONE | status::OCCUPIED, ..])), "{again:?}");
        outcome = w.rig.step(p);
        steps += 1;
    }
    assert_eq!(outcome, Outcome::Reply([status::OK, 0, 0]));
    assert!(!w.rig.exists(object));
    w.rig.check();
}

/// No window is made of memory that a `REVOKE` has reached.
#[test]
fn no_window_is_made_of_what_a_revoke_has_reached() {
    let mut w = world();
    let memory = w.ok(call::ALLOCATE, [B, 1, 0, 0])[1];
    let budget = w.rig.budget(300);
    let x = w.rig.spawn(&[], budget);
    let space = w.rig.ok(x, call::DMA_CREATE, [B, 0, 0, 0])[1];
    let lent = super::revoke::reached(&mut w.rig, w.p, memory, x);
    let calls = [(call::DMA_MAP, [space, lent, 0x3000, WRITE, 0, 0, 0, 0])];
    super::revoke::refused_until_broken_off(&mut w.rig, w.p, x, &calls);
}
