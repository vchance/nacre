//! The one configuration of the compiler and of the runner: a file one makes is run by the other only if they agree. The
//! engine of this workspace includes it, and so does `translate` (rust-std/translate), which is built apart from it; the
//! boot `x86-full-translate` compares what `translate` makes, byte for byte, with what the compiler tool on Linux makes.

use wasmtime::{Config, Result};

/// The one configuration, used by the compiler tool and by the runner: they must agree. Fibers take their stacks from the
/// heap here; the runner uses `run_config` instead.
pub fn config() -> Result<Config> {
    let mut config = Config::new();
    config.target("pulley64")?;
    config.signals_based_traps(false);
    config.memory_reservation(0);
    config.memory_guard_size(0);
    // The compiler tool has virtual memory and would otherwise bake copy-on-write memory images into the file.
    config.memory_init_cow(false);
    // Without virtual memory a linear memory is heap, and the default 2 GiB "reserved for growth" would be asked of it.
    config.memory_reservation_for_growth(0);
    config.wasm_component_model_async(true);
    config.max_wasm_stack(STACK_LIMIT);
    config.async_stack_size(STACK_SIZE);
    Ok(config)
}

/// What the guest's own stack may use of a fiber stack, and the size of that stack. The rest is for the host's frames.
pub const STACK_LIMIT: usize = 256 << 10;
pub const STACK_SIZE: usize = 512 << 10;

/// Whether a WebAssembly file is a component and not a core module, by its eight-byte header: `\0asm`, then version and layer. A core
/// module is `01 00 00 00`, a component `0d 00 01 00` (layer 1). The compiler tool and `translate` choose what to compile by this, so
/// that the two cannot disagree; what is neither is left to the compiler to refuse. Both kinds are compiled with [`config`].
pub fn is_component(wasm: &[u8]) -> bool {
    wasm.get(4..8) == Some(&[0x0d, 0x00, 0x01, 0x00])
}
