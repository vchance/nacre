//! What must hold of anything the loader accepts, whatever the bytes. Shared
//! by the property tests and `fuzz/fuzz_targets/loader.rs`.

use loader::{Limits, PAGE, Plan, Stack, StepKind, parse};
use nacre_core::arch::Arch;
use nacre_core::fake::{Fake, World};
use nacre_core::space::AddressSpace;

/// The kernel maps a page for an empty segment that does not start on one, so
/// it may refuse such an image for sharing a page. The loader ignores it.
fn has_empty_unaligned_segment(image: &[u8]) -> bool {
    let u64_at = |at: usize| u64::from_le_bytes(image[at..at + 8].try_into().unwrap());
    let table = u64_at(32) as usize;
    let count = u16::from_le_bytes([image[56], image[57]]);
    (0..usize::from(count)).any(|i| {
        let h = table + 56 * i;
        image[h..h + 4] == 1u32.to_le_bytes() && u64_at(h + 40) == 0 && u64_at(h + 16) % PAGE != 0
    })
}

fn check_plan(plan: &Plan<'_>, limits: &Limits) {
    let steps: Vec<_> = plan.steps().collect();
    let mut code = false;
    for (i, step) in steps.iter().enumerate() {
        assert!(step.pages >= 1);
        assert_eq!(step.address % PAGE, 0);
        let end = step.address.checked_add(step.pages * PAGE).unwrap();
        assert!(step.address >= limits.user_base && end <= limits.user_end);
        assert!(step.offset + step.data.len() as u64 <= step.size());
        assert!(!(step.access.write() && step.access.execute()));
        // Only bytes that are copied are rewritten, and never code.
        let mut above = 0;
        for (at, _) in step.relocations.iter() {
            assert!(!step.access.execute());
            assert!(at >= above && at + 8 <= step.data.len() as u64);
            above = at + 8;
        }
        // Segments ascend; the stack, last, is clear of them all.
        if step.kind == StepKind::Segment {
            assert!(i == 0 || steps[i - 1].address + steps[i - 1].size() <= step.address);
        } else {
            for other in &steps[..i] {
                assert!(end <= other.address || other.address + other.size() <= step.address);
            }
        }
        code |= step.access.execute() && (step.address..end).contains(&plan.entry());
    }
    assert!(code, "the entry point is not in code");
    assert_eq!(steps.last().unwrap().kind, StepKind::Stack);
}

/// Parses and plans `bytes`. If both succeed, checks the plan, and that the
/// kernel's loader accepts the same image and puts the same bytes in memory.
pub fn check(bytes: &[u8]) {
    let limits = Limits::NACRE;
    let Ok(image) = parse(bytes, Fake::ELF_MACHINE, &limits) else {
        return;
    };
    let plan = Plan::new(&image, Stack::at_default(&limits, 4), &limits);
    if let Ok(plan) = &plan {
        check_plan(plan, &limits);
    }
    // Wherever it may be moved, the same holds of it there.
    for slide in [PAGE, 1 << 21, 1 << 36, limits.user_end - limits.user_base - PAGE, 1 << 63] {
        if let Ok(moved) = image.slid(slide) {
            if let Ok(plan) = Plan::new(&moved, Stack::at_default(&limits, 4), &limits) {
                check_plan(&plan, &limits);
            }
        }
    }
    if has_empty_unaligned_segment(bytes) {
        return;
    }
    let world = World::new(64);
    let mut space = AddressSpace::<Fake>::new().expect("a fresh machine has memory");
    // The pages loaded are the caller's to keep and to free.
    let mut pages = Vec::new();
    match nacre_core::elf::load(bytes, &mut space, |page| pages.push(page)) {
        Ok(entry) => {
            assert_eq!(entry as u64, image.entry());
            let Ok(plan) = &plan else { return };
            for step in plan.steps().filter(|s| s.kind == StepKind::Segment) {
                let mut expected = vec![0; step.size() as usize];
                expected[step.offset as usize..][..step.data.len()].copy_from_slice(step.data);
                let mut got = vec![0; expected.len()];
                assert!(space.read(step.address as usize, &mut got));
                assert_eq!(got, expected);
            }
        }
        // The only reason it may refuse what the loader accepts: the
        // simulated machine is small.
        Err(why) => assert_eq!(why, "out of memory, or segments share a page"),
    }
    drop(space);
    for page in pages {
        nacre_core::frames::release::<Fake>(page);
    }
    drop(world);
}
