//! Every refusal of the design's section 3.4 that stage 1 has, and hostile
//! tables and counts, on libraries made here byte by byte.

use nacre_linker::{Library, exports};

const X86: u16 = loader::machine::X86_64;
const ARM: u16 = loader::machine::AARCH64;

/// Where the parts of the file made here are: constants, code and tables of
/// addresses, a page each, each at the address it has in the file.
const RO: usize = 0x1000;
const RX: usize = 0x2000;
const RW: usize = 0x3000;
const DATA: usize = 0x4000;
const END: usize = 0x5000;

const HASH: usize = RO;
const SYMBOLS: usize = RO + 0x100;
const STRINGS: usize = RO + 0x400;
const RELA: usize = RO + 0x800;
const JMPREL: usize = RO + 0xa00;
const INIT_ARRAY: usize = RW;
const SLOT: usize = RW + 0x100;
const DYNAMIC: usize = RW + 0x800;

#[derive(Clone)]
struct Symbol {
    name: &'static str,
    info: u8,
    section: u16,
    value: u64,
}

fn defined(name: &'static str, value: usize) -> Symbol {
    Symbol { name, info: 0x12, section: 1, value: value as u64 }
}

fn wanted(name: &'static str) -> Symbol {
    Symbol { name, info: 0x10, section: 0, value: 0 }
}

/// What a library is made of. `good` is one that links.
#[derive(Clone)]
struct Make {
    kind: u16,
    machine: u16,
    symbols: Vec<Symbol>,
    /// (where, type, symbol, addend)
    rela: Vec<(u64, u32, u32, u64)>,
    jumps: Vec<(u64, u32, u32, u64)>,
    /// Entries of the dynamic section beyond those of the tables: the names
    /// are offsets into the strings, where `extra` is.
    dynamic: Vec<(u64, u64)>,
    extra: &'static str,
    /// Another program header: (type, address).
    header: Option<(u32, u64)>,
    relro: bool,
    code_flags: u32,
    nchain: Option<u32>,
    /// Bytes beyond those, where they go.
    more: Vec<(usize, Vec<u8>)>,
}

/// x86-64's numbers.
const ABS: u32 = 1;
const COPY: u32 = 5;
const GLOB_DAT: u32 = 6;
const JUMP_SLOT: u32 = 7;
const RELATIVE: u32 = 8;
const DTPMOD: u32 = 16;

const INIT_AT: u64 = RX as u64 + 0x10;

fn good() -> Make {
    Make {
        kind: 3,
        machine: X86,
        symbols: vec![defined("luaopen_it", RX), wanted("lua_pushnumber"), defined("own", RX + 0x20)],
        rela: vec![(INIT_ARRAY as u64, RELATIVE, 0, INIT_AT), (SLOT as u64, GLOB_DAT, 3, 0), (DATA as u64, ABS, 2, 4)],
        jumps: vec![(SLOT as u64 + 8, JUMP_SLOT, 2, 0)],
        dynamic: vec![(25, INIT_ARRAY as u64), (27, 8)],
        extra: "libother.so",
        header: None,
        relro: true,
        code_flags: 5,
        nchain: None,
        more: Vec::new(),
    }
}

fn put(out: &mut [u8], at: usize, bytes: &[u8]) {
    out[at..at + bytes.len()].copy_from_slice(bytes);
}

fn build(make: &Make) -> Vec<u8> {
    let mut out = vec![0; END];
    put(&mut out, 0, b"\x7fELF\x02\x01\x01");
    put(&mut out, 16, &make.kind.to_le_bytes());
    put(&mut out, 18, &make.machine.to_le_bytes());
    put(&mut out, 20, &1u32.to_le_bytes());
    put(&mut out, 32, &64u64.to_le_bytes());
    put(&mut out, 52, &64u16.to_le_bytes());
    put(&mut out, 54, &56u16.to_le_bytes());

    // Strings: a NUL, the extra one, then each symbol's.
    let mut strings = vec![0];
    strings.extend_from_slice(make.extra.as_bytes());
    strings.push(0);
    let mut names = Vec::new();
    for symbol in &make.symbols {
        names.push(strings.len() as u32);
        strings.extend_from_slice(symbol.name.as_bytes());
        strings.push(0);
    }
    put(&mut out, STRINGS, &strings);
    for (i, symbol) in make.symbols.iter().enumerate() {
        let at = SYMBOLS + (i + 1) * 24;
        put(&mut out, at, &names[i].to_le_bytes());
        out[at + 4] = symbol.info;
        put(&mut out, at + 6, &symbol.section.to_le_bytes());
        put(&mut out, at + 8, &symbol.value.to_le_bytes());
    }
    let count = make.symbols.len() as u32 + 1;
    put(&mut out, HASH, &1u32.to_le_bytes());
    put(&mut out, HASH + 4, &make.nchain.unwrap_or(count).to_le_bytes());
    for (table, entries) in [(RELA, &make.rela), (JMPREL, &make.jumps)] {
        for (i, &(target, number, symbol, addend)) in entries.iter().enumerate() {
            put(&mut out, table + i * 24, &target.to_le_bytes());
            put(&mut out, table + i * 24 + 8, &(u64::from(symbol) << 32 | u64::from(number)).to_le_bytes());
            put(&mut out, table + i * 24 + 16, &addend.to_le_bytes());
        }
    }
    let mut dynamic = vec![
        (4, HASH as u64),
        (5, STRINGS as u64),
        (10, strings.len() as u64),
        (6, SYMBOLS as u64),
        (11, 24),
        (7, RELA as u64),
        (8, make.rela.len() as u64 * 24),
        (9, 24),
        (23, JMPREL as u64),
        (2, make.jumps.len() as u64 * 24),
        (20, 7),
    ];
    dynamic.extend_from_slice(&make.dynamic);
    dynamic.push((0, 0));
    for (i, &(tag, value)) in dynamic.iter().enumerate() {
        put(&mut out, DYNAMIC + i * 16, &tag.to_le_bytes());
        put(&mut out, DYNAMIC + i * 16 + 8, &value.to_le_bytes());
    }

    for (at, bytes) in &make.more {
        put(&mut out, *at, bytes);
    }

    // (type, flags, address, size in the file and in memory)
    let mut headers = vec![
        (1u32, 4u32, RO, 0x1000),
        (1, make.code_flags, RX, 0x1000),
        (1, 6, RW, 0x1000),
        (1, 6, DATA, 0x1000),
        (2, 6, DYNAMIC, dynamic.len() * 16),
    ];
    if make.relro {
        headers.push((0x6474_e552, 4, RW, 0x1000));
    }
    if let Some((kind, address)) = make.header {
        headers.push((kind, 4, address as usize, 8));
    }
    put(&mut out, 56, &(headers.len() as u16).to_le_bytes());
    for (i, &(kind, flags, address, size)) in headers.iter().enumerate() {
        let at = 64 + i * 56;
        put(&mut out, at, &kind.to_le_bytes());
        put(&mut out, at + 4, &flags.to_le_bytes());
        for offset in [8, 16, 24] {
            put(&mut out, at + offset, &(address as u64).to_le_bytes());
        }
        put(&mut out, at + 32, &(size as u64).to_le_bytes());
        put(&mut out, at + 40, &(size as u64).to_le_bytes());
    }
    out
}

/// The names of a program: a library made here stands for one, at `slide`.
fn program_image() -> Vec<u8> {
    let mut make = good();
    make.symbols = vec![defined("lua_pushnumber", (128 << 39) + RX + 0x40), wanted("nothing")];
    make.rela = Vec::new();
    make.jumps = Vec::new();
    make.dynamic = Vec::new();
    let mut out = build(&make);
    // A program is linked in program memory.
    let base = 128u64 << 39;
    let count = u16::from_le_bytes([out[56], out[57]]) as usize;
    for i in 0..count {
        let at = 64 + i * 56 + 16;
        let address = u64::from_le_bytes(out[at..at + 8].try_into().unwrap());
        put(&mut out, at, &(address + base).to_le_bytes());
    }
    for i in 0..20 {
        let at = DYNAMIC + i * 16;
        let tag = u64::from_le_bytes(out[at..at + 8].try_into().unwrap());
        if [4, 5, 6, 7, 23].contains(&tag) {
            let value = u64::from_le_bytes(out[at + 8..at + 16].try_into().unwrap());
            put(&mut out, at + 8, &(value + base).to_le_bytes());
        }
    }
    out
}

const SLIDE: u64 = 0x10_0000;
const BASE: u64 = 0x8000_0000_0000;

/// What is said of `make`, joined to the program above: the line, or "linked".
fn said(make: &Make) -> String {
    said_of(&build(make))
}

fn said_of(image: &[u8]) -> String {
    let program = program_image();
    let names = exports(&program, X86, SLIDE).expect("the program's names");
    match Library::parse(image, X86).and_then(|library| library.link(BASE, &names).map(drop)) {
        Ok(()) => "linked".into(),
        Err(why) => {
            let mut line = String::new();
            why.say(&mut line, "lua").unwrap();
            line
        }
    }
}

#[test]
fn a_library_is_linked() {
    let image = build(&good());
    let program = program_image();
    let names = exports(&program, X86, SLIDE).unwrap();
    let theirs = (128u64 << 39) + RX as u64 + 0x40 + SLIDE;
    assert_eq!(names.get(b"lua_pushnumber"), Some(theirs));
    let library = Library::parse(&image, X86).unwrap();
    assert_eq!(library.span(), END as u64);
    assert_eq!(library.pages(), 4);
    let linked = library.link(BASE, &names).unwrap();
    let access: Vec<_> = linked.pieces.iter().map(|p| (p.address - BASE, p.access)).collect();
    use loader::Access::*;
    assert_eq!(
        access,
        [(RO as u64, ReadOnly), (RX as u64, ReadExecute), (RW as u64, ReadOnly), (DATA as u64, ReadWrite)]
    );
    // The start function, a slot bound to the library itself, one to the
    // program, and a pointer in its data.
    assert_eq!(linked.pieces[2].writes, [(0, BASE + INIT_AT), (0x100, BASE + RX as u64 + 0x20), (0x108, theirs)]);
    assert_eq!(linked.pieces[3].writes, [(0, theirs + 4)]);
    assert_eq!(linked.starts, [BASE + INIT_AT]);
    assert_eq!(linked.exports, [(&b"luaopen_it"[..], BASE + RX as u64), (b"own", BASE + RX as u64 + 0x20)]);
}

#[test]
fn a_name_of_its_own_comes_before_the_programs() {
    let mut make = good();
    make.symbols = vec![defined("lua_pushnumber", RX + 0x20), wanted("x"), wanted("y")];
    make.rela = vec![(SLOT as u64, GLOB_DAT, 1, 0)];
    make.jumps = Vec::new();
    make.dynamic = Vec::new();
    let image = build(&make);
    let program = program_image();
    let names = exports(&program, X86, SLIDE).unwrap();
    let linked = Library::parse(&image, X86).unwrap().link(BASE, &names).unwrap();
    assert_eq!(linked.pieces[2].writes, [(0x100, BASE + RX as u64 + 0x20)]);
}

#[test]
fn a_missing_function_is_named() {
    let mut make = good();
    make.symbols[1] = wanted("deflateInit2_");
    assert_eq!(said(&make), "needs the function deflateInit2_, which lua does not have");
    // A weak one is let be.
    make.symbols[1].info = 0x20;
    assert_eq!(said(&make), "linked");
}

#[test]
fn text_relocations_are_refused() {
    let line = "changes its own code (text relocations): build it with -fPIC";
    let mut make = good();
    make.rela.push((RX as u64, RELATIVE, 0, 0));
    assert_eq!(said(&make), line);
    for tag in [(22, 0), (30, 4)] {
        let mut make = good();
        make.dynamic.push(tag);
        assert_eq!(said(&make), line);
    }
}

#[test]
fn thread_local_data_is_refused() {
    let line = "has thread-local data of a kind not taken here: build it with -femulated-tls";
    let mut make = good();
    make.header = Some((7, DATA as u64));
    assert_eq!(said(&make), line);
    let mut make = good();
    make.rela.push((SLOT as u64 + 16, DTPMOD, 0, 0));
    assert_eq!(said(&make), line);
    let mut make = good();
    make.symbols[1].info = 0x16;
    assert_eq!(said(&make), line);
}

#[test]
fn a_needed_library_is_not_there() {
    let mut make = good();
    make.dynamic.push((1, 1));
    assert_eq!(said(&make), "needs libother.so, and no library of that name is here");
}

#[test]
fn what_is_not_taken() {
    let with = |change: fn(&mut Make)| {
        let mut make = good();
        change(&mut make);
        said(&make)
    };
    assert_eq!(with(|m| m.kind = 2), "is not a shared library");
    assert_eq!(with(|m| m.machine = ARM), "is not a library that can be loaded: WrongMachine");
    assert_eq!(with(|m| m.code_flags = 7), "is not a library that can be loaded: WritableAndExecutable");
    assert_eq!(with(|m| m.dynamic.push((0x6fff_fffe, 0))), "is damaged: its symbol versions do not agree");
    assert_eq!(with(|m| m.dynamic.push((13, RX as u64))), "has functions to run when it ends, which are not run here");
    assert_eq!(with(|m| m.rela.push((SLOT as u64 + 16, COPY, 1, 0))), "keeps a copy of another's variable: build it with -fPIC");
    assert_eq!(with(|m| m.rela.push((SLOT as u64 + 16, 37, 0, 0))), "has a relocation of a kind not taken here (37)");
    assert_eq!(with(|m| m.symbols[1].info = 0x1a), "chooses a function when it is loaded (ifunc), which is not taken here");
    assert_eq!(with(|m| m.relro = false), "would keep its table of addresses writable: link it with -z relro -z now");
    assert_eq!(with(|m| m.extra = "NACRE-LIBC-ONCE"), "has a C library of its own inside: link it without one");
}

#[test]
fn hostile_tables_and_counts() {
    let with = |change: fn(&mut Make)| {
        let mut make = good();
        change(&mut make);
        said(&make)
    };
    // More symbols than are taken, and more than the file could hold.
    assert_eq!(with(|m| m.nchain = Some(u32::MAX)), "has too many symbols: 4096 at most are taken");
    assert_eq!(with(|m| m.nchain = Some(4096)), "is damaged: its symbol table is outside the file");
    // Fewer than the relocations name.
    assert_eq!(with(|m| m.nchain = Some(1)), "is damaged: a relocation names a symbol that is not there");
    assert_eq!(with(|m| m.rela.push((u64::MAX - 7, RELATIVE, 0, 0))), "is damaged: a relocation is outside the library's bytes");
    assert_eq!(with(|m| m.rela.push((0, RELATIVE, 0, 0))), "is damaged: a relocation is outside the library's bytes");
    assert_eq!(with(|m| m.rela.push((RO as u64, RELATIVE, 0, 0))), "is damaged: a relocation is of a constant");
    assert_eq!(with(|m| m.rela.push((SLOT as u64 + 1, RELATIVE, 0, 0))), "is damaged: two relocations are of one place");
    assert_eq!(with(|m| m.rela.push((SLOT as u64, RELATIVE, 0, 0))), "is damaged: two relocations are of one place");
    assert_eq!(with(|m| m.symbols[0].value = u64::MAX), "is damaged: a symbol is outside the library");
    assert_eq!(with(|m| m.dynamic[0].1 = END as u64), "is damaged: its start functions are outside the file");
    assert_eq!(with(|m| m.dynamic[1].1 = u64::MAX - 7), "has too many start functions: 256 at most are taken");
    assert_eq!(with(|m| m.rela[0].3 = RO as u64), "is damaged: a start function is not in its code");
    assert_eq!(with(|m| m.dynamic.push((12, u64::MAX))), "is damaged: a start function is not in its code");
    assert_eq!(with(|m| m.dynamic.push((6, 0))), "is damaged: its dynamic section says a thing twice");
}

#[test]
fn a_program_that_lends_nothing() {
    let mut image = program_image();
    // No symbol table.
    for i in 0..20 {
        let at = DYNAMIC + i * 16;
        if image[at..at + 8] == 6u64.to_le_bytes() {
            put(&mut image, at, &21u64.to_le_bytes());
        }
    }
    assert!(exports(&image, X86, 0).unwrap().is_empty());
}

#[test]
fn any_prefix() {
    let image = build(&good());
    for length in 0..image.len() {
        said_of(&image[..length]);
    }
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(4000))]
    #[test]
    fn any_change(changes in proptest::collection::vec((0..END, proptest::num::u8::ANY), 1..24)) {
        let mut image = build(&good());
        for (at, byte) in changes {
            image[at] = byte;
        }
        said_of(&image);
        let _ = exports(&image, X86, 0);
    }

    #[test]
    fn any_word(changes in proptest::collection::vec((0..END / 8, proptest::num::u64::ANY), 1..6)) {
        let mut image = build(&good());
        for (at, word) in changes {
            put(&mut image, at * 8, &word.to_le_bytes());
        }
        said_of(&image);
        let _ = exports(&image, X86, u64::MAX);
    }
}

#[test]
fn two_segments_never_share_a_page() {
    let mut image = build(&good());
    // Code that ends at 0x2800, and data that starts there.
    for offset in [32, 40] {
        put(&mut image, 64 + 56 + offset, &0x800u64.to_le_bytes());
    }
    for offset in [8, 16, 24] {
        put(&mut image, 64 + 2 * 56 + offset, &0x2800u64.to_le_bytes());
    }
    assert_eq!(said_of(&image), "is not a library that can be loaded: Overlap");
}

#[test]
fn a_name_that_is_none() {
    let line = "is damaged: its name is empty, or has a / in it";
    // The name at 0 is the empty one; `extra` starts at 1.
    let mut make = good();
    make.dynamic.push((14, 0));
    assert_eq!(said(&make), line);
    let mut make = good();
    make.extra = "../libc.so";
    make.dynamic.push((14, 1));
    assert_eq!(said(&make), line);
}

#[test]
fn tables_in_the_code_are_said_to_be_there() {
    let line = "keeps its tables in its code: link it with -z separate-code";
    // Each table's tag, moved into the code.
    for tag in [4u64, 5, 6, 7, 23] {
        let mut image = build(&good());
        for i in 0..20 {
            let at = DYNAMIC + i * 16;
            if image[at..at + 8] == tag.to_le_bytes() {
                put(&mut image, at + 8, &(RX as u64 + 0x100).to_le_bytes());
            }
        }
        assert_eq!(said_of(&image), line, "tag {tag}");
    }
}

/// Stage 2: needs, the order of start functions, and versions.
mod needed {
    use super::*;
    use nacre_linker::{Exports, Needed, Refusal, order};

    const VERSYM: usize = RO + 0xc00;
    const VERSIONS: usize = RO + 0xd00;

    fn words(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    /// `good`, whose symbols have `versym`, and which asks for version "V1".
    fn asks(versym: &[u16]) -> Make {
        let mut make = good();
        make.extra = "V1";
        make.more.push((VERSYM, versym.iter().flat_map(|v| v.to_le_bytes()).collect()));
        // One file, one version of it, numbered 2.
        make.more.push((VERSIONS, words(&[1 | 1 << 16, 1, 16, 0, 0, 2 << 16, 1, 0])));
        make.dynamic.extend([(0x6fff_fff0, VERSYM as u64), (0x6fff_fffe, VERSIONS as u64), (0x6fff_ffff, 1)]);
        make
    }

    /// A library that has `lua_pushnumber`, of version "V1" with `versym`.
    fn gives(versym: u16) -> Make {
        let mut make = good();
        make.symbols = vec![defined("lua_pushnumber", RX + 0x40)];
        make.rela = Vec::new();
        make.jumps = Vec::new();
        make.extra = "V1";
        make.more.push((VERSYM, [0, versym].iter().flat_map(|v| v.to_le_bytes()).collect()));
        // One version defined, numbered 2.
        make.more.push((VERSIONS, words(&[1, 2 | 1 << 16, 0, 20, 0, 1, 0])));
        make.dynamic.extend([(0x6fff_fff0, VERSYM as u64), (0x6fff_fffc, VERSIONS as u64), (0x6fff_fffd, 1)]);
        make
    }

    const OTHER: u64 = BASE + 0x1000_0000;

    /// Where `asks`'s call of `lua_pushnumber` is bound with `needed`, and
    /// the program's names.
    fn bound(asks: &Make, others: &[&Exports<'_>]) -> Result<u64, String> {
        let needed: Vec<Needed> = others.iter().map(|&names| Needed { name: b"V1", names, shipped: false }).collect();
        let program = program_image();
        let names = exports(&program, X86, SLIDE).unwrap();
        let image = build(asks);
        let library = Library::needing(&image, X86).unwrap();
        match library.link_in(BASE, &needed, &names) {
            Ok(linked) => Ok(linked.pieces[2].writes.iter().find(|w| w.0 == 0x108).unwrap().1),
            Err(why) => {
                let mut line = String::new();
                why.say(&mut line, "lua").unwrap();
                Err(line)
            }
        }
    }

    #[test]
    fn a_needed_librarys_name_comes_before_the_programs() {
        let other = build(&gives(2));
        let other = Library::needing(&other, X86).unwrap().exports_at(OTHER).unwrap();
        let mut make = good();
        // `own` is in both: a file's own comes first.
        assert_eq!(bound(&make, &[&other]), Ok(OTHER + RX as u64 + 0x40));
        assert_eq!(bound(&make, &[]), Ok((128 << 39) + RX as u64 + 0x40 + SLIDE));
        // `Library::parse` takes none that needs another.
        make.dynamic.push((1, 1));
        let image = build(&make);
        assert!(matches!(Library::parse(&image, X86), Err(Refusal::Needs(b"libother.so"))));
        assert_eq!(Library::needing(&image, X86).unwrap().needs(), [b"libother.so"]);
    }

    #[test]
    fn a_version_asked_for_is_bound_or_refused() {
        // Symbol 2 is `lua_pushnumber`, asked for of version 2.
        let make = asks(&[0, 1, 2, 1]);
        // Neither the default nor the hidden one of its version is missed.
        for versym in [2, 0x8002] {
            let other = build(&gives(versym));
            let other = Library::needing(&other, X86).unwrap().exports_at(OTHER).unwrap();
            assert_eq!(bound(&make, &[&other]), Ok(OTHER + RX as u64 + 0x40), "{versym:#x}");
        }
        // The version is asked of one file: another that has it will not do.
        let image = build(&gives(2));
        let elsewhere = Library::needing(&image, X86).unwrap().exports_at(OTHER).unwrap();
        let (program, image) = (program_image(), build(&make));
        let names = exports(&program, X86, SLIDE).unwrap();
        let needed = [Needed { name: b"another", names: &elsewhere, shipped: false }];
        let linked = Library::needing(&image, X86).unwrap().link_in(BASE, &needed, &names);
        assert!(matches!(linked, Err(Refusal::Version(b"lua_pushnumber", b"V1"))));
        // The program's has no version, and will not do.
        assert_eq!(bound(&make, &[]), Err("needs the name lua_pushnumber of version V1, which nothing it needs has".into()));
        // A hidden one is not found by a reference with no version.
        let hidden = build(&gives(0x8002));
        let hidden = Library::needing(&hidden, X86).unwrap().exports_at(OTHER).unwrap();
        assert_eq!(bound(&good(), &[&hidden]), Ok((128 << 39) + RX as u64 + 0x40 + SLIDE));
    }

    #[test]
    fn hostile_versions() {
        let with = |change: fn(&mut Make)| {
            let mut make = asks(&[0, 1, 2, 1]);
            change(&mut make);
            said(&make)
        };
        let damaged = "is damaged: its symbol versions do not agree";
        // A count past the most.
        assert_eq!(with(|m| m.dynamic.last_mut().unwrap().1 = 1 << 40), "has too many symbol versions: 256 at most are taken");
        // One with no count.
        assert_eq!(
            with(|m| {
                m.dynamic.pop();
            }),
            damaged
        );
        // A version numbered as none.
        assert_eq!(with(|m| m.more[1].1[22] = 1), damaged);
        // A symbol of a version with no name.
        assert_eq!(with(|m| m.more[0].1[4] = 9), "is damaged: a symbol has a version with no name");
        assert_eq!(
            with(|m| m.more[1].1[8..12].copy_from_slice(&[0, 0, 0, 0x80])),
            "is damaged: its symbol versions are outside the file"
        );
    }

    #[test]
    fn more_needed_than_are_taken() {
        let mut make = good();
        make.dynamic.extend([(1, 1); 9]);
        assert_eq!(said(&make), "has too many libraries it needs: 8 at most are taken");
    }

    #[test]
    fn those_needed_start_first_and_circles_are_refused() {
        let libm: [&[u8]; 1] = [b"libc"];
        let app: [&[u8]; 2] = [b"libm", b"libc"];
        let files: [(&[u8], &[&[u8]]); 3] = [(b"app", &app), (b"libm", &libm), (b"libc", &[])];
        assert_eq!(order(&files), Ok(vec![2, 1, 0]));
        let a: [&[u8]; 1] = [b"b"];
        let b: [&[u8]; 1] = [b"a"];
        assert_eq!(order(&[(&b"a"[..], &a[..]), (b"b", &b)]), Err((0, Refusal::Circle(b"b"))));
        assert_eq!(order(&[(&b"a"[..], &b[..])]), Err((0, Refusal::Circle(b"a"))));
        assert_eq!(order(&[(&b"a"[..], &a[..])]), Err((0, Refusal::Needs(b"b"))));
    }
}

/// What the review of stage 2 asked for.
mod wired {
    use super::*;
    use nacre_linker::{Exports, Joined, Needed, wire};

    const OTHER: u64 = BASE + 0x1000_0000;
    const OURS: u64 = BASE + 0x2000_0000;

    /// A library that has `lua_pushnumber` and nothing else.
    fn has_it() -> Vec<u8> {
        let mut make = good();
        make.symbols = vec![defined("lua_pushnumber", RX + 0x40)];
        make.rela = Vec::new();
        make.jumps = Vec::new();
        // No start function, whose word would need a relocation.
        make.dynamic = Vec::new();
        build(&make)
    }

    fn at(image: &[u8], base: u64) -> Exports<'_> {
        Library::needing(image, X86).unwrap().exports_at(base).unwrap()
    }

    /// Where `good`'s call of `lua_pushnumber` is bound with `needed`.
    fn bound(needed: &[(&Exports<'_>, bool)]) -> Result<u64, String> {
        let program = program_image();
        let names = exports(&program, X86, SLIDE).unwrap();
        let image = build(&good());
        let needed: Vec<Needed> =
            needed.iter().map(|&(names, shipped)| Needed { name: b"it", names, shipped }).collect();
        match Library::needing(&image, X86).unwrap().link_in(BASE, &needed, &names) {
            Ok(linked) => Ok(linked.pieces[2].writes.iter().find(|w| w.0 == 0x108).unwrap().1),
            Err(why) => {
                let mut line = String::new();
                why.say(&mut line, "lua").unwrap();
                Err(line)
            }
        }
    }

    #[test]
    fn the_systems_library_comes_first_and_two_others_are_refused() {
        let image = has_it();
        let (other, ours) = (at(&image, OTHER), at(&image, OURS));
        // Named before the system's, it still does not take its place.
        assert_eq!(bound(&[(&other, false), (&ours, true)]), Ok(OURS + RX as u64 + 0x40));
        assert_eq!(
            bound(&[(&other, false), (&ours, false)]),
            Err("needs lua_pushnumber, which two of the libraries it needs have".into())
        );
    }

    #[test]
    fn one_needed_twice_is_needed_once() {
        let mut make = good();
        make.dynamic.extend([(1, 1), (1, 1)]);
        let image = build(&make);
        assert_eq!(Library::needing(&image, X86).unwrap().needs(), [b"libother.so"]);
    }

    fn joined<'a>(name: &'a str, image: &'a [u8], shipped: bool) -> Joined<'a> {
        let library = if shipped { Library::shipped(image, X86) } else { Library::needing(image, X86) };
        Joined { name: name.as_bytes(), library: library.unwrap(), shipped }
    }

    fn said_of_wiring(program: &[u8], libraries: &[Joined<'_>]) -> String {
        let mut at = 0;
        let wired = wire(program, X86, SLIDE, None, libraries, |_, _| {
            at += 2 << 30;
            Some(BASE + at)
        });
        match wired {
            Ok(_) => "wired".into(),
            Err(why) => {
                let mut line = String::new();
                why.say(&mut line, libraries, "lua").unwrap();
                line
            }
        }
    }

    #[test]
    fn a_program_with_a_c_library_takes_none_of_the_systems() {
        let library = has_it();
        let mut program = program_image();
        program.extend_from_slice(b"NACRE-LIBC-ONCE");
        assert_eq!(
            said_of_wiring(&program, &[joined("libc.so.1", &library, true)]),
            "lua has its own C library: it takes none of the system's"
        );
        assert_eq!(said_of_wiring(&program, &[joined("libz.so", &library, false)]), "wired");
        assert_eq!(said_of_wiring(&program_image(), &[joined("libc.so.1", &library, true)]), "wired");
    }

    #[test]
    fn a_missing_function_names_where_it_was_looked_for() {
        let other = has_it();
        let mut make = good();
        make.dynamic.push((1, 1));
        make.symbols[1] = wanted("deflateInit2_");
        let image = build(&make);
        assert_eq!(
            said_of_wiring(&program_image(), &[joined("it", &image, false), joined("libother.so", &other, false)]),
            "it needs the function deflateInit2_, which none of libother.so has, nor lua"
        );
    }
}

/// The seeds of the `linker` fuzz target (`fuzz/corpus/linker`): its first byte
/// says what to do with the rest (`fuzz/fuzz_targets/linker.rs`), and the rest is
/// a file the checks accept, which the fuzzer then changes. Without them it never
/// got past the first check of a file (coverage 37 to 38 in 98 million runs).
/// Run by hand: `NACRE_FUZZ_SEEDS=dir cargo test -p nacre-linker --test link -- --ignored seeds`.
#[test]
#[ignore]
fn seeds() {
    let Ok(dir) = std::env::var("NACRE_FUZZ_SEEDS") else {
        println!("NACRE_FUZZ_SEEDS is not set: no seeds written");
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let library = build(&good());
    let program = program_image();
    let mut plain = good();
    plain.relro = false;
    plain.symbols.truncate(1);
    // One flag byte for each way the target reads the file: as a library, one
    // that needs others, one that is the system's; with a second library, and
    // the file read as the program as well (bit 1: the same file twice).
    for (name, flags, bytes) in [
        ("library", 0b0000_0010u8, &library),
        ("needing", 0b0000_0110, &library),
        ("shipped", 0b0001_1010, &library),
        ("two", 0b0010_0110, &library),
        ("program", 0b0000_0010, &program),
        ("plain", 0b0000_0110, &build(&plain)),
    ] {
        let mut out = vec![flags];
        out.extend_from_slice(bytes);
        std::fs::write(std::path::Path::new(&dir).join(name), out).unwrap();
    }
}
