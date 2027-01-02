//! Feeds a console arbitrary messages and typed bytes: it must never panic,
//! must accept only canonical messages, and must keep its buffers bounded.
//!
//! Run with `cargo +nightly fuzz run console` from the repository root.
#![no_main]

#[path = "../../console/tests/common/invariants.rs"]
mod invariants;

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    invariants::decoding(&invariants::message(data));
    invariants::session(data);
    invariants::keyboard(data);
    invariants::terminal(data);
    invariants::picture(data);
    invariants::windows(data);
});
