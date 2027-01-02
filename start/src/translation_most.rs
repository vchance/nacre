// The most a translation is: what `translate` may write, and what is kept of it. As much as the runner takes of a compiled program
// (`COMPONENT_MOST`, which the library holds it to). One file for every program that needs the number: the translator and the list of kept
// translations include it by its path, as they are built without this crate.

/// The most bytes of a translated WebAssembly file: 8 MiB.
pub const TRANSLATION_MOST: usize = 8 << 20;
