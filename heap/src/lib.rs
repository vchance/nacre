//! The heap's books, `rt/src/blocks.rs`, as a crate of their own, so that they
//! are tested on the host. It is that file and not a dependency of `rt`: the
//! crates of ours that `tls` is made with are a list (`scripts/third-party.py`).
#![no_std]

#[path = "../../rt/src/blocks.rs"]
mod blocks;

pub use blocks::{Blocks, PAGE, RUN, largest_object};
