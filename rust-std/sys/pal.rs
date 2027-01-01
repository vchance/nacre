//! Nacre (docs/plan-rust-std.md, S0): what the rest of `std` here asks the
//! system with. `abi`, `start` and `blocks` are the repository's own `abi/`,
//! `start/` and `rt/src/blocks.rs`, copied in when the library is prepared
//! (scripts/rust-std.py), and `consts` is taken from `loader/src/place.rs`.
//!
//! **One thread.** `std` cannot start another, but a program's own `unsafe` code
//! can, with the `THREAD_CREATE` system call. `std` is built for one thread: its
//! locks, `Once` and thread locals are plain memory here, so a second thread
//! that reaches them is undefined behaviour. Threads are stage S3.
#![deny(unsafe_op_in_unsafe_fn)]
// The copies are used only in part.
#![allow(dead_code, unused_imports)]

#[path = "../unsupported/common.rs"]
mod common;

pub mod abi;
pub mod blocks;
mod consts;
pub mod guarded;
#[allow(unexpected_cfgs)]
pub mod posix;
pub mod rt;
pub mod session;
pub mod slots;
pub mod start;
pub mod sys;

pub use common::{abort_internal, cleanup, init, unsupported, unsupported_err};
