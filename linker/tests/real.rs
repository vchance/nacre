//! The files a build of the sysroot makes, and of a program with it, joined as
//! the shell joins them. It needs `NACRE_LIB_FILES`, the files with `:`
//! between, the program first (`scripts/lib-needed.py` runs it); without, it
//! says so and passes.

use nacre_linker::{Exports, Library, order};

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
    let libraries: Vec<Library> = paths[1..]
        .iter()
        .zip(&bytes[1..])
        .map(|(path, bytes)| match path.ends_with("libc.so.1") {
            true => Library::shipped(bytes, X86).unwrap(),
            false => Library::needing(bytes, X86).unwrap(),
        })
        .collect();
    let names: Vec<&[u8]> = paths[1..]
        .iter()
        .zip(&libraries)
        .map(|(path, l)| l.name().unwrap_or(path.rsplit('/').next().unwrap().as_bytes()))
        .collect();
    let mut needs: Vec<(&[u8], &[&[u8]])> = vec![(b"", program.needs())];
    needs.extend(names.iter().zip(&libraries).map(|(&name, l)| (name, l.needs())));
    let started = order(&needs).unwrap();
    assert_eq!(started.len(), needs.len());
    let lent = nacre_linker::exports(&bytes[0], X86, SLIDE).unwrap();
    let base = |n: usize| (1 << 40) + n as u64 * (2 << 30);
    let theirs: Vec<Exports> = libraries.iter().enumerate().map(|(n, l)| l.exports_at(base(n)).unwrap()).collect();
    let needed = |wanted: &[&[u8]]| -> Vec<&Exports> {
        wanted.iter().map(|&w| &theirs[names.iter().position(|&n| n == w).unwrap()]).collect()
    };
    for (n, library) in libraries.iter().enumerate() {
        let linked = library.link_in(base(n), &needed(library.needs()), &lent).unwrap();
        println!(
            "{}: {} segments, {} pages, {} names, {} start functions",
            paths[n + 1],
            linked.pieces.len(),
            library.pages(),
            linked.exports.len(),
            linked.starts.len()
        );
    }
    let linked = program.link_in(SLIDE, &needed(program.needs()), &Exports::default()).unwrap();
    let table = linked.relocations(SLIDE);
    let image = loader::parse_needing(&bytes[0], X86, &loader::Limits::NACRE).unwrap();
    let image = image.slid(SLIDE).unwrap().with_relocations(&table).unwrap();
    let written: usize = image.segments().map(|s| s.relocations.iter().count()).sum();
    assert_eq!(written * 24, table.len());
    // What the program writes into itself is what it was linked to be given.
    let expected: Vec<(u64, u64)> = linked
        .pieces
        .iter()
        .flat_map(|p| p.writes.iter().map(|&(at, value)| (p.address + p.offset + at, value)))
        .collect();
    let got: Vec<(u64, u64)> = image
        .segments()
        .flat_map(|s| s.relocations.iter().map(move |(at, value)| (s.address + at, value)).collect::<Vec<_>>())
        .collect();
    assert_eq!(got, expected);
}
