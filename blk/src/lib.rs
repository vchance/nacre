//! The virtio-blk slice of the block service (`docs/virtio-blk.md`).
//!
//! The note is accepted. This crate is the driver's logic: which
//! device is refused, how a logical block becomes the 512-byte sector field
//! of virtio 1.2 section 5.2, and the common-configuration sequence that
//! makes one queue ready. Nothing here makes a system call. The program
//! `block` (`user/src/bin/block.rs`) claims one function and brings up one
//! queue and serves one session: `INFO`, `READ`, `WRITE` and `FLUSH`, one
//! call each. The test kernel has no image slot left for it, so it is not embedded.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

mod admit;
mod call;
mod regs;
mod service;
mod virtio;

pub use admit::{decide, features_of, BeforeClaim, Mark, Negotiated, Offer, Refuse};
pub use call::{
    admit, info_record, info_words, reply_of, Action, Limits, INFO_BYTES, answer, info_flag, op,
};
pub use regs::{
    bring_up, fail, max_queue, notify_off, offered_features, queue_vector, Bar, Queue, Regs, BAR_BYTES,
};
pub use service::{Disk, Info, Service, Status};
pub use virtio::{
    blocks_of, descriptor, device_config, header, notify_at, queue_parts, queue_size, read_chain,
    request_chain, sector_of, virtqueue, Chain, ReadChain, Virtqueue, ACCESS_PLATFORM, AVAIL_IDX,
    AVAIL_RING, BLK_SIZE, BLK_SIZE_AT, CONFIG_WCE, DESC_NEXT, DESC_WRITE, FLUSH, ID_BYTES,
    LOGICAL_4K, LOGICAL_512, MAX_TRANSFER, QUEUE_WANT, RO, S_IOERR, S_OK, S_UNSUPP, SECTOR, T_FLUSH,
    T_GET_ID, T_IN, T_OUT, USED_IDX, VERSION_1, WRITEBACK_AT,
};
