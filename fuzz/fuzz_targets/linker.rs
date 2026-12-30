//! Feeds the linker arbitrary bytes, as a library, alone or needing one with its own
//! names, and as a program that lends its names or needs libraries (`docs/design-shared-libraries.md`). It must return and never
//! panic, and what it accepts must be what it says: pieces that do not overlap,
//! writes inside them, start functions in code.
//!
//! Run with `cargo +nightly fuzz run linker` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use loader::{Access, PAGE, machine};
use nacre_linker::{Library, Refusal, exports, order};

const BASE: u64 = 1 << 40;

fuzz_target!(|data: &[u8]| {
    let Some((&first, rest)) = data.split_first() else { return };
    let machine = if first & 1 == 0 { machine::X86_64 } else { machine::AARCH64 };
    // The two files: the bytes cut in two, or the same one twice.
    let cut = if first & 2 == 0 { rest.len() / 2 } else { 0 };
    let (program, image) = if cut == 0 { (rest, rest) } else { rest.split_at(cut) };
    let Ok(names) = exports(program, machine, u64::from(first) << 32) else { return };
    // The bytes as a program that needs libraries, and what it writes into
    // itself as the loader takes it.
    let slide = u64::from(first) << 12;
    if let Ok(found) = Library::program(program, machine) {
        let _ = order(&[(&b""[..], found.needs())]);
        if let Ok(linked) = found.link_in(slide, &[], &names)
            && let Ok(loaded) = loader::parse_needing(program, machine, &loader::Limits::NACRE)
            && let Ok(loaded) = loaded.slid(slide)
        {
            let table = linked.relocations(slide);
            if let Ok(loaded) = loaded.with_relocations(&table) {
                let written: usize = loaded.segments().map(|s| s.relocations.iter().count()).sum();
                assert!(written * 24 <= table.len());
            }
        }
    }
    let read = [Library::parse, Library::needing, Library::shipped][usize::from(first >> 2) % 3];
    let library = match read(image, machine) {
        Ok(library) => library,
        Err(why) => return say(why),
    };
    let _ = order(&[(library.name().unwrap_or(b"it"), library.needs())]);
    // Itself as what it needs, at another place.
    let Ok(theirs) = library.exports_at(BASE << 1) else { return };
    let linked = match library.link_in(BASE, &[&theirs], &names) {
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
