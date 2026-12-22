//! What every virtio PCI driver here shares (`docs/design-network.md`
//! section 11, stage N0): the common-configuration sequence for any number
//! of queues, the checks that hold for every device type, and the split
//! virtqueue layout.
//!
//! Device-specific parts stay with the driver: `nacre-blk` decides which
//! block devices it accepts and lays out block requests. virtio-net's part
//! is [`net`] (stage N2), which only `vnet` uses. Nothing here makes
//! a system call or touches memory; a [`Regs`] implementation is the only
//! thing that does, and the program supplies it.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod admit;
pub mod net;
mod queue;
mod transport;

pub use admit::{check_common, mark_of, Mark, Reject, ACCESS_PLATFORM, VERSION_1};
pub use queue::{
    descriptor, notify_at, queue_size, virtqueue, Virtqueue, AVAIL_IDX, AVAIL_RING, DESC_NEXT,
    DESC_WRITE, USED_IDX,
};
pub use transport::{
    bring_up, config_vector, fail, max_queue, notify_off, offered_features, queue_vector, reset,
    status, Bar, BringUp, Queue, Regs, BAR_BYTES, MAX_QUEUES,
};
pub use transport::{ACKNOWLEDGE, DRIVER, DRIVER_OK, FAILED, FEATURES_OK};

/// Vendor id of every virtio function.
pub const VENDOR: u16 = 0x1af4;
