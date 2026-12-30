//! What joining costs the shell, counted by the allocator. The shell has 16 MiB
//! for everything (`console::shell::MEM_MOST`): with a program file of 4 MiB,
//! 4 MiB of libraries and 4 MiB of files handed over, and the 2 MiB it splits
//! off for the program, what is left beside its own image is little over 1 MiB,
//! and a shell that runs out of it panics. So the files are bounded by what
//! they make this crate collect, and this is the worst of them: each file at
//! its own limits, and, since stage 2 wires them all at once, the program and
//! its libraries at their limits together.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use nacre_linker::{
    Joined, Library, RELOCATIONS_MOST, RELOCATIONS_TOGETHER, Refusal, STARTS_MOST, SYMBOLS_MOST, SYMBOLS_TOGETHER,
    VERSIONS_MOST, VERSIONS_TOGETHER, exports, wire,
};

struct Counting;
static NOW: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: `System`, counted.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let now = NOW.fetch_add(layout.size(), Relaxed) + layout.size();
        PEAK.fetch_max(now, Relaxed);
        // SAFETY: the caller's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        NOW.fetch_sub(layout.size(), Relaxed);
        // SAFETY: the caller's.
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// The most that joining may take.
const MOST: usize = 1 << 20;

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

/// The most memory `work` takes beyond what there is.
fn peak(work: impl FnOnce()) -> usize {
    let before = NOW.load(Relaxed);
    PEAK.store(before, Relaxed);
    work();
    PEAK.load(Relaxed) - before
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
}

/// What wiring a program and its libraries takes at the limits they have
/// together.
fn together() {
    // What is kept while the shell writes the start block: the wiring whole.
    let used_by = |program: &[u8], needing: bool, libraries: &[Vec<u8>]| {
        let mut said = String::new();
        let used = peak(|| {
            let needing = needing.then(|| Library::program(program, X86).unwrap());
            let joined: Vec<Joined> = libraries
                .iter()
                .zip([&b"a"[..], b"b", b"c", b"d"])
                .map(|(image, name)| Joined { name, library: Library::needing(image, X86).unwrap(), shipped: false })
                .collect();
            let mut at = 0;
            let wired = wire(program, X86, 0, needing.as_ref(), &joined, |_, _| {
                at += 2 << 30;
                Some((1 << 40) + at)
            });
            if let Err(why) = wired {
                why.say(&mut said, &joined, "lua").unwrap();
            }
        });
        (used, said)
    };
    let four = |symbols: usize, relocations: usize, versions: usize| {
        (0..4).map(|_| versioned(0, symbols, symbols / 2, relocations, 64, false, versions)).collect::<Vec<_>>()
    };
    let versions = VERSIONS_TOGETHER / 4;
    assert!(versions <= VERSIONS_MOST);

    // A program that lends, and libraries with the rest.
    let lends = file(PROGRAM, SYMBOLS_TOGETHER / 2, SYMBOLS_TOGETHER / 2, 0, 0, false);
    let libraries = four(SYMBOLS_TOGETHER / 8, RELOCATIONS_TOGETHER / 4, versions);
    let (used, said) = used_by(&lends, false, &libraries);
    println!("a program that lends and four libraries at the limits together: {used} bytes");
    assert_eq!(said, "");
    assert!(used <= MOST, "{used}");

    // A program that needs them, with half of everything its own.
    let needs = file(PROGRAM, SYMBOLS_TOGETHER / 2, SYMBOLS_TOGETHER / 2, RELOCATIONS_TOGETHER / 2, 0, false);
    let libraries = four(SYMBOLS_TOGETHER / 8, RELOCATIONS_TOGETHER / 8, versions);
    let (used, said) = used_by(&needs, true, &libraries);
    println!("a program that needs four libraries, at the limits together: {used} bytes");
    assert_eq!(said, "");
    assert!(used <= MOST, "{used}");

    // Past them, nothing is collected.
    for (libraries, what) in [
        (four(SYMBOLS_TOGETHER / 4, 8, 0), "symbols, with its libraries"),
        (four(8, RELOCATIONS_TOGETHER / 4 + 64, 0), "relocations, with its libraries"),
        (four(512, 8, VERSIONS_TOGETHER / 4 + 1), "symbol versions, with its libraries"),
    ] {
        let (used, said) = used_by(&lends, false, &libraries);
        assert!(said.contains(what), "{said}");
        assert!(used < MOST / 2, "{used}");
    }
}
