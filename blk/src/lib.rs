//! The virtio-blk slice of the block service (`docs/virtio-blk.md`).
//!
//! The note is still a proposal. This crate is the spike's logic: which
//! device is refused, how a logical block becomes the 512-byte sector field
//! of virtio 1.2 section 5.2, and the common-configuration sequence that
//! makes one queue ready. Nothing here makes a system call. The program
//! `block` (`user/src/bin/block.rs`) is the part that would claim a function;
//! the test kernel has no image slot left for it.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

mod admit;
mod regs;
mod service;
mod virtio;

pub use admit::{decide, features_of, BeforeClaim, Mark, Offer, Refuse};
pub use regs::{bring_up, Bar, Queue, Regs, BAR_BYTES};
pub use service::{Disk, Info, Service, Status};
pub use virtio::{
    header, sector_of, ACCESS_PLATFORM, BLK_SIZE, CONFIG_WCE, FLUSH, LOGICAL_4K, LOGICAL_512, RO,
    SECTOR, VERSION_1,
};
