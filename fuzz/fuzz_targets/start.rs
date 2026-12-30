//! Feeds the start block's parser arbitrary bytes (`docs/design-posix.md`
//! 4.2). It must return and never panic; what it accepts is walked, and
//! writing it again gives a block that reads the same.
//!
//! Run with `cargo +nightly fuzz run start` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_start::{Handle, MAGIC, MOST, VERSION, parse, write};

fuzz_target!(|data: &[u8]| {
    let mut block = data.to_vec();
    // Most random bytes fail the first checks: the first byte says whether to
    // get past them.
    if block.len() >= 40 && block[0] & 1 == 1 {
        let total = block.len() as u32;
        block[..8].copy_from_slice(&MAGIC.to_le_bytes());
        block[8..12].copy_from_slice(&VERSION.to_le_bytes());
        block[12..16].copy_from_slice(&total.to_le_bytes());
    }
    let Ok(start) = parse(&block) else { return };
    let argv: Vec<&[u8]> = start.args().collect();
    let envp: Vec<&[u8]> = start.env().collect();
    let handles: Vec<Handle<'_>> = start.handles().collect();
    // Accepted strings may share bytes, so what is written again may be
    // longer than what was read, and not fit.
    let mut out = vec![0; MOST];
    if let Ok(n) = write(&mut out, &argv, &envp, &handles, start.status_address()) {
        let again = parse(&out[..n]).expect("what was written does not read");
        assert!(again.args().eq(argv.iter().copied()));
        assert!(again.env().eq(envp.iter().copied()));
        assert!(again.handles().eq(handles.iter().copied()));
    }
});
