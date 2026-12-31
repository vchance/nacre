//! What kind of file a program file is, as far as `run` must tell before it starts anything (`docs/design-wasm-programs.md`,
//! part 3): a native program (an ELF file, the loader's to check), a WebAssembly component compiled for the runner, or one of the
//! files that `run` does not take, with the sentence that says what to do with it.
//!
//! It is told by the **content**, never the name. The bytes are anyone's: every offset is checked, nothing here panics on any
//! bytes (`tests/wasm_file.rs`, and the fuzz target `start`), and it reads nothing beyond the headers and one section's name.
//! The shell's answer is only the friendlier sentence: the runner checks the version and the processor again itself, when it loads
//! the file, and does not believe this.

use core::fmt;

/// The Wasmtime of the runner as a compiled file says it: **the major version only** (`ModuleVersionStrategy::WasmtimeVersion` is
/// `CARGO_PKG_VERSION_MAJOR`), so `48` for 48.0.12. The runner's Wasmtime is pinned in `wasm/Cargo.toml` with `=`, and
/// `tests/wasm_file.rs` checks that they agree. A compiled file carries the version it was made by and is refused by any other.
pub const WASMTIME: &str = "48";

/// What the runner runs: Pulley, the interpreter, for a 64-bit machine.
pub const PROCESSOR: &str = "pulley64";

/// The exit code of a runner that refused its component (a file it cannot load, an import it is not given, a trap): above any
/// code a component can say (0 to 255), beside the kernel-version code (`user::start::VERSION_MISMATCH`, `0x7fff_fe00`). The runner
/// has said why on the console, one line, before it ended.
pub const REFUSED: u32 = 0x7fff_fe01;

/// What `run` is to do with a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum File<'a> {
    /// An ELF file that Wasmtime did not make: a native program, which the loader checks.
    Native,
    /// A file Wasmtime made.
    Compiled(Compiled<'a>),
    /// `\0asm`: a WebAssembly file that is not compiled. `component` says which kind of one.
    Plain { component: bool },
    /// Anything else.
    Other,
}

/// What the header of a file made by Wasmtime says of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Compiled<'a> {
    /// A component (and not a core module).
    pub component: bool,
    /// For Pulley, 64 bit (the one the runner runs).
    pub pulley64: bool,
    /// For Pulley, 32 bit.
    pub pulley32: bool,
    /// `e_machine`, which says the processor of a file that is not for Pulley.
    pub machine: u16,
    /// The Wasmtime it was made by, if the file says it where it should.
    pub version: Option<&'a str>,
}

/// Why a compiled file is not one this runner takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Misfit<'a> {
    /// A core module, which the runner does not run (WASI 0.1 is a later stage).
    Module,
    /// Made for another processor than the runner's.
    Processor(Compiled<'a>),
    /// Made by another Wasmtime.
    Version(&'a str),
    /// The place where the version is is not there or not readable.
    Damaged,
}

const WASMTIME_OS_ABI: u8 = 200;
const MODULE: u32 = 1 << 0;
const COMPONENT: u32 = 1 << 1;
const PULLEY32: u32 = 1 << 2;
const PULLEY64: u32 = 1 << 3;
/// The most sections a header may name: a file of ours has a dozen.
const SECTIONS: usize = 256;

fn le16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at.checked_add(2)?)?.try_into().ok()?))
}

fn le32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

fn le64(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at.checked_add(8)?)?.try_into().ok()?))
}

/// Tells what `bytes` is.
pub fn classify(bytes: &[u8]) -> File<'_> {
    if bytes.starts_with(b"\0asm") {
        // The version word and the layer word: a module is `1, 0`, a component `13, 1`.
        let component = le16(bytes, 6) == Some(1);
        return File::Plain { component };
    }
    // `\x7fELF`, 64 bit, little-endian.
    if bytes.len() < 64 || bytes[..4] != *b"\x7fELF" || bytes[4] != 2 || bytes[5] != 1 {
        return match bytes.starts_with(b"\x7fELF") {
            true => File::Native,
            false => File::Other,
        };
    }
    let flags = le32(bytes, 48).unwrap_or(0);
    if bytes[7] != WASMTIME_OS_ABI || flags & (MODULE | COMPONENT) == 0 {
        return File::Native;
    }
    File::Compiled(Compiled {
        component: flags & COMPONENT != 0,
        pulley64: flags & PULLEY64 != 0,
        pulley32: flags & PULLEY32 != 0,
        machine: le16(bytes, 18).unwrap_or(0),
        version: version(bytes),
    })
}

/// The Wasmtime version a compiled file was made by: the section `.wasmtime.engine` begins with a zero byte, the length of the
/// version, and the version. Every offset is checked.
fn version(bytes: &[u8]) -> Option<&str> {
    const NAME: &[u8] = b".wasmtime.engine";
    let table = usize::try_from(le64(bytes, 40)?).ok()?;
    let size = usize::from(le16(bytes, 58)?);
    let count = usize::from(le16(bytes, 60)?);
    let names = usize::from(le16(bytes, 62)?);
    if size < 64 || count == 0 || count > SECTIONS || names >= count {
        return None;
    }
    let header = |n: usize| -> Option<(u32, usize, usize)> {
        let at = table.checked_add(n.checked_mul(size)?)?;
        let name = le32(bytes, at)?;
        let offset = usize::try_from(le64(bytes, at.checked_add(24)?)?).ok()?;
        let length = usize::try_from(le64(bytes, at.checked_add(32)?)?).ok()?;
        Some((name, offset, length))
    };
    let (_, strings_at, strings_len) = header(names)?;
    let strings = bytes.get(strings_at..strings_at.checked_add(strings_len)?)?;
    for n in 0..count {
        let (name, offset, length) = header(n)?;
        let Some(text) = strings.get(usize::try_from(name).ok()?..) else { continue };
        if text.get(..NAME.len()) != Some(NAME) || text.get(NAME.len()) != Some(&0) {
            continue;
        }
        let section = bytes.get(offset..offset.checked_add(length)?)?;
        let (&first, rest) = section.split_first()?;
        let (&len, rest) = rest.split_first()?;
        if first != 0 {
            return None;
        }
        return core::str::from_utf8(rest.get(..usize::from(len))?).ok();
    }
    None
}

impl<'a> Compiled<'a> {
    /// Whether the runner takes this file: for its Wasmtime, its processor and a component.
    pub fn fits(&self) -> Result<(), Misfit<'a>> {
        if !self.component {
            return Err(Misfit::Module);
        }
        if !self.pulley64 {
            return Err(Misfit::Processor(*self));
        }
        match self.version {
            Some(WASMTIME) => Ok(()),
            Some(other) => Err(Misfit::Version(other)),
            None => Err(Misfit::Damaged),
        }
    }
}

/// The name of a processor by `e_machine`, for the sentence.
fn machine(code: u16) -> Option<&'static str> {
    Some(match code {
        0x3e => "x86-64",
        0xb7 => "aarch64",
        0xf3 => "riscv64",
        0x28 => "arm",
        0x03 => "x86",
        _ => return None,
    })
}

/// A character of a version that comes from the file: printable ASCII, and the rest an underscore, so that a file cannot write
/// to the console through what is said of it.
struct Safe<'a>(&'a str);

impl fmt::Display for Safe<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for c in self.0.chars().take(40) {
            f.write_fmt(format_args!("{}", if c.is_ascii_graphic() { c } else { '_' }))?;
        }
        Ok(())
    }
}

impl fmt::Display for Misfit<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Misfit::Module => f.write_str("this is a compiled WebAssembly core module: only components run (WASI 0.3), a module does not yet"),
            Misfit::Processor(made) if made.pulley32 => {
                f.write_str("this file was compiled for 32-bit Pulley; this machine runs 64-bit Pulley (")?;
                f.write_str(PROCESSOR)?;
                f.write_str("): compile it again with nacre-wasm-compile")
            }
            Misfit::Processor(made) => {
                f.write_str("this file was compiled for another processor")?;
                match machine(made.machine) {
                    Some(name) => write!(f, " ({name})")?,
                    None => write!(f, " (machine {})", made.machine)?,
                }
                write!(f, "; this machine runs {PROCESSOR}: compile it again with nacre-wasm-compile")
            }
            Misfit::Version(other) => write!(
                f,
                "this file was compiled by Wasmtime {}; this machine runs Wasmtime {WASMTIME}: compile it again with nacre-wasm-compile",
                Safe(other)
            ),
            Misfit::Damaged => f.write_str("this is a compiled WebAssembly file whose version cannot be read: compile it again with nacre-wasm-compile"),
        }
    }
}

/// What is said of a WebAssembly file that has not been compiled: what to do with it today.
pub const PLAIN: &str = "this is a WebAssembly file that is not compiled, and Nacre does not compile it yet: compile it on another machine with nacre-wasm-compile (wasm-tools/compile in the Nacre repository, not the wasm-tools of the Bytecode Alliance), and run the .cwasm file it makes";

/// A plain WebAssembly core module needs the same, and says it will not run as one.
pub const PLAIN_MODULE: &str = "this is a WebAssembly core module that is not compiled; only components (WASI 0.3) run, and they are compiled on another machine with nacre-wasm-compile (wasm-tools/compile in the Nacre repository, not the wasm-tools of the Bytecode Alliance)";
