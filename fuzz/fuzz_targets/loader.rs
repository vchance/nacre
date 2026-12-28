//! Feeds the user-space loader arbitrary bytes. It must return, never panic,
//! and whatever it accepts must keep the invariants: inside program memory,
//! no overlap, nothing writable and executable, and the kernel's loader agrees
//! on what goes where.
//!
//! Run with `cargo +nightly fuzz run loader` from the repository root.
#![no_main]

#[path = "../../loader/tests/common/invariants.rs"]
mod invariants;

use libfuzzer_sys::fuzz_target;
use nacre_core::arch::Arch;
use nacre_core::fake::Fake;

fuzz_target!(|data: &[u8]| {
    let mut image = data.to_vec();
    // Most random bytes fail the first checks. The first byte says whether to
    // get past them, so the program headers are reached too.
    if image.len() >= 64 && image[0] & 1 == 1 {
        image[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        // The second bit: position independent, with relocations to look at.
        let kind: u16 = if image[0] & 2 == 0 { 2 } else { 3 };
        image[16..18].copy_from_slice(&kind.to_le_bytes());
        image[18..20].copy_from_slice(&Fake::ELF_MACHINE.to_le_bytes());
        image[20..24].copy_from_slice(&1u32.to_le_bytes());
        image[52..54].copy_from_slice(&64u16.to_le_bytes());
        image[54..56].copy_from_slice(&56u16.to_le_bytes());
    }
    invariants::check(&image);
});
