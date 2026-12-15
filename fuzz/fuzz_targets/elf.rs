//! Feeds the ELF loader arbitrary bytes. It must return, with an error or not,
//! never panic, and the address space must give back every frame it took.
//!
//! Run with `cargo +nightly fuzz run elf` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_core::arch::Arch;
use nacre_core::elf::load;
use nacre_core::fake::{Fake, World};
use nacre_core::space::AddressSpace;

fuzz_target!(|data: &[u8]| {
    let mut image = data.to_vec();
    // Most random bytes fail the first check. The first byte says whether to
    // get past it, so the program headers are reached too.
    if image.len() >= 64 && image[0] & 1 == 1 {
        image[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        image[16..18].copy_from_slice(&2u16.to_le_bytes());
        image[18..20].copy_from_slice(&Fake::ELF_MACHINE.to_le_bytes());
    }
    let world = World::new(64);
    let mut space = AddressSpace::<Fake>::new().expect("a fresh machine has memory");
    let mut pages = Vec::new();
    let _ = load(&image, &mut space, |frame| pages.push(frame));
    drop(space);
    for frame in pages {
        Fake::frames().free(frame);
    }
    assert_eq!(world.free_count(), world.total(), "frames leaked");
});
