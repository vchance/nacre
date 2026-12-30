//! `lua`: all of it but the entry point is C (`build.rs`).
#![no_std]
#![no_main]

user::program!(nacre_libc::run);
