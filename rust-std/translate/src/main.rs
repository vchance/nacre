//! `translate`: Wasmtime's compiler as a program on Nacre (docs/plan-rust-std.md, S1). It makes of a component what
//! `nacre-wasm-compile` makes of it on Linux, with the runner's own configuration.
//!
//!     run --mem 64M --input FILE.wasm --output FILE.cwasm /bin/translate
//!
//! It holds no right but what it was handed: its input, which it can only read, and the one object for its output. What it
//! reads is not to be believed; a fault of the compiler is a fault of this program alone. **What it writes is run by the
//! runner as native code is**, so a compiler led astray by its input could make a file that, run, does anything the rights
//! of that run allow.
//!
//! It ends with 0 when the result is in its output, and with 2 when it says why there is none. Memory that runs out in
//! the middle, or a fault, ends it otherwise and with nothing of its own said. Only after a 0 is a file written.
#![feature(nacre_ext)]
#![deny(unsafe_code)]

use std::os::nacre::{handle, kind};
use std::process::exit;
use std::time::Instant;

#[path = "../../../wasm/engine/src/config.rs"]
mod config;
#[allow(unsafe_code)]
mod hooks;
#[allow(unsafe_code)]
mod sys;

/// The pages of the stack the compiler runs on, which are the program's own (its `--mem`): the stack a program is
/// started with is the shell's choice.
const STACK_PAGES: usize = 512;

/// The heap the compiler is taken to need for an input of `length` bytes: measured, with room to spare
/// (docs/plan-rust-std.md, section 9).
fn heap_for(length: usize) -> usize {
    (1 << 20) + 42 * length
}

/// What `--mem` is taken to hold besides the stack and the heap: the program itself and the stack it is started with.
const PROGRAM: usize = 6 << 20;

fn compile(wasm: &[u8]) -> wasmtime::Result<Vec<u8>> {
    wasmtime::Engine::new(&config::config()?)?.precompile_component(wasm)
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

fn end(why: core::fmt::Arguments<'_>) -> ! {
    eprintln!("translate: {why}");
    exit(2)
}

fn main() {
    let how = "start it as `run --input FILE.wasm --output FILE.cwasm /bin/translate`";
    let Some(input) = handle(kind::FILE, "input") else { end(format_args!("no input was handed over: {how}")) };
    let Some(output) = handle(kind::OUTPUT, "output") else { end(format_args!("no output was handed over: {how}")) };
    let wasm = sys::map_input(input.slot).unwrap_or_else(|why| end(format_args!("{why}")));
    // Said before the work: memory that runs out in the middle ends the program with nothing said of why.
    let stack = STACK_PAGES * 4096;
    if !sys::memory_for(stack + heap_for(wasm.len())) {
        let wanted = (PROGRAM + stack + heap_for(wasm.len())).div_ceil(1 << 20);
        end(format_args!("too little memory for an input of {} KiB: give it about --mem {wanted}M", wasm.len().div_ceil(1024)));
    }
    // A compiled file is about 2.4 times its component: a guess, so only said, and the work goes on.
    if wasm.len() / 5 * 12 > sys::OUTPUT_MOST {
        eprintln!("translate: the result will probably be larger than 4 MiB, which is the most an output holds");
    }
    let from = Instant::now();
    let Some((compiled, stack)) = sys::on_stack(STACK_PAGES, || compile(wasm)) else {
        end(format_args!("there is not enough memory for the compiler's stack (--mem)"));
    };
    let took = from.elapsed().as_millis();
    let compiled = compiled.unwrap_or_else(|why| end(format_args!("the input cannot be compiled: {}", printable(&format!("{why:#}")))));
    if compiled.len() > sys::OUTPUT_MOST {
        end(format_args!("the compiled file has {} bytes, more than the output holds (4 MiB)", compiled.len()));
    }
    sys::write_output(output.slot, &compiled).unwrap_or_else(|why| end(format_args!("{why}")));
    println!("translate: {} bytes -> {} bytes", wasm.len(), compiled.len());
    println!("translate: {took} ms, {} KiB of stack, {} KiB of heap at most", stack.div_ceil(1024), sys::heap_peak().div_ceil(1024));
}
