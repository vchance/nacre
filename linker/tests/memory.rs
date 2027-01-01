//! What joining costs the shell, counted by the allocator. The shell has 16 MiB
//! for everything on a small machine (`user::link::shell::PAGES`; a program
//! file may be 8 MiB, and what it makes this crate collect is bounded whatever
//! its size): with a program file of 4 MiB,
//! 4 MiB of libraries and 4 MiB of files handed over, and the 2 MiB it splits
//! off for the program, what is left beside its own image is little over 1 MiB,
//! and a shell that runs out of it panics. So the files are bounded by what
//! they make this crate collect, and this is the worst of them: each file at
//! its own limits, and, since stage 2 wires them all at once, the program and
//! its libraries at their limits together.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

use nacre_linker::{
    Joined, Library, PARSE_ROOM, RELOCATIONS_MOST, RELOCATIONS_TOGETHER, Refusal, STARTS_MOST, SYMBOLS_MOST, SYMBOLS_TOGETHER,
    VERSIONS_MOST, VERSIONS_TOGETHER, exports, room, wire,
};

/// The programs' heap, which rounds a block up to its class or its pages and
/// cannot give every free byte to every request.
#[path = "../../rt/src/blocks.rs"]
#[allow(dead_code)]
mod blocks;

use blocks::{Blocks, PAGE};

const ARENA: usize = 64 << 20;

/// While a measurement runs, allocations come from a `Blocks` over an arena,
/// which grows by the pages asked for and no more: what a shell at the end of
/// its budget does.
struct Measured;

static IN: AtomicBool = AtomicBool::new(false);
static BASE_AT: AtomicUsize = AtomicUsize::new(0);
static LOCK: Mutex<Option<Heap>> = Mutex::new(None);

struct Heap(Blocks);
// SAFETY: reached under the lock alone.
unsafe impl Send for Heap {}

fn ours(at: *mut u8) -> bool {
    let base = BASE_AT.load(Relaxed);
    base != 0 && (base..base + ARENA).contains(&(at as usize))
}

// SAFETY: blocks of `Blocks` over memory that is ours, or `System`'s.
unsafe impl GlobalAlloc for Measured {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if !IN.load(Relaxed) {
            // SAFETY: the caller's.
            return unsafe { System.alloc(layout) };
        }
        let mut held = LOCK.lock().unwrap();
        let heap = &mut held.as_mut().unwrap().0;
        heap.allocate(layout, &mut |blocks, bytes| {
            let bytes = bytes.next_multiple_of(PAGE);
            let fits = blocks.end() + bytes <= BASE_AT.load(Relaxed) + ARENA;
            if fits {
                // SAFETY: in the arena, which nothing else uses.
                unsafe { blocks.mapped(bytes) };
            }
            fits
        })
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        if !ours(at) {
            // SAFETY: the caller's.
            return unsafe { System.dealloc(at, layout) };
        }
        if let Some(heap) = LOCK.lock().unwrap().as_mut() {
            // SAFETY: the caller's: of this heap and this layout.
            unsafe { heap.0.free(at, layout) };
        }
    }
}

#[global_allocator]
static MEASURED: Measured = Measured;

/// The most that joining may take.
const MOST: usize = 1 << 20;
/// The most that wiring a program and its libraries may take, at the limits
/// they have together.
const MOST_TOGETHER: usize = 1100 << 10;

const X86: u16 = loader::machine::X86_64;
const PROGRAM: u64 = 128 << 39;

/// A file at `base` with `symbols` symbols, named `s<n>`, those below
/// `defined` with a value in its code; `relocations` of them in a table of
/// slots; `starts` start functions. `jumps` names the same table twice.
fn file(base: u64, symbols: usize, defined: usize, relocations: usize, starts: usize, jumps: bool) -> Vec<u8> {
    versioned(base, symbols, defined, relocations, starts, jumps, 0)
}

/// [`file`] that defines `versions` symbol versions, which its names have in
/// turn.
fn versioned(
    base: u64,
    symbols: usize,
    defined: usize,
    relocations: usize,
    starts: usize,
    jumps: bool,
    versions: usize,
) -> Vec<u8> {
    let page = |n: usize| n.next_multiple_of(0x1000);
    let hash = 0x1000;
    let table = hash + 8;
    let strings = table + symbols * 24;
    let strings_size = 1 + symbols * 8;
    let rela = (strings + strings_size).next_multiple_of(8);
    let versym = rela + relocations * 24;
    let verdef = (versym + symbols * 2).next_multiple_of(8);
    // An entry, its name's record and the name.
    let names = verdef + versions * 28;
    let code = page(names + versions * 8);
    let data = code + 0x1000;
    let slots = data + starts * 8;
    let dynamic = slots + relocations * 8;
    let end = page(dynamic + 24 * 16);
    let mut out = vec![0; end];
    let put = |out: &mut Vec<u8>, at: usize, bytes: &[u8]| out[at..at + bytes.len()].copy_from_slice(bytes);
    let word = |out: &mut Vec<u8>, at: usize, value: u64| out[at..at + 8].copy_from_slice(&value.to_le_bytes());
    put(&mut out, 0, b"\x7fELF\x02\x01\x01");
    put(&mut out, 16, &3u16.to_le_bytes());
    put(&mut out, 18, &X86.to_le_bytes());
    put(&mut out, 20, &1u32.to_le_bytes());
    word(&mut out, 32, 64);
    put(&mut out, 52, &64u16.to_le_bytes());
    put(&mut out, 54, &56u16.to_le_bytes());
    put(&mut out, hash + 4, &(symbols as u32).to_le_bytes());
    for i in 1..symbols {
        let name = 1 + (i - 1) * 8;
        put(&mut out, strings + name, format!("s{i:06}").as_bytes());
        put(&mut out, table + i * 24, &(name as u32).to_le_bytes());
        out[table + i * 24 + 4] = 0x12;
        if i < defined {
            put(&mut out, table + i * 24 + 6, &1u16.to_le_bytes());
            word(&mut out, table + i * 24 + 8, base + code as u64);
        }
    }
    for i in 0..relocations {
        if i < starts {
            // A start function's word, which is relative to the base.
            word(&mut out, rela + i * 24, base + (data + i * 8) as u64);
            word(&mut out, rela + i * 24 + 8, 8);
            word(&mut out, rela + i * 24 + 16, code as u64);
        } else {
            let symbol = 1 + i % (symbols - 1);
            word(&mut out, rela + i * 24, base + (slots + i * 8) as u64);
            word(&mut out, rela + i * 24 + 8, (symbol as u64) << 32 | 6);
        }
    }
    for i in 0..starts {
        word(&mut out, data + i * 8, base + code as u64);
    }
    for v in 0..versions {
        let at = verdef + v * 28;
        put(&mut out, at + 4, &(v as u16 + 2).to_le_bytes());
        put(&mut out, at + 12, &20u32.to_le_bytes());
        put(&mut out, at + 16, &28u32.to_le_bytes());
        put(&mut out, at + 20, &((names + v * 8 - strings) as u32).to_le_bytes());
        put(&mut out, names + v * 8, format!("V{v:05}").as_bytes());
    }
    for i in 1..symbols {
        let number = if versions == 0 || i >= defined { 1 } else { 2 + (i % versions) as u16 };
        put(&mut out, versym + i * 2, &number.to_le_bytes());
    }
    let mut tags = vec![
        (4, base + hash as u64),
        (5, base + strings as u64),
        (10, if versions == 0 { strings_size } else { names + versions * 8 - strings } as u64),
        (6, base + table as u64),
        (11, 24),
        (7, base + rela as u64),
        (8, relocations as u64 * 24),
        (9, 24),
    ];
    if versions > 0 {
        tags.extend([(0x6fff_fff0, base + versym as u64), (0x6fff_fffc, base + verdef as u64), (0x6fff_fffd, versions as u64)]);
    }
    if jumps {
        tags.extend([(23, base + rela as u64), (2, relocations as u64 * 24), (20, 7)]);
    }
    if starts > 0 {
        tags.extend([(25, base + data as u64), (27, starts as u64 * 8)]);
    }
    for (i, (tag, value)) in tags.iter().enumerate() {
        word(&mut out, dynamic + i * 16, *tag);
        word(&mut out, dynamic + i * 16 + 8, *value);
    }
    let headers = [
        (1u32, 4u32, hash, code - hash),
        (1, 5, code, 0x1000),
        (1, 6, data, end - data),
        (2, 6, dynamic, tags.len() * 16 + 16),
        (0x6474_e552, 4, data, end - data),
    ];
    put(&mut out, 56, &(headers.len() as u16).to_le_bytes());
    for (i, &(kind, flags, address, size)) in headers.iter().enumerate() {
        let at = 64 + i * 56;
        put(&mut out, at, &kind.to_le_bytes());
        put(&mut out, at + 4, &flags.to_le_bytes());
        word(&mut out, at + 8, address as u64);
        word(&mut out, at + 16, base + address as u64);
        word(&mut out, at + 32, size as u64);
        word(&mut out, at + 40, size as u64);
    }
    out
}

/// The bytes of a fresh heap that `work` needs.
fn peak(work: impl FnOnce()) -> usize {
    let mut base = BASE_AT.load(Relaxed);
    if base == 0 {
        // SAFETY: a size that is not zero.
        base = unsafe { System.alloc(Layout::from_size_align(ARENA, PAGE).unwrap()) } as usize;
        BASE_AT.store(base, Relaxed);
    }
    *LOCK.lock().unwrap() = Some(Heap(Blocks::new(base)));
    IN.store(true, Relaxed);
    work();
    IN.store(false, Relaxed);
    LOCK.lock().unwrap().as_ref().unwrap().0.end() - base
}

/// One test: the counts are the process's.
#[test]
fn what_joining_takes() {
    let program = file(PROGRAM, SYMBOLS_MOST, SYMBOLS_MOST, 0, 0, false);
    // Half its names are its own, to lend, and half the program's.
    let library = file(0, SYMBOLS_MOST, SYMBOLS_MOST / 2, RELOCATIONS_MOST, STARTS_MOST, false);

    // As the shell does it: every library checked, then, for the start, each
    // joined, its names and start functions kept until the block is written.
    let used = peak(|| {
        let lent = exports(&program, X86, 0).ok().unwrap();
        for _ in 0..4 {
            let linked = Library::parse(&library, X86).unwrap().link(1 << 40, &lent).unwrap();
            assert_eq!(linked.exports.len(), SYMBOLS_MOST / 2 - 1);
            assert_eq!(linked.starts.len(), STARTS_MOST);
        }
        drop(lent);
        let lent = exports(&program, X86, 0).ok().unwrap();
        let mut kept = Vec::new();
        for _ in 0..2 {
            let linked = Library::parse(&library, X86).unwrap().link(1 << 40, &lent).unwrap();
            kept.push((linked.exports, linked.starts));
        }
    });
    println!("joining the worst that is taken: {used} bytes");
    assert!(used <= MOST, "{used}");

    // What is beyond a limit is refused before anything is collected for it.
    let refused = |image: &[u8], why: &str| {
        let mut line = String::new();
        let used = peak(|| match Library::parse(image, X86) {
            Ok(_) => line.push_str("taken"),
            Err(refusal) => refusal.say(&mut line, "lua").unwrap(),
        });
        assert!(line.contains(why), "{line}");
        assert!(used < 64 << 10, "{used}");
    };
    refused(&file(0, 8, 8, 170_000, 0, true), "too many relocations");
    refused(&file(0, 8, 8, RELOCATIONS_MOST + 1, 0, false), "too many relocations");
    refused(&file(0, 140_000, 140_000, 0, 0, false), "too many symbols");
    refused(&file(0, SYMBOLS_MOST + 1, 8, 0, 0, false), "too many symbols");
    refused(&file(0, 8, 8, 0, STARTS_MOST + 1, false), "too many start functions");
    refused(&file(0, 8, 8, 4, 0, true), "relocation tables overlap");

    // And a program that lends more than is taken.
    let big = file(PROGRAM, 140_000, 140_000, 0, 0, false);
    let used = peak(|| assert!(matches!(exports(&big, X86, 0), Err(Refusal::TooMany(_, _)))));
    assert!(used < 64 << 10, "{used}");

    together();
    looking();
    the_list();
    translations();
    parsing();
}

/// What the shell does of a program before it asks for the room to join it:
/// what it needs, and whether it lends.
fn looking() {
    for (symbols, relocations) in [(SYMBOLS_MOST, RELOCATIONS_MOST), (SYMBOLS_TOGETHER, RELOCATIONS_TOGETHER)] {
        let program = versioned(PROGRAM, symbols.min(SYMBOLS_MOST), 8, relocations.min(RELOCATIONS_MOST), 0, false, VERSIONS_MOST);
        let lender = file(PROGRAM, SYMBOLS_MOST, SYMBOLS_MOST, 0, 0, false);
        let used = peak(|| {
            let _ = Library::program(&program, X86).map(|p| p.needs().to_vec());
            assert!(nacre_linker::lends(&lender, X86));
        });
        println!("looking at a program: {used} bytes");
        assert!(used <= nacre_linker::LOOK_ROOM, "{used}");
    }
}

/// What the owner's list takes at its fullest, as `library remove` handles it,
/// which holds the most of it at once.
fn the_list() {
    use nacre_linker::list::{self, Kind, List, Program};
    let hash = |n: usize| list::hash(&n.to_le_bytes());
    let mut full = List::default();
    for n in 0..list::LIBRARIES_MOST {
        let need = format!("{n:n<64}");
        let needs = (0..nacre_linker::NEEDED_MOST).map(|_| need.clone()).collect();
        full.add(list::Library { hash: hash(n), name: need.clone(), needs }).unwrap();
    }
    let mut n = 1000;
    while full.uses.len() < list::USES_MOST {
        let program = Program { hash: hash(n), kind: Kind::Needs, path: "p".repeat(list::PATH_MOST) };
        full.allow(&hash(n % list::LIBRARIES_MOST), Some(program)).unwrap();
        n += 1;
    }
    let file = full.write();
    let used = peak(|| {
        // The file as it is read, the list, the one it becomes, what is said,
        // what says it was asked for, and the file written.
        let mut read = vec![0; list::FILE_MOST + 1];
        read[..file.len()].copy_from_slice(&file);
        let held = List::read(&read[..file.len()]).unwrap();
        let mut after = held.clone();
        after.remove(&hash(0));
        let losses = held.losses(&after);
        let mut meant = held.write();
        meant.push(0);
        let written = after.write();
        assert!(!losses.is_empty() && !written.is_empty() && !meant.is_empty());
    });
    println!("the list at its fullest, {} bytes: {used} bytes of heap", file.len());
    assert!(used <= list::ROOM, "{used}");
}

/// What the store of translations takes at its fullest, as an insert handles it: the file as it is read, the list, the one it becomes,
/// what is thrown away, and the file written.
fn translations() {
    use nacre_linker::list;
    use nacre_linker::translations::{BYTES_MOST, ENTRIES_MOST, Entry, FILE_MOST, NAME_MOST, ROOM, Translations};
    let hash = |n: usize| list::hash(&n.to_le_bytes());
    let entry = |n: usize| Entry { wasm: hash(n), translator: hash(0), copy: hash(n + 1_000_000), size: (BYTES_MOST / ENTRIES_MOST as u64) as u32, secs: 3600, name: "n".repeat(NAME_MOST) };
    let mut full = Translations::default();
    for n in 1..=ENTRIES_MOST {
        full.insert(entry(n), &hash(0)).unwrap();
    }
    let file = full.write();
    let used = peak(|| {
        let mut read = vec![0; FILE_MOST + 1];
        read[..file.len()].copy_from_slice(&file);
        let mut held = Translations::read(&read[..file.len()]).unwrap();
        let gone = held.insert(entry(ENTRIES_MOST + 1), &hash(0)).unwrap();
        let mut meant = full.write();
        meant.push(0);
        let written = held.write();
        assert!(!gone.is_empty() && !written.is_empty() && !meant.is_empty());
    });
    println!("the store's list at its fullest, {} bytes: {used} bytes of heap", file.len());
    assert!(used <= ROOM, "{used}");
}

/// What parsing takes: a program and its libraries, each with as many versions
/// as one file may have, all held, as the shell holds them.
fn parsing() {
    let program = versioned(PROGRAM, SYMBOLS_MOST, SYMBOLS_MOST / 2, 0, 0, false, VERSIONS_MOST);
    let library = versioned(0, SYMBOLS_MOST, SYMBOLS_MOST / 2, RELOCATIONS_MOST, STARTS_MOST, false, VERSIONS_MOST);
    let used = peak(|| {
        let needing = Library::program(&program, X86).unwrap();
        let held: Vec<Library> = (0..4)
            .map(|n| match n {
                0 | 1 => Library::shipped(&library, X86).unwrap(),
                _ => Library::needing(&library, X86).unwrap(),
            })
            .collect();
        std::hint::black_box((&needing, &held));
    });
    println!("parsing a program and four libraries: {used} bytes");
    assert!(used <= PARSE_ROOM, "{used}");
}

/// What wiring a program and its libraries takes at the limits they have
/// together.
fn together() {
    // As the shell does it: the room asked, one wiring to see that it can be
    // done, and one whose result is kept for the start.
    let used_by = |program: &[u8], needing: bool, libraries: &[Vec<u8>]| {
        let mut said = String::new();
        let mut asked = 0;
        let used = peak(|| {
            let needing = needing.then(|| Library::program(program, X86).unwrap());
            let joined: Vec<Joined> = libraries
                .iter()
                .zip([&b"a"[..], b"b", b"c", b"d"])
                .map(|(image, name)| Joined { name, library: Library::needing(image, X86).unwrap(), shipped: false })
                .collect();
            let once = || {
                let mut at = 0;
                wire(program, X86, 0, needing.as_ref(), &joined, |_, _| {
                    at += 2 << 30;
                    Some((1 << 40) + at)
                })
            };
            match room(program, X86, needing.as_ref(), &joined) {
                Ok(bytes) => {
                    asked = bytes;
                    assert!(once().is_ok());
                    let kept = once();
                    assert!(kept.is_ok());
                }
                Err(why) => why.say(&mut said, &joined, "lua").unwrap(),
            }
        });
        (used, asked, said)
    };
    let four = |symbols: usize, relocations: usize, versions: usize| {
        (0..4).map(|_| versioned(0, symbols, symbols / 2, relocations, 64.min(relocations), false, versions)).collect::<Vec<_>>()
    };
    let versions = VERSIONS_TOGETHER / 4;
    assert!(versions <= VERSIONS_MOST);

    // From a program with little to the most: what is asked for is enough.
    for part in [64, 16, 4, 2, 1] {
        let (symbols, relocations) = (SYMBOLS_TOGETHER / part, RELOCATIONS_TOGETHER / part);
        let lends = file(PROGRAM, symbols / 2, symbols / 2, 0, 0, false);
        let libraries = four(symbols / 8, relocations / 4, versions / part);
        let (used, asked, said) = used_by(&lends, false, &libraries);
        println!("a program that lends, 1/{part} of the limits: {used} bytes of heap, {asked} asked for");
        assert_eq!(said, "");
        assert!(used <= asked && used <= MOST_TOGETHER, "{used} {asked}");

        let needs = file(PROGRAM, symbols / 2, symbols / 2, relocations / 2, 0, false);
        let libraries = four(symbols / 8, relocations / 8, versions / part);
        let (used, asked, said) = used_by(&needs, true, &libraries);
        println!("a program that needs, 1/{part} of the limits: {used} bytes of heap, {asked} asked for");
        assert_eq!(said, "");
        assert!(used <= asked && used <= MOST_TOGETHER, "{used} {asked}");

        // All of it in one library, and all in the program.
        let lends = file(PROGRAM, symbols / 2, symbols / 2, 0, 0, false);
        let one = [versioned(0, symbols / 2, symbols / 4, relocations, 0, false, versions / part)];
        let (used, asked, said) = used_by(&lends, false, &one);
        println!("one library, 1/{part} of the limits: {used} bytes of heap, {asked} asked for");
        assert_eq!(said, "");
        assert!(used <= asked && used <= MOST_TOGETHER, "{used} {asked}");

        // The dearest content: every name lent, with a version, in the program
        // that lends, the program that needs, or the libraries.
        for (name, program, needing, libraries) in [
            ("all lent by one", 8, false, vec![(symbols - 8, relocations)]),
            ("all lent by four", 8, false, vec![(symbols / 4 - 2, relocations / 4); 4]),
            ("all the program's that lends", symbols - 8, false, vec![(8, relocations)]),
            ("all the program's that needs", symbols - 8, true, vec![(8, 8)]),
            ("all one library's, beside a needing program", 8, true, vec![(symbols - 8, relocations - 8)]),
        ] {
            let relocations_of_program = if needing { relocations - libraries.iter().map(|l| l.1).sum::<usize>() } else { 0 };
            let program = file(PROGRAM, program, program, relocations_of_program, 0, false);
            let libraries: Vec<Vec<u8>> = libraries
                .iter()
                .map(|&(s, r)| versioned(0, s, s, r, 64.min(r), false, versions / libraries.len()))
                .collect();
            let (used, asked, said) = used_by(&program, needing, &libraries);
            println!("{name}, 1/{part}: {used} bytes of heap, {asked} asked for");
            assert_eq!(said, "");
            assert!(used <= asked && used <= MOST_TOGETHER, "{used} {asked}");
        }
    }
    let lends = file(PROGRAM, SYMBOLS_TOGETHER / 2, SYMBOLS_TOGETHER / 2, 0, 0, false);

    // Past them, nothing is collected.
    for (libraries, what) in [
        (four(SYMBOLS_TOGETHER / 4, 8, 0), "symbols, with its libraries"),
        (four(8, RELOCATIONS_TOGETHER / 4 + 64, 0), "relocations, with its libraries"),
        (four(512, 8, VERSIONS_TOGETHER / 4 + 1), "symbol versions, with its libraries"),
    ] {
        let (used, _, said) = used_by(&lends, false, &libraries);
        assert!(said.contains(what), "{said}");
        assert!(used < MOST_TOGETHER / 2, "{used}");
    }
    // The versions of a program that only lends count with the rest.
    let lends = versioned(PROGRAM, 512, 512, 0, 0, false, VERSIONS_TOGETHER - 8);
    let (_, _, said) = used_by(&lends, false, &four(8, 8, 3));
    assert!(said.contains("symbol versions, with its libraries"), "{said}");
}
