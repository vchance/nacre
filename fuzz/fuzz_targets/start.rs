//! Feeds the start block's parser arbitrary bytes (`docs/design-posix.md`
//! 4.2). It must return and never panic; what it accepts is walked, and
//! writing it again gives a block that reads the same.
//!
//! Run with `cargo +nightly fuzz run start` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_start::{Handle, Libraries, Library, MAGIC, MOST, VERSION, WITH_LIBRARIES, WITH_OUTPUT, parse, write_with};

fuzz_target!(|data: &[u8]| {
    // The same bytes as a program file: what `run` tells of it must not panic (part 3, `nacre_start::wasm`).
    if let nacre_start::wasm::File::Compiled(made) = nacre_start::wasm::classify(data) {
        let _ = made.fits().map_err(|why| why.to_string());
    }
    // A stranger's core module is read for its `_start` and a kept copy is asked its kind: neither may panic.
    let _ = nacre_start::wasm::module_exports_start(data);
    let _ = nacre_start::wasm::copy_is_of_kind(data, data.first().is_some_and(|byte| byte & 1 == 1));
    let mut block = data.to_vec();
    // Most random bytes fail the first checks: the first byte says whether to
    // get past them.
    if block.len() >= 40 && block[0] & 1 == 1 {
        let total = block.len() as u32;
        block[..8].copy_from_slice(&MAGIC.to_le_bytes());
        let version = match block[0] >> 1 & 3 {
            0 => VERSION,
            1 => WITH_LIBRARIES,
            _ => WITH_OUTPUT,
        };
        block[8..12].copy_from_slice(&version.to_le_bytes());
        block[12..16].copy_from_slice(&total.to_le_bytes());
    }
    let Ok(start) = parse(&block) else { return };
    let argv: Vec<&[u8]> = start.args().collect();
    let envp: Vec<&[u8]> = start.env().collect();
    let handles: Vec<Handle<'_>> = start.handles().collect();
    let names: Vec<&[u8]> = start.libraries().collect();
    let exports: Vec<Vec<(&[u8], u64)>> = (0..names.len()).map(|i| start.exports(i).collect()).collect();
    let starts: Vec<u64> = start.starts().collect();
    // Libraries may share exports, which written again are each one's own.
    if exports.iter().map(Vec::len).sum::<usize>() > MOST {
        return;
    }
    let mapped: Vec<Library<'_>> =
        names.iter().zip(&exports).map(|(&name, exports)| Library { name, exports }).collect();
    let libraries = Libraries { mapped: &mapped, starts: &starts };
    // Accepted strings may share bytes, so what is written again may be
    // longer than what was read, and not fit.
    let mut out = vec![0; MOST];
    if let Ok(n) = write_with(&mut out, &argv, &envp, &handles, start.status_address(), &libraries) {
        let again = parse(&out[..n]).expect("what was written does not read");
        assert!(again.args().eq(argv.iter().copied()));
        assert!(again.env().eq(envp.iter().copied()));
        assert!(again.handles().eq(handles.iter().copied()));
        assert!(again.libraries().eq(names.iter().copied()));
        assert!((0..names.len()).all(|i| again.exports(i).eq(exports[i].iter().copied())));
        assert!(again.starts().eq(starts.iter().copied()));
    }
});
