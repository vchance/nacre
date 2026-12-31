//! A component that is a command (`wasi:cli/run`), run with the arguments and the console of this program. Part 2b.

use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;

use nacre_rt::println;
use nacre_wasm_engine::wasmtime::Engine;
use nacre_wasm_engine::{Cli, Exit, Fs, escape, load_with, plain};

use crate::console;

/// The exit code of a program that the runner refused to run: the component asked for what it is not given, or trapped, or is no
/// command, or there is no engine. A component's own exit code is 0 to 255 at most, so no code of one can be taken for this. It
/// is beside `user::start::VERSION_MISMATCH` (`0x7fff_fe00`), which the shell says in words; this one it says as a number.
pub const REFUSED: u32 = 0x7fff_fe01;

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
/// `component` is trusted as a native program is (`nacre_wasm_engine::load`).
pub unsafe fn command(engine: &Engine, name: &str, component: &[u8], args: Vec<String>, fs: &Arc<Fs>) -> u32 {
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
