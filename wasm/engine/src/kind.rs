//! What kind of WebAssembly file some bytes are, by the eight-byte header alone. No dependencies: the compiler tool, `translate`
//! (which includes this file) and `start/tests/wasm_file.rs` (which includes it too) all use this one function, so that they cannot
//! disagree about it.

/// Whether a WebAssembly file is a component and not a core module: `\0asm`, then version and layer. A core module is `01 00 00 00`, a
/// component `0d 00 01 00` (layer 1). What is neither is left to the compiler to refuse; both kinds are compiled with `config()`.
pub fn is_component(wasm: &[u8]) -> bool {
    wasm.get(..8) == Some(&[0, b'a', b's', b'm', 0x0d, 0x00, 0x01, 0x00])
}
