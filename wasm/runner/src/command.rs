//! A component that is a command (`wasi:cli/run`), run with the arguments and the console of this program. Part 2b.

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;

use nacre_rt::println;
use nacre_wasm_engine::wasmtime::Engine;
use nacre_wasm_engine::{Cli, Exit, Fs, Root, Volume, Wasi1, Wasi1Io, escape, load_module, load_with, plain};

use crate::console;

// The exit code of a program that the runner refused (`nacre_start::wasm::REFUSED`, which the shell says in words).
pub use nacre_start::wasm::REFUSED;

/// Says in one line, after cleaning what a component may have left on the line, that `name` was refused for `what`.
pub fn refuse(name: &str, what: &str) -> u32 {
    console::clean_line();
    println!("{name}: refused: {}", escape(what));
    REFUSED
}

/// Runs `component` (a file made by our compiler tool) as the command `name`, with `args` (the first is its name), and says
/// what happened to a person: nothing, if it ran and ended by itself, and one line starting `name: refused:` if it was refused.
/// What the component writes goes to the console as it is written. The exit status is the component's own.
///
/// What ends a component: its own end; the person's Ctrl-C while it reads, waits (a clock) or writes (the runner watches the
/// console for it, and ends with 130); Ctrl-] and `end` of the shell, which end any program. Nothing counts its instructions, so
/// one that only computes goes on until Ctrl-] or `end`.
///
/// `fs` holds the folders the run was given (none, for a run that was given none: the component then finds no preopens).
///
/// # Safety
/// `component` is trusted as a native program is (`nacre_wasm_engine::load`), and is run in place: it stays mapped, and nobody can write it, until
/// the run ends (`'static`).
pub unsafe fn command(engine: &Engine, name: &str, component: &'static [u8], args: Vec<String>, fs: &Arc<Fs>) -> u32 {
    let cli = Arc::new(Cli { args, env: Vec::new(), out: console::sink, err: console::sink, input: console::read });
    // SAFETY: the caller's.
    let mut loaded = match unsafe { load_with(engine, component, Some(&cli), Some(fs), &|_| Ok(())) } {
        Ok(l) => l,
        // A component that exits while it is being made ready has exited, and is not refused.
        Err(e) => match e.root_cause().downcast_ref::<Exit>() {
            Some(Exit(code)) => return *code,
            None => return refuse(name, &plain(&e)),
        },
    };
    match loaded.run_command() {
        Ok(code) => code,
        Err(e) => refuse(name, &plain(&e)),
    }
}

/// The arguments of the block as strings: the first is the program's own name. An argument that is not text is refused, not
/// changed: the error says which.
pub fn arguments(start: Option<&nacre_start::Start<'_>>, name: &str) -> Result<Vec<String>, String> {
    match start {
        Some(start) => start
            .args()
            .enumerate()
            .map(|(i, a)| core::str::from_utf8(a).map(ToString::to_string).map_err(|_| alloc::format!("argument {i} is not text (UTF-8)")))
            .collect(),
        None => Ok(alloc::vec![name.to_string()]),
    }
}

/// Where the generator is in this program's table: the slot of the start block's handle of the kind `ENTROPY` (`give_generator`), or none.
static GENERATOR: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(u64::MAX);

/// Says where the generator is: the handle `entropy` of the kind `nacre_start::kind::ENTROPY`, read only, which the shell gives every
/// program with a start block (the owner's decision of 2027-01-01). With none the draws fail.
pub fn give_generator(start: Option<&nacre_start::Start<'_>>) {
    let slot = start.and_then(|s| s.handle_of("entropy", nacre_start::kind::ENTROPY)).map_or(u64::MAX, |h| h.slot);
    GENERATOR.store(slot, core::sync::atomic::Ordering::Relaxed);
}

/// Nacre's generator, the only source of `random_get`: the whole buffer, or `false`. With no generator handle, or one that is not seeded, this
/// fails and nothing weaker is given.
pub fn generator(out: &mut [u8]) -> bool {
    match GENERATOR.load(core::sync::atomic::Ordering::Relaxed) {
        u64::MAX => false,
        slot => nacre_rt::entropy::fill(slot, out).is_ok(),
    }
}

/// One line for the person, on a line of its own (what the module wrote is cleaned away first), and escaped.
fn notice(line: &str) {
    console::clean_line();
    println!("{}", escape(line));
}

/// Runs `module` (a compiled core module, WASI 0.1, made by our compiler tool) as the command `name`, with `args` and the folders of
/// `parts` (`files::folder_parts`), as [`command`] runs a component: the same console, the same rights and nothing more, the same
/// exit status, and a refusal is a line that starts `name: refused:`. What the module imports that is not given is named before any
/// of it runs.
///
/// # Safety
/// `module` is trusted as a native program is (`nacre_wasm_engine::load_module`), and is run in place, as `command` runs a component.
pub unsafe fn module_command(engine: &Engine, name: &str, module: &'static [u8], args: Vec<String>, parts: (Box<dyn Volume + Send>, Vec<Root>)) -> u32 {
    let io = Wasi1Io {
        name: name.to_string(),
        args,
        env: Vec::new(),
        out: console::sink,
        err: console::sink,
        input: console::read,
        now: nacre_rt::clock,
        random: generator,
        notice,
    };
    let host = match Wasi1::new(parts.0, parts.1, io) {
        Ok(host) => host,
        Err(what) => return refuse(name, &what),
    };
    // SAFETY: the caller's.
    let mut started = match unsafe { load_module(engine, module, host) } {
        Ok(started) => started,
        // A module that exits in its start function has exited, and is not refused.
        Err(e) => match e.root_cause().downcast_ref::<Exit>() {
            Some(Exit(code)) => return *code,
            None => return refuse(name, &plain(&e)),
        },
    };
    match started.run() {
        Ok(code) => code,
        Err(e) => refuse(name, &plain(&e)),
    }
}
