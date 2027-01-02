//! `translate`: Wasmtime's compiler as a program on Nacre (docs/plan-rust-std.md, S1). It makes of a component what
//! `nacre-wasm-compile` makes of it on Linux, with the runner's own configuration.
//!
//!     run --mem 48M --input FILE.wasm --output FILE.cwasm /bin/translate
//!
//! It holds no right but what it was handed: its input, which it can only read, and the one object for its output. What it
//! reads is not to be believed; a fault of the compiler is a fault of this program alone. **What it writes is run by the
//! runner as native code is**, so a compiler led astray by its input could make a file that, run, does anything the rights
//! of that run allow.
//!
//! It ends with 0 when the result is in its output. Where it says why there is none, it ends with 3 if memory was what was
//! missing (before the work or in the middle of it), and with 2 otherwise. A fault ends it in another way, with nothing of its
//! own said. Only after a 0 is a file written.
#![feature(nacre_ext)]
#![deny(unsafe_code)]

use std::os::nacre::{handle, kind};
use std::process::exit;
use std::time::Instant;

#[path = "../../../wasm/engine/src/config.rs"]
mod config;
mod count;
#[path = "../../../wasm/engine/src/kind.rs"]
mod filekind;
#[allow(unsafe_code)]
mod hooks;
#[allow(unsafe_code)]
mod heap;
#[allow(unsafe_code)]
mod sys;
#[path = "../../../start/src/translation_most.rs"]
mod translation_most;

/// Heap that the compiler asks for at the least, in bytes, for an input of `length` bytes with `functions` functions. Less
/// than was measured for anything (docs/plan-rust-std.md, section 9), so that nothing that would have fitted is refused;
/// much of what passes it needs far more.
fn least_heap(length: usize, functions: usize) -> usize {
    length.saturating_mul(2).saturating_add(functions.saturating_mul(4 << 10))
}

/// What `--mem` holds besides the heap: the program itself and the stack it is started with.
const PROGRAM: usize = 6 << 20;

fn compile(wasm: &[u8]) -> wasmtime::Result<Vec<u8>> {
    let engine = wasmtime::Engine::new(&config::config()?)?;
    // A core module (WASI 0.1) or a component (WASI 0.3), told by the header as the compiler tool does.
    if filekind::is_component(wasm) { engine.precompile_component(wasm) } else { engine.precompile_module(wasm) }
}

/// The most characters of a compiler's error that are said.
const ERROR_MOST: usize = 500;

/// `text` as it may be put on a console: the compiler's errors hold names from the input, which is not to be believed.
/// Control characters, and those that turn the direction of writing round, are replaced, and what is long is cut.
fn printable(text: &str) -> String {
    let turns = |c| matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let mut said: String = text.chars().take(ERROR_MOST).map(|c| if c.is_control() || turns(c) { '?' } else { c }).collect();
    if text.chars().nth(ERROR_MOST).is_some() {
        said.push_str(" ...");
    }
    said
}

/// The exit code where memory was what was missing, and more of it (`--mem`) may do; 2 says anything else.
const NO_MEMORY: i32 = 3;

fn end(why: core::fmt::Arguments<'_>) -> ! {
    eprintln!("translate: {why}");
    sys::say(&printable(&why.to_string()));
    exit(2)
}

/// An object handed over could not be used: 3 where memory was why.
fn unusable(failed: sys::Unusable) -> ! {
    eprintln!("translate: {}", failed.why);
    sys::say(&printable(failed.why));
    exit(if failed.memory { NO_MEMORY } else { 2 })
}

fn main() {
    let how = "start it as `run --input FILE.wasm --output FILE.cwasm /bin/translate`";
    let Some(input) = handle(kind::FILE, "input") else { end(format_args!("no input was handed over: {how}")) };
    let Some(output) = handle(kind::OUTPUT, "output") else { end(format_args!("no output was handed over: {how}")) };
    let wasm = sys::map_input(input.slot).unwrap_or_else(|failed| unusable(failed));
    let output = sys::map_output(output.slot).unwrap_or_else(|failed| unusable(failed));
    // Said before the work, where it is sure: an input that cannot fit.
    let functions = count::functions(wasm);
    let least = least_heap(wasm.len(), functions);
    if !sys::memory_for(least) {
        let why = format!(
            "too little memory for an input of {} KiB with {functions} functions: it needs at least --mem {}M, and may need more",
            wasm.len().div_ceil(1024),
            (PROGRAM + least).div_ceil(1 << 20)
        );
        eprintln!("translate: {why}");
        sys::say(&why);
        exit(NO_MEMORY)
    }
    // A compiled file has mostly been about twice its component: a guess, so only said, and the work goes on.
    let room = output.room();
    if wasm.len() > room / 2 {
        eprintln!("translate: the result will probably be larger than {} MiB, which is the most this output holds", room >> 20);
    }
    let from = Instant::now();
    let compiled = compile(wasm).unwrap_or_else(|why| end(format_args!("the input cannot be compiled: {}", printable(&format!("{why:#}")))));
    let took = from.elapsed().as_millis();
    if compiled.len() > room {
        let (size, holds, peak) = (compiled.len(), room >> 20, heap::peak().div_ceil(1024));
        eprintln!("translate: {peak} KiB of heap at most");
        if room < sys::OUTPUT_MOST {
            let most = sys::OUTPUT_MOST >> 20;
            end(format_args!(
                "the compiled file has {size} bytes, more than the output holds ({holds} MiB): `run FILE.wasm` makes a translation of up to {most} MiB where the computer has the memory for it"
            ));
        }
        end(format_args!("the compiled file has {size} bytes, more than the output holds ({holds} MiB), which is the most there is"));
    }
    output.write(&compiled).unwrap_or_else(|why| end(format_args!("{why}")));
    println!("translate: {} bytes -> {} bytes", wasm.len(), compiled.len());
    println!("translate: {took} ms, {} KiB of heap at most", heap::peak().div_ceil(1024));
}
