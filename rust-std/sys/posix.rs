//! The C library's file logic, as modules of `std` (docs/plan-rust-std.md, S2):
//! copies of `posix-logic` (`errno`, `files`, `notes`, `path`), of the file
//! service's protocol (`proto`) and of the stick reader's client (`stick`, with
//! no cargo feature: it has the client alone), which `scripts/rust-std.py` makes
//! each time the library is prepared and changes in nothing but the paths of the
//! crates they name (`PORTED`). Nothing is written twice: a change to what a path
//! names or what is refused is a change to `posix-logic`, and C and `std` both
//! have it.
#![allow(dead_code, unused_imports, missing_docs, unexpected_cfgs, unreachable_pub)]

pub mod errno;
pub mod files;
pub mod notes;
pub mod path;
pub mod proto;
pub mod stick;
