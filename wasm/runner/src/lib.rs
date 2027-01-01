//! What the engine needs of a program that runs on Nacre (docs/design-wasm-programs.md, part 2a): a console to say things to, a
//! clock and a wait, and stacks for the fibers with a page below each that nobody maps. Built on `nacre-rt` alone.
#![no_std]

extern crate alloc;

pub mod command;
pub mod console;
pub mod fileproto;
pub mod files;
pub mod pool;
pub mod start;

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use nacre_rt::{BUDGET, clock, create_notification, wait_until};
use nacre_wasm_engine::wasmtime::{Engine, Error, Result};
use nacre_wasm_engine::{Hooks, run_config, set_hooks};

/// A notification nobody signals: a wait on it with a mask of 0 ends at its deadline and not before. (If the console takes a watch,
/// the wait is on that one, which the interrupt key signals.)
static NOTE: AtomicU64 = AtomicU64::new(0);

fn now() -> u64 {
    clock()
}

fn idle(until: u64) {
    // With no pause under way nothing can end the wait but a signal, which only the kernel could send: look again in a millisecond.
    let deadline = if until == u64::MAX { clock() + 1_000_000 } else { until };
    // The wait is on the console's watch when there is one, so that the person's interrupt key ends it; else on a notification
    // nobody signals.
    match console::watched() {
        Some(note) => {
            if matches!(wait_until(note, 1, deadline), Ok(bits) if bits != 0) {
                start::end_now(console::INTERRUPTED);
            }
        }
        None => {
            let _ = wait_until(NOTE.load(Relaxed), 0, deadline);
        }
    }
}

/// The runner starts one thread and never makes another, so the thread is the same number always: the engine's check
/// (`nacre_wasm_engine::hooks`) is then about a program that did start a second one.
fn thread() -> usize {
    1
}

static HOOKS: Hooks = Hooks { now, idle, thread, random: command::generator };

/// The `$early` of the program: before anything is said, the text goes to the console the shell lent.
pub fn early(_argument: usize) {
    nacre_rt::set_sink(console::sink);
}

/// The engine for this program: its hooks, and fiber stacks from [`pool`].
pub fn setup() -> Result<Engine> {
    NOTE.store(create_notification(BUDGET).map_err(|e| Error::msg(alloc::format!("no notification: {e:?}")))?, Relaxed);
    console::watch();
    set_hooks(&HOOKS);
    Engine::new(&run_config(Arc::new(pool::Source))?)
}
