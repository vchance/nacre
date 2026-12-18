//! The virtio-blk slice of the block service (`docs/virtio-blk.md`).
//!
//! The note is still a proposal. This crate is the spike's logic: which
//! device is refused, how a logical block becomes the 512-byte sector field
//! of virtio 1.2 section 5.2, and the common-configuration sequence that
//! makes one queue ready. Nothing here makes a system call. The program
//! `block` (`user/src/bin/block.rs`) claims one function and brings up one
//! queue. The test kernel has no image slot left for it, so it is not embedded.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

mod admit;
mod regs;
mod service;
mod virtio;

pub use admit::{decide, features_of, BeforeClaim, Mark, Offer, Refuse};
pub use regs::{
    bring_up, fail, max_queue, notify_off, offered_features, Bar, Queue, Regs, BAR_BYTES,
};
pub use service::{Disk, Info, Service, Status};
pub use virtio::{
    descriptor, device_config, header, notify_at, queue_size, read_chain, sector_of, virtqueue,
    ReadChain, Virtqueue, ACCESS_PLATFORM, AVAIL_IDX, AVAIL_RING, BLK_SIZE, BLK_SIZE_AT,
    CONFIG_WCE, DESC_NEXT, DESC_WRITE, FLUSH, LOGICAL_4K, LOGICAL_512, QUEUE_WANT, RO, SECTOR,
    T_IN, USED_IDX, VERSION_1, WRITEBACK_AT,
};
