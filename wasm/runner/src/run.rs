//! `/bin/wasm-run`: the runner `run` starts for a compiled component (docs/design-wasm-programs.md, part 3). The shell starts it with
//! the component as a file handed over (the start block's `component`), the arguments the person typed (the first is the path
//! of the component as typed), and exactly what the run was given: the folders of `--read` and `--write`, the console, the budget
//! of `--mem`. It holds no right the run does not hold; the component is trusted as a native program is, and is never called
//! sandboxed by WebAssembly.
#![no_std]
#![no_main]
extern crate alloc;

use alloc::string::String;
use nacre_rt::mapping::Spot;
use nacre_start::wasm::{File, classify};
use nacre_wasm_runner::command::{arguments, command, module_command, refuse};
use nacre_wasm_engine::Fs;
use nacre_wasm_runner::files::{self, folder_parts};
use nacre_wasm_runner::{early, pool, setup, start};

nacre_rt::program!(main, early);

/// Where the component is mapped: its length, 8 bytes, and then the file, at most `COMPONENT_MOST` (8 MiB, the shell's own limit for a program).
const AT: Spot = nacre_rt::spot!(0xc200_0000, nacre_start::COMPONENT_MOST + 4096);
const _: () = assert!(nacre_rt::mapping::apart(&[pool::SPOTS, start::SPOTS, files::SPOTS, &[AT], nacre_rt::SPOTS]));

/// The name `run` shows for the component: the last part of the path it was typed with.
fn named(start: Option<&nacre_start::Start<'_>>) -> String {
    let typed = start.and_then(|s| s.args().next()).and_then(|a| core::str::from_utf8(a).ok()).unwrap_or("component");
    String::from(typed.rsplit('/').next().filter(|n| !n.is_empty()).unwrap_or("component"))
}

/// The component the shell handed over, from the start block.
fn component(start: Option<&nacre_start::Start<'_>>) -> Result<&'static [u8], &'static str> {
    let handle = start.and_then(|s| s.handle("component")).filter(|h| h.kind == nacre_start::kind::FILE).ok_or("no component was handed over")?;
    nacre_rt::map(handle.slot, AT.at(nacre_start::COMPONENT_MOST + 4096)).map_err(|_| "the component could not be mapped")?;
    let base = AT.here() as *const u8;
    // SAFETY: the object is mapped there and starts with its length, which the shell wrote; nothing writes it, and the engine runs from these
    // bytes in place for as long as this program lives (`'static`): the capability given to this program has no right to write, and the shell
    // gave up its own (`seal_component`) before this program started, so nobody is left who can; the length is cut to what the mapping holds.
    let bytes = unsafe {
        let length = base.cast::<u64>().read_unaligned() as usize;
        core::slice::from_raw_parts(base.add(8), length.min(nacre_start::COMPONENT_MOST))
    };
    Ok(bytes)
}

fn main(argument: usize) {
    // SAFETY: the shell starts this program with a start block or with 0.
    let start = unsafe { start::adopt(argument) };
    let name = named(start.as_ref());
    nacre_wasm_runner::command::give_generator(start.as_ref());
    let code = match (setup(), arguments(start.as_ref(), &name), folder_parts(start.as_ref(), &["component"]), component(start.as_ref())) {
        (Ok(engine), Ok(args), Ok(parts), Ok(bytes)) => match classify(bytes) {
            // The shell has said it in words; the engine below checks the version and the processor itself.
            // A core module (WASI 0.1) and a component (WASI 0.3) are told apart by the header, and each is run with what the run was given.
            File::Compiled(made) if made.fits().is_ok() && !made.component => {
                // SAFETY: the file is trusted as a native program is: the person chose to run it, with these rights and no more.
                unsafe { module_command(&engine, &name, bytes, args, parts) }
            }
            File::Compiled(made) if made.fits().is_ok() => match Fs::new(parts.0, parts.1) {
                // SAFETY: as above.
                Ok(fs) => unsafe { command(&engine, &name, bytes, args, &fs) },
                Err(what) => refuse(&name, &what),
            },
            File::Compiled(made) => refuse(&name, &made.fits().map_or_else(|e| alloc::format!("{e}"), |()| String::new())),
            _ => refuse(&name, "that is not a compiled WebAssembly file"),
        },
        (Err(e), ..) => refuse(&name, &alloc::format!("no engine: {e:#}")),
        (_, Err(what), ..) | (_, _, Err(what), _) => refuse(&name, &what),
        (.., Err(what)) => refuse(&name, what),
    };
    match start {
        // SAFETY: `start` is what `adopt` gave.
        Some(start) => unsafe { start::exit(&start, code) },
        None => nacre_rt::exit(),
    }
}
