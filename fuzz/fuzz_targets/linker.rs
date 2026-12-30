//! Feeds the linker arbitrary bytes, as a library and as a program that lends
//! its names (`docs/design-shared-libraries.md`). It must return and never
//! panic, and what it accepts must be what it says: pieces that do not overlap,
//! writes inside them, start functions in code.
//!
//! Run with `cargo +nightly fuzz run linker` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use loader::{Access, PAGE, machine};
use nacre_linker::{Library, Refusal, exports};

const BASE: u64 = 1 << 40;

fuzz_target!(|data: &[u8]| {
    let Some((&first, rest)) = data.split_first() else { return };
    let machine = if first & 1 == 0 { machine::X86_64 } else { machine::AARCH64 };
    // The two files: the bytes cut in two, or the same one twice.
    let cut = if first & 2 == 0 { rest.len() / 2 } else { 0 };
    let (program, image) = if cut == 0 { (rest, rest) } else { rest.split_at(cut) };
    let Ok(names) = exports(program, machine, u64::from(first) << 32) else { return };
    let library = match Library::parse(image, machine) {
        Ok(library) => library,
        Err(why) => return say(why),
    };
    let linked = match library.link(BASE, &names) {
        Ok(linked) => linked,
        Err(why) => return say(why),
    };
    let mut above = BASE;
    for piece in &linked.pieces {
        assert!(piece.address.is_multiple_of(PAGE) && piece.address >= above);
        above = piece.address + piece.pages * PAGE;
        assert!(piece.offset + piece.data.len() as u64 <= piece.pages * PAGE);
        for &(at, _) in &piece.writes {
            assert!(at + 8 <= piece.data.len() as u64);
            assert!(piece.access != Access::ReadExecute);
        }
    }
    assert!(above <= BASE + library.span());
    assert!(linked.starts.iter().all(|at| linked.pieces.iter().any(|p| {
        p.access == Access::ReadExecute && (p.address..p.address + p.pages * PAGE).contains(at)
    })));
});

fn say(why: Refusal<'_>) {
    let mut line = String::new();
    let _ = why.say(&mut line, "program");
}
