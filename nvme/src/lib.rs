//! The NVMe driver's logic (`docs/design-nvme.md`): the command layouts, the
//! command gate, and a controller generic over [`Hw`], so that all of it runs
//! against a fake controller under `cargo test`. The program `nvme`
//! (`user/src/bin/nvme.rs`) supplies the registers, the queue memory and the
//! waiting.
//!
//! Every submission entry is written by `Controller::stage`, which asks
//! [`gate::permit`] first. No other code here writes a submission queue.
//!
//! The default build has no way to construct a Write entry (feature `write`).
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod cmd;
mod controller;
pub mod gate;
pub mod guard;
mod identify;
mod inflight;
mod prp;
pub mod report;
pub mod zero;

#[cfg(test)]
mod fake;

pub use cmd::{AdminEntry, Completion, IoEntry};
pub use controller::{
    disable, BatchError, Caps, Cold, Controller, Error, Extent, Hw, Namespace, Verdict, DEPTH_MAX, PAGE, QUEUE_PAGES,
};
pub use identify::{ControllerData, NamespaceData};
pub use prp::{prps, Prps};

/// Bytes of a serial number in Identify Controller.
pub const SERIAL_BYTES: usize = 20;
/// Bytes of the firmware revision in Identify Controller.
pub const FIRMWARE_BYTES: usize = 8;
/// Bytes of a model number in Identify Controller.
pub const MODEL_BYTES: usize = 40;
