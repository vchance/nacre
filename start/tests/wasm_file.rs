//! What `run` tells of a program file by its content (`nacre_start::wasm`): made-up headers, cut and false ones. Nothing may panic
//! on any bytes.
use nacre_start::wasm::{Compiled, File, Misfit, PLAIN, WASMTIME, classify};

/// An ELF64 file as Wasmtime writes one, as far as the headers go: the engine section holds `0`, the version's length and the
/// version, and the names are in a string table.
fn elf(os_abi: u8, flags: u32, machine: u16, version: &str) -> Vec<u8> {
    let mut section = vec![0u8, version.len() as u8];
    section.extend(version.as_bytes());
    section.extend([0xaa; 5]);
    let strings = b"\0.wasmtime.engine\0.shstrtab\0".to_vec();
    let (data_at, strings_at) = (64usize, 64 + section.len());
    let table = (strings_at + strings.len()).next_multiple_of(8);
    let mut file = vec![0u8; table + 3 * 64];
    file[..4].copy_from_slice(b"\x7fELF");
    file[4] = 2;
    file[5] = 1;
    file[7] = os_abi;
    file[18..20].copy_from_slice(&machine.to_le_bytes());
    file[40..48].copy_from_slice(&(table as u64).to_le_bytes());
    file[48..52].copy_from_slice(&flags.to_le_bytes());
    file[58..60].copy_from_slice(&64u16.to_le_bytes());
    file[60..62].copy_from_slice(&3u16.to_le_bytes());
    file[62..64].copy_from_slice(&2u16.to_le_bytes());
    file[data_at..data_at + section.len()].copy_from_slice(&section);
    file[strings_at..strings_at + strings.len()].copy_from_slice(&strings);
    let mut header = |n: usize, name: u32, offset: usize, length: usize| {
        let at = table + n * 64;
        file[at..at + 4].copy_from_slice(&name.to_le_bytes());
        file[at + 24..at + 32].copy_from_slice(&(offset as u64).to_le_bytes());
        file[at + 32..at + 40].copy_from_slice(&(length as u64).to_le_bytes());
    };
    header(1, 1, data_at, section.len());
    header(2, 18, strings_at, strings.len());
    file
}

const COMPONENT: u32 = 2;
const MODULE: u32 = 1;
const PULLEY64: u32 = 8;
const PULLEY32: u32 = 4;
const RISCV: u16 = 0xf3;

fn compiled(file: &[u8]) -> Compiled<'_> {
    match classify(file) {
        File::Compiled(made) => made,
        other => panic!("not compiled: {other:?}"),
    }
}

#[test]
fn a_component_for_this_runner_fits() {
    let file = elf(200, COMPONENT | PULLEY64, RISCV, WASMTIME);
    let made = compiled(&file);
    assert!(made.component && made.pulley64 && !made.pulley32);
    assert_eq!(made.version, Some(WASMTIME));
    assert_eq!(made.fits(), Ok(()));
}

#[test]
fn another_version_processor_or_kind_is_said() {
    let other = elf(200, COMPONENT | PULLEY64, RISCV, "47");
    assert_eq!(compiled(&other).fits(), Err(Misfit::Version("47")));
    assert!(compiled(&other).fits().unwrap_err().to_string().contains("Wasmtime 47"));
    let small = elf(200, COMPONENT | PULLEY32, RISCV, WASMTIME);
    assert!(matches!(compiled(&small).fits(), Err(Misfit::Processor(_))));
    assert!(compiled(&small).fits().unwrap_err().to_string().contains("32-bit Pulley"));
    let native = elf(200, COMPONENT, 0x3e, WASMTIME);
    assert!(compiled(&native).fits().unwrap_err().to_string().contains("(x86-64)"));
    // A core module of the right version and processor fits, and is told from a component by the header alone.
    let module = elf(200, MODULE | PULLEY64, RISCV, WASMTIME);
    assert_eq!(compiled(&module).fits(), Ok(()));
    assert!(!compiled(&module).component);
    assert!(compiled(&elf(200, COMPONENT | PULLEY64, RISCV, WASMTIME)).component);
    // The other refusals hold for a module as they do for a component.
    assert_eq!(compiled(&elf(200, MODULE | PULLEY64, RISCV, "47")).fits(), Err(Misfit::Version("47")));
    assert!(matches!(compiled(&elf(200, MODULE | PULLEY32, RISCV, WASMTIME)).fits(), Err(Misfit::Processor(_))));
}

#[test]
fn a_version_from_the_file_cannot_write_to_the_console() {
    let file = elf(200, COMPONENT | PULLEY64, RISCV, "\x1b[2J\n7");
    let said = compiled(&file).fits().unwrap_err().to_string();
    assert!(!said.contains('\x1b') && !said.contains('\n'), "{said:?}");
}

#[test]
fn other_elf_files_are_native_and_the_loader_decides() {
    // No Wasmtime os_abi, or no kind flag: not Wasmtime's.
    assert_eq!(classify(&elf(0, COMPONENT | PULLEY64, RISCV, WASMTIME)), File::Native);
    assert_eq!(classify(&elf(200, PULLEY64, RISCV, WASMTIME)), File::Native);
    // A 32-bit ELF, or a big-endian one, is the loader's to refuse.
    let mut small = elf(200, COMPONENT, RISCV, WASMTIME);
    small[4] = 1;
    assert_eq!(classify(&small), File::Native);
    assert_eq!(classify(b"\x7fELF"), File::Native);
}

#[test]
fn a_plain_webassembly_file_is_told_by_its_header() {
    assert_eq!(classify(b"\0asm\x01\0\0\0rest"), File::Plain { component: false });
    assert_eq!(classify(b"\0asm\x0d\0\x01\0rest"), File::Plain { component: true });
    assert_eq!(classify(b"\0asm"), File::Plain { component: false });
    assert!(PLAIN.contains("nacre-wasm-compile") && PLAIN.contains("not the wasm-tools"));
}

#[test]
fn anything_else_is_other() {
    assert_eq!(classify(b""), File::Other);
    assert_eq!(classify(b"#!/bin/sh\n"), File::Other);
    assert_eq!(classify(&[0xff; 4096]), File::Other);
}

#[test]
fn cut_and_false_headers_never_panic() {
    let file = elf(200, COMPONENT | PULLEY64, RISCV, WASMTIME);
    // Every cut of a good file.
    for end in 0..file.len() {
        let _ = classify(&file[..end]);
    }
    // Every byte of the header made any value, one at a time, and the section table too.
    for at in (0..64).chain(file.len() - 192..file.len()) {
        for value in [0u8, 1, 2, 7, 0x7f, 0x80, 200, 0xff] {
            let mut bad = file.clone();
            bad[at] = value;
            let _ = classify(&bad);
        }
    }
    // Offsets and lengths near the end of the range.
    for at in [24usize, 32] {
        let mut bad = file.clone();
        let table = u64::from_le_bytes(bad[40..48].try_into().unwrap()) as usize;
        bad[table + 64 + at..table + 64 + at + 8].copy_from_slice(&u64::MAX.to_le_bytes());
        let made = compiled(&bad);
        assert_eq!(made.version, None);
        assert_eq!(made.fits(), Err(Misfit::Damaged));
    }
    let mut bad = file.clone();
    bad[40..48].copy_from_slice(&u64::MAX.to_le_bytes());
    assert_eq!(compiled(&bad).version, None);
    // A section count above what is read.
    let mut bad = file.clone();
    bad[60..62].copy_from_slice(&u16::MAX.to_le_bytes());
    assert_eq!(compiled(&bad).version, None);
}

#[test]
fn a_version_longer_than_its_section_is_damage() {
    let mut file = elf(200, COMPONENT | PULLEY64, RISCV, WASMTIME);
    // The length byte of the section, after the zero.
    file[65] = 250;
    assert_eq!(compiled(&file).version, None);
}

#[test]
fn the_runner_is_pinned_to_the_version_this_file_names() {
    let manifest = include_str!("../../wasm/Cargo.toml");
    assert!(manifest.contains(&format!("version = \"={WASMTIME}.")), "wasm/Cargo.toml pins another Wasmtime");
}

#[path = "../../wasm/engine/src/kind.rs"]
mod kind;

#[test]
fn a_component_is_told_from_a_module_by_the_eight_bytes() {
    assert!(kind::is_component(b"\0asm\x0d\0\x01\0rest"));
    assert!(kind::is_component(b"\0asm\x0d\0\x01\0"));
    assert!(!kind::is_component(b"\0asm\x01\0\0\0rest"));
    // Short, empty, another version of the component layer, another layer, not WebAssembly at all: none is a component.
    for not in [&b""[..], b"\0asm", b"\0asm\x0d\0\x01", b"\0asm\x0e\0\x01\0", b"\0asm\x0d\0\x02\0", b"\0asm\x0d\x01\x01\0", b"\x7fELF\x0d\0\x01\0"] {
        assert!(!kind::is_component(not), "{not:?}");
    }
}

#[test]
fn a_kept_copy_is_taken_only_as_the_kind_of_its_source() {
    use nacre_start::wasm::copy_is_of_kind;
    // The shell has already found that the copy's size and SHA-256 are the list's (so a list whose hash and size match a copy of the other kind
    // gets here): what is asked then is the kind, and a module is never started as a component, nor a component as a module.
    let component = elf(200, COMPONENT | PULLEY64, RISCV, WASMTIME);
    let module = elf(200, MODULE | PULLEY64, RISCV, WASMTIME);
    assert!(copy_is_of_kind(&component, true));
    assert!(copy_is_of_kind(&module, false));
    assert!(!copy_is_of_kind(&module, true));
    assert!(!copy_is_of_kind(&component, false));
    // Another Wasmtime, another processor, not a compiled file at all, and nothing.
    assert!(!copy_is_of_kind(&elf(200, MODULE | PULLEY64, RISCV, "1.0.0"), false));
    assert!(!copy_is_of_kind(&elf(200, MODULE | PULLEY32, RISCV, WASMTIME), false));
    assert!(!copy_is_of_kind(b"\0asm\x01\0\0\0", false));
    assert!(!copy_is_of_kind(b"", true));
}

/// A core module with the sections given: `(id, body)`.
fn module(sections: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut out = b"\0asm\x01\0\0\0".to_vec();
    for (id, body) in sections {
        out.push(*id);
        out.push(body.len() as u8);
        out.extend(body);
    }
    out
}

/// The export section that lists `(name, kind)`.
fn exports(list: &[(&str, u8)]) -> (u8, Vec<u8>) {
    let mut body = vec![list.len() as u8];
    for (name, kind) in list {
        body.push(name.len() as u8);
        body.extend(name.as_bytes());
        body.push(*kind);
        body.push(0);
    }
    (7, body)
}

#[test]
fn a_module_without_start_is_a_library() {
    use nacre_start::wasm::module_exports_start as start;
    assert_eq!(start(&module(&[exports(&[("memory", 2), ("_start", 0)])])), Some(true));
    assert_eq!(start(&module(&[(1, vec![0]), exports(&[("_start", 0)]), (10, vec![0])])), Some(true));
    assert_eq!(start(&module(&[exports(&[("memory", 2), ("add", 0)])])), Some(false));
    // `_start` that is not a function (a memory, a global) is not an entry.
    assert_eq!(start(&module(&[exports(&[("_start", 2)])])), Some(false));
    assert_eq!(start(&module(&[])), Some(false));
    // A custom section first is skipped.
    assert_eq!(start(&module(&[(0, vec![1, b'x']), exports(&[("_start", 0)])])), Some(true));
}

#[test]
fn cut_and_false_modules_are_not_read_and_never_panic() {
    use nacre_start::wasm::module_exports_start as start;
    let whole = module(&[exports(&[("memory", 2), ("_start", 0)])]);
    // Every cut is a module that cannot be read (None), or one that says what it says; none panics.
    for cut in 0..whole.len() {
        let _ = start(&whole[..cut]);
    }
    assert_eq!(start(b""), None);
    assert_eq!(start(b"\0asm"), None);
    // A component, and a file that is not WebAssembly.
    assert_eq!(start(b"\0asm\x0d\0\x01\0"), None);
    assert_eq!(start(b"\x7fELF\x01\0\0\0"), None);
    // A section that says more than the file has; a name longer than its section; a count of 4 billion.
    assert_eq!(start(b"\0asm\x01\0\0\0\x07\x40\x01"), None);
    assert_eq!(start(&module(&[(7, vec![1, 200, b'a'])])), None);
    assert_eq!(start(&module(&[(7, vec![0xff, 0xff, 0xff, 0xff, 0x0f])])), None);
}
