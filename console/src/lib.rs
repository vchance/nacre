//! The user-space console of docs/terminal.md: everything a serial console
//! server and a shell need apart from the system calls.
//!
//! - [`protocol`]: the console protocol as IPC message words, both sides.
//! - [`LineDiscipline`]: line and raw input, echo and editing.
//! - [`Console`]: the server's state for one console, built on the two.
//! - [`uart`]: 16550 and PL011 drivers over a register-access trait.
//! - [`keyboard`]: the PS/2 keyboard: scan codes to bytes, and the i8042.
//! - [`terminal`]: a text terminal for the screen.
//! - [`render`]: its cells as pixels.
//! - [`pace`]: when the screen is drawn.
//! - [`stream`]: text through memory a program shares.
//! - [`shell`]: a command parser and the shell's built-ins over a
//!   [`shell::System`].
//! - [`policy`]: what a policy file lets a program reach; [`toml`] reads it.
//!
//! No heap, no `unsafe`, no system calls. Messages and typed input are
//! untrusted: nothing here panics on any of them.
#![no_std]
#![forbid(unsafe_code)]

pub mod ask;
pub mod bar;
pub mod clipboard;
pub mod date;
pub mod draw;
pub mod panes;
pub mod scene;
pub mod space;
pub mod window;
pub mod keyboard;
mod line;
pub mod pace;
pub mod picture;
pub mod pointer;
pub mod policy;
pub mod protocol;
pub mod render;
mod ring;
mod server;
mod settle;
pub mod shell;
pub mod stream;
pub mod terminal;
pub mod toml;
mod transmit;
pub mod uart;
pub mod alias;
pub mod volume;

/// The bytes of a screen of `height` lines of `stride` pixels of four bytes,
/// if a program can map that much (`most`). The firmware sets both numbers.
pub fn screen_bytes(stride: usize, height: usize, most: usize) -> Option<usize> {
    stride.checked_mul(height)?.checked_mul(4).filter(|&bytes| bytes <= most)
}

pub use line::{LINE, LineDiscipline, LineEvent, QUEUE, Read};
pub use settle::Settle;
pub use transmit::{Sent, Transmit};
pub use ring::Ring;
pub use server::{Console, Counters, Gate, Handled, Signal, Typed, gate, is_window};
