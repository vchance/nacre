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
mod requests;
mod service;
mod unflushed;
mod vector;
mod virtio;

pub use admit::{decide, features_of, BeforeClaim, Mark, Negotiated, Offer, Refuse};
pub use call::{
    client_of, needs_pin, part_badge, pearl_may_write, whole_badge, PARTS_MOST, Pin, Pins, PINNED_BADGE, PINS_MAX, WHOLE_FIRST,
    admit, in_buffer, inside, info_record, info_words, reply_of, Action, Limits, DRIVER_CALL_WAIT_NS, ESP_CALL_WAIT_NS, NVME_SHUTDOWN_PATIENCE_NS, SESSION_PAGES, NVME_TRANSFER_BUDGET_NS, NVME_COMMAND_PATIENCE_NS, NVME_FLUSH_PATIENCE_NS, NVME_RETIRE_PATIENCE_NS, STORE_CALL_WAIT_NS, VECTOR_BUDGET_NS, VECTOR_RESUMES, VIRTIO_FLUSH_PATIENCE_NS, VIRTIO_PATIENCE_NS, VIRTIO_RETIRE_PATIENCE_NS, INFO_BYTES, answer, info_flag, op, client_badge, instance_lost, unread, Ended, retires_device, Fault, FIRST_FILES_BADGE, FIRST_START_BADGES, PROBE_BADGE, WRITER_BADGE, MAX_SESSIONS, STRIDE, window_offset, supervisor_only, Sessions, session_of, open_place, range_allowed, badge_allows, uses_session, CLIENT_BADGE, SHUTDOWN_BADGE, RANGE_BADGE,
};
pub use regs::{
    bring_up, fail, max_queue, notify_off, offered_features, queue_vector, reset_first, Bar, Queue, Regs,
    ResetStuck, BAR_BYTES,
};
pub use requests::{depth_of, Failed, Lane, Request, Requests, Why, DEPTH_WANT, SLOT_DESCRIPTORS};
pub use service::{Disk, Info, Service, Status};
pub use unflushed::Unflushed;
pub use vector::{entry, gather, list_bytes, plan, send, Extent, Pack, Plan, EXTENT_BYTES, LIST_BYTES, MAX_EXTENTS};
pub use virtio::{
    blocks_of, descriptor, device_config, header, notify_at, queue_parts, queue_size, read_chain,
    request_chain, sector_of, virtqueue, Chain, Parts, ReadChain, Virtqueue, ACCESS_PLATFORM, AVAIL_IDX,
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

/// The argument of a storage driver (`block`, `nvme`): what the supervisor asks
/// of an instance (`docs/restart-r5.md`). The low byte is the mode, as before
/// (0 serves; `nvme` also has 2 and 3 for its sticks); the flags and the
/// instance number are above it. An argument may lower authority, never raise
/// it: [`driver::READ_ONLY`] withdraws the write gate, nothing gives one back.
pub mod driver {
    /// Serve clients.
    pub const SERVE: u64 = 0;
    /// `nvme` only: bring the controller up, flush, shut the drive down and
    /// end, serving nobody (the start after a give-up, so that the drive does
    /// not lose power with a full cache).
    pub const SHUTDOWN_ONLY: u64 = 4;
    /// Bits of the mode.
    pub const MODE_BITS: u32 = 8;
    /// Keep the write gate withdrawn: an earlier instance withdrew it
    /// (sticky for the boot).
    pub const READ_ONLY: u64 = 1 << 8;
    /// The supervisor claimed the function and gave it in the function slot:
    /// the driver does not claim it (and its death does not spend it).
    pub const FUNCTION_GIVEN: u64 = 1 << 9;
    /// Print a line before and after each write and flush, so that a test can
    /// see whether an end landed in the middle of one (`docs/restart-r5.md`).
    pub const TRACE: u64 = 1 << 10;
    /// Where the instance number starts.
    pub const INSTANCE_SHIFT: u32 = 16;
    /// Where the test's "end yourself as if the device would not stop" count
    /// starts: 16 bits, above the instance number (32 bits from bit 16). Zero is not asked for. Only a driver
    /// that was also asked to [`TRACE`] (the test kernels' options image)
    /// reads it.
    pub const STUCK_SHIFT: u32 = 48;

    /// `argument` with the request number, counted from 1 over the driver's
    /// writes and flushes, at which the driver ends itself as it does for a
    /// device that will not stop (`docs/restart-r5.md`). The test kernels only.
    pub const fn with_stuck(argument: u64, request: u16) -> u64 {
        (argument & !(0xffff << STUCK_SHIFT)) | (request as u64) << STUCK_SHIFT
    }

    /// The request number `with_stuck` put in `argument`, only if the argument
    /// also says [`TRACE`]; 0 (never) otherwise.
    pub const fn stuck_at(argument: u64) -> u16 {
        if argument & TRACE == 0 {
            return 0;
        }
        (argument >> STUCK_SHIFT) as u16
    }

    /// What an argument says.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Parsed {
        /// The mode.
        pub mode: u64,
        /// The write gate stays withdrawn.
        pub read_only: bool,
        /// The function is in the function slot.
        pub function_given: bool,
        /// Trace writes and flushes.
        pub trace: bool,
        /// This instance's number (0 for the first start).
        pub instance: u32,
    }

    /// The argument for `mode`, `instance` and the flags.
    pub const fn argument(mode: u64, instance: u32, read_only: bool, function_given: bool, trace: bool) -> u64 {
        (mode & ((1 << MODE_BITS) - 1))
            | if read_only { READ_ONLY } else { 0 }
            | if function_given { FUNCTION_GIVEN } else { 0 }
            | if trace { TRACE } else { 0 }
            | (instance as u64) << INSTANCE_SHIFT
    }

    /// What `argument` says.
    pub const fn parse(argument: u64) -> Parsed {
        Parsed {
            mode: argument & ((1 << MODE_BITS) - 1),
            read_only: argument & READ_ONLY != 0,
            function_given: argument & FUNCTION_GIVEN != 0,
            trace: argument & TRACE != 0,
            instance: (argument >> INSTANCE_SHIFT) as u32,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn an_argument_round_trips_and_old_ones_still_read() {
            for (mode, instance, ro, given, trace) in
                [(0, 0, false, false, false), (4, 7, true, true, true), (2, u32::MAX, false, true, false)]
            {
                let parsed = parse(argument(mode, instance, ro, given, trace));
                assert_eq!(parsed, Parsed { mode, read_only: ro, function_given: given, trace, instance });
            }
            // The report and zero sticks pass 2 and 3 alone.
            assert_eq!(parse(2), Parsed { mode: 2, read_only: false, function_given: false, trace: false, instance: 0 });
            assert_eq!(parse(3).mode, 3);
            assert_eq!(parse(0).mode, SERVE);
            // The stuck request rides above the instance number and needs TRACE.
            let a = with_stuck(argument(0, u32::MAX >> 16, false, true, true), 7);
            assert_eq!(stuck_at(a), 7);
            assert_eq!(parse(a).instance, u32::MAX >> 16);
            assert_eq!(stuck_at(a & !TRACE), 0);
            assert_eq!(stuck_at(with_stuck(a, 0)), 0);
        }
    }
}
