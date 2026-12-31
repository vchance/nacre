//! The files a build of the sysroot makes, and of a program with it, joined as
//! the shell joins them. It needs `NACRE_LIB_FILES`, the files with `:`
//! between, the program first (`scripts/lib-needed.py` runs it); without, it
//! says so and passes.

use nacre_linker::{Joined, Library, wire};

const X86: u16 = loader::machine::X86_64;
const SLIDE: u64 = 0x1234_5000;

#[test]
fn what_was_built_is_joined() {
    let Ok(files) = std::env::var("NACRE_LIB_FILES") else {
        println!("NACRE_LIB_FILES is not set: nothing to join");
        return;
    };
    let paths: Vec<&str> = files.split(':').collect();
    let bytes: Vec<Vec<u8>> = paths.iter().map(|path| std::fs::read(path).unwrap()).collect();
    let program = Library::program(&bytes[0], X86).unwrap();
    // The system's are known by their content; here, by their names.
    let libraries: Vec<Joined> = paths[1..]
        .iter()
        .zip(&bytes[1..])
        .map(|(path, bytes)| {
            let shipped = path.ends_with("libc.so.1") || path.ends_with("libm.so.1");
            let library = match shipped {
                true => Library::shipped(bytes, X86).unwrap(),
                false => Library::needing(bytes, X86).unwrap(),
            };
            let name = library.name().unwrap_or(path.rsplit('/').next().unwrap().as_bytes());
            Joined { name, library, shipped }
        })
        .collect();
    let mut at = 0;
    let wiring = wire(&bytes[0], X86, SLIDE, Some(&program), &libraries, |_, _| {
        at += 2 << 30;
        Some((1 << 40) + at)
    });
    let wiring = wiring.unwrap_or_else(|why| {
        let mut line = String::new();
        why.say(&mut line, &libraries, "program").unwrap();
        panic!("{line}")
    });
    println!("{} segments of libraries, {} words of the program's", wiring.pieces.len(), wiring.program.len() / 24);
    let table = wiring.program;
    let image = loader::parse_needing(&bytes[0], X86, &loader::Limits::NACRE).unwrap();
    let image = image.slid(SLIDE).unwrap().with_relocations(&table).unwrap();
    let written: usize = image.segments().map(|s| s.relocations.iter().count()).sum();
    assert_eq!(written * 24, table.len());
}
