//! A component that is a command (`wasi:cli/run`), run with the arguments and the console of this program. Part 2b.

use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;

use nacre_rt::println;
use nacre_wasm_engine::wasmtime::Engine;
use nacre_wasm_engine::{Cli, load, plain};

use crate::console;

/// The exit code of a component that was refused: it asked for what it is not given, or trapped, or is no command. As the shell
/// says of a program it cannot run (126).
pub const REFUSED: u32 = 126;

/// Runs `component` (a file made by our compiler tool) as the command `name`, with `args` (the first is its name), and says
/// what happened to a person: nothing, if it ran and ended by itself, and one line starting `name: refused:` if it was refused.
/// What the component writes goes to the console as it is written. The exit status is the component's own.
///
/// What bounds a component is the memory the shell gave the program (`run --mem`) and the person's Ctrl-C, which ends the
/// domain; nothing counts its instructions, so one that computes for ever does so until one of the two.
///
/// # Safety
/// `component` is trusted as a native program is (`nacre_wasm_engine::load`).
pub unsafe fn command(engine: &Engine, name: &str, component: &[u8], args: Vec<String>) -> u32 {
    let cli = Arc::new(Cli { args, env: Vec::new(), out: console::sink, err: console::sink, input: console::read });
    // SAFETY: the caller's.
    let mut loaded = match unsafe { load(engine, component, Some(&cli), &|_| Ok(())) } {
        Ok(l) => l,
        Err(e) => {
            println!("{name}: refused: {}", plain(&e));
            return REFUSED;
        }
    };
    match loaded.run_command() {
        Ok(code) => code,
        Err(e) => {
            println!("{name}: refused: {}", plain(&e));
            REFUSED
        }
    }
}

/// The arguments of the block as strings (bytes that are not text become U+FFFD): the first is the program's own name.
pub fn arguments(start: Option<&nacre_start::Start<'_>>, name: &str) -> Vec<String> {
    match start {
        Some(start) => start.args().map(|a| String::from_utf8_lossy(a).into_owned()).collect(),
        None => alloc::vec![name.to_string()],
    }
}
