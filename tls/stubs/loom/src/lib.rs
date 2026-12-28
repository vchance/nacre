//! Nothing: see Cargo.toml. A build that sets `--cfg loom` here fails, which is right.
#![no_std]
compile_error!("the loom stub of tls/stubs is never to be compiled: no `--cfg loom` in this workspace");
