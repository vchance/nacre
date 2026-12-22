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
    admit, inside, info_record, info_words, reply_of, Action, Limits, DRIVER_CALL_WAIT_NS, ESP_CALL_WAIT_NS, NVME_SHUTDOWN_PATIENCE_NS, SESSION_PAGES, NVME_TRANSFER_BUDGET_NS, NVME_COMMAND_PATIENCE_NS, NVME_FLUSH_PATIENCE_NS, STORE_CALL_WAIT_NS, VIRTIO_PATIENCE_NS, INFO_BYTES, answer, info_flag, op, client_badge, retires_device, Fault, session_allows, uses_session, CLIENT_BADGE, SHUTDOWN_BADGE,
};
pub use regs::{
    bring_up, fail, max_queue, notify_off, offered_features, queue_vector, reset_first, Bar, Queue, Regs,
    ResetStuck, BAR_BYTES,
};
pub use service::{Disk, Info, Service, Status};
pub use virtio::{
    blocks_of, descriptor, device_config, header, notify_at, queue_parts, queue_size, read_chain,
    request_chain, sector_of, virtqueue, Chain, ReadChain, Virtqueue, ACCESS_PLATFORM, AVAIL_IDX,
    AVAIL_RING, BLK_SIZE, BLK_SIZE_AT, CONFIG_WCE, DESC_NEXT, DESC_WRITE, FLUSH, ID_BYTES,
    LOGICAL_4K, LOGICAL_512, MAX_TRANSFER, QUEUE_WANT, RO, S_IOERR, S_OK, S_UNSUPP, SECTOR, T_FLUSH,
    T_GET_ID, T_IN, T_OUT, USED_IDX, VERSION_1, WRITEBACK_AT,
};

/// Wait for the used index after selecting a queue vector. A completion
/// before selection sends no message. A stale notification proves nothing.
/// On a failed wait fall back to polling until the original deadline.
pub fn wait_for_used(
    mut ready: impl FnMut() -> bool,
    mut expired: impl FnMut() -> bool,
    mut sleep: impl FnMut() -> bool,
) -> bool {
    let mut interrupt = true;
    while !ready() {
        if expired() {
            return ready();
        }
        if interrupt {
            interrupt = sleep();
        }
    }
    true
}

#[cfg(test)]
mod completion_tests {
    use super::wait_for_used;
    use core::cell::Cell;

    #[test]
    fn completed_while_selecting_vector() {
        assert!(wait_for_used(|| true, || panic!(), || panic!()));
    }

    #[test]
    fn stale_wake_is_not_completion() {
        let wakes = Cell::new(0);
        assert!(wait_for_used(|| wakes.get() == 2, || false, || {
            wakes.set(wakes.get() + 1);
            true
        }));
    }

    #[test]
    fn failed_wait_polls_until_deadline() {
        let mut polls = 0;
        let mut waits = 0;
        assert!(!wait_for_used(|| false, || {
            polls += 1;
            polls == 4
        }, || {
            waits += 1;
            false
        }));
        assert_eq!(waits, 1);
    }
}
