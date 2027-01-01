//! The file service, stage F3 (`docs/filesystem-service.md`): what a client
//! and the service say to each other ([`proto`]), and what the service does
//! with it ([`service`]).
//!
//! Nothing here makes a system call or touches shared memory. The program
//! `files` (`user/src/bin/files.rs`) receives the calls, copies each
//! request's bytes out of the session's buffer into memory of its own, and
//! hands them to [`service::Service::request`]; the client side is
//! `user::files`. So the whole of the protocol's logic runs under
//! `cargo test`, against a device in memory.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

pub mod attach;
pub mod bench;
pub mod changes;
pub mod open;
pub mod proto;
pub mod report;
pub mod service;
pub mod undo;
