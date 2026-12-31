//! Part 2b of the runner (docs/design-wasm-programs.md): a component that is a command, run with the arguments it was started with
//! and the console of the shell: standard output and error, standard input, its exit status. The component is the test one
//! of `wasm-guests/cli`, inside this program (a file handed over as `component` is ignored: the test of part 3 starts this program as the
//! runner, to see that a changed runner is said) (`scripts/wasm-build.sh`); `run --mem 12M /bin/w2 ARGUMENTS`.
#![no_std]
#![no_main]
extern crate alloc;

use nacre_wasm_runner::command::{arguments, command, refuse};
use nacre_wasm_runner::files::{self, folders_but};
use nacre_wasm_runner::{early, pool, setup, start};

static CLI: &[u8] = include_bytes!(env!("W2_CLI"));

nacre_rt::program!(main, early);

const _: () = assert!(nacre_rt::mapping::apart(&[pool::SPOTS, start::SPOTS, files::SPOTS, nacre_rt::SPOTS]));

fn main(argument: usize) {
    // SAFETY: the shell starts this program with a start block or with 0.
    let start = unsafe { start::adopt(argument) };
<<<<<<< HEAD
    let code = match (setup(), arguments(start.as_ref(), "w2"), folders_but(start.as_ref(), &["component"])) {
=======
    nacre_wasm_runner::console::probe();
    let code = match (setup(), arguments(start.as_ref(), "w2"), folders(start.as_ref())) {
>>>>>>> wasm-fs
        // SAFETY: CLI is the component this build was made with, compiled by our own tool (scripts/wasm-build.sh).
        (Ok(engine), Ok(args), Ok(fs)) => unsafe { command(&engine, "w2", CLI, args, &fs) },
        (Err(e), _, _) => refuse("w2", &alloc::format!("no engine: {e:#}")),
        (_, Err(what), _) | (_, _, Err(what)) => refuse("w2", &what),
    };
    match start {
        // SAFETY: `start` is what `adopt` gave.
        Some(start) => unsafe { start::exit(&start, code) },
        None => nacre_rt::exit(),
    }
}
