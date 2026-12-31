//! `translate`: Wasmtime's compiler as a program on Nacre (docs/plan-rust-std.md, S1). It makes of a component what
//! `nacre-wasm-compile` makes of it on Linux, with the runner's own configuration.
//!
//! It holds no right but what it was handed: its input, a memory object it can only read. What it reads is not to be
//! believed; a fault of the compiler is a fault of this program alone. **What it writes is run by the runner as native code
//! is**, so a compiler led astray by its input could make a file that, run, does anything the rights of that run allow.
//!
//! Not finished: there is no object for the result yet, so it says the result's length and SHA-256.
//!
//! `translate NAME`: the input is the file handed over under `NAME`.
#![feature(nacre_ext)]
#![deny(unsafe_code)]

use std::os::nacre::{handle, kind};
use std::process::exit;
use std::time::Instant;

use sha2::{Digest, Sha256};

#[path = "../../../wasm/engine/src/config.rs"]
mod config;
#[allow(unsafe_code)]
mod hooks;
#[allow(unsafe_code)]
mod sys;

/// The pages of the stack the compiler runs on, which are the program's own (its `--mem`): the stack a program is
/// started with is the shell's choice.
const STACK_PAGES: usize = 512;

fn compile(wasm: &[u8]) -> wasmtime::Result<Vec<u8>> {
    wasmtime::Engine::new(&config::config()?)?.precompile_component(wasm)
}

fn end(why: core::fmt::Arguments<'_>) -> ! {
    eprintln!("translate: {why}");
    exit(2)
}

fn main() {
    let name = std::env::args().nth(1).unwrap_or_else(|| String::from("input"));
    let Some(input) = handle(kind::FILE, &name) else {
        end(format_args!("no input called {name} was handed over"));
    };
    let wasm = sys::map_input(input.slot).unwrap_or_else(|why| end(format_args!("{why}")));
    let from = Instant::now();
    let Some((compiled, stack)) = sys::on_stack(STACK_PAGES, || compile(wasm)) else {
        end(format_args!("there is not enough memory for the compiler's stack (--mem)"));
    };
    let took = from.elapsed().as_millis();
    let compiled = compiled.unwrap_or_else(|why| end(format_args!("{name} cannot be compiled: {why:#}")));
    let digest = Sha256::digest(&compiled).iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    println!("translate: {} bytes -> {} bytes, sha256 {digest}", wasm.len(), compiled.len());
    println!("translate: {took} ms, {} KiB of stack, {} KiB of heap at most", stack.div_ceil(1024), sys::heap_peak().div_ceil(1024));
}
