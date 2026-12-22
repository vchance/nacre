//! The common-configuration sequence for the one queue this driver uses
//! (virtio 1.2, section 4.1.4.3). The register access, the fake BAR and the
//! sequence itself are `nacre-virtio`'s; this adds the block driver's
//! feature rule and its error type.

use crate::admit::{features_of, Mark, Offer, Refuse};
use nacre_virtio::BringUp;

pub use nacre_virtio::{fail, offered_features, Bar, Queue, Regs, BAR_BYTES};

/// The device did not report status 0 within the driver's patience.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResetStuck;

/// Resets the device and waits until it reads status 0 (virtio 1.2, section
/// 2.4.2). Call it before the DMA space is attached and before any queue
/// address is written: until the reset finishes, a device that served a
/// previous instance may still reach the addresses that instance gave it.
/// `give_up` is asked between reads and bounds the wait. On `Err` the
/// status is `FAILED` and the device must not be used.
pub fn reset_first(bar: &mut impl Regs, give_up: impl FnMut() -> bool) -> Result<(), ResetStuck> {
    if nacre_virtio::reset(bar, give_up) {
        Ok(())
    } else {
        Err(ResetStuck)
    }
}

/// Programs queue 0 at `queue` and sets `DRIVER_OK`. On refusal the status
/// is `FAILED` and the queue is not enabled.
pub fn bring_up(bar: &mut impl Regs, mark: Mark, offer: Offer, queue: Queue) -> Result<(), Refuse> {
    // The logical size and the writeback byte are not in this region.
    // The caller read them from the device configuration.
    let negotiate = |offered| {
        features_of(mark, Offer { features: offered, ..offer }).map(|negotiated| negotiated.features)
    };
    nacre_virtio::bring_up(bar, negotiate, &[queue]).map(|_| ()).map_err(|why| match why {
        BringUp::Refused(refuse) => refuse,
        BringUp::FeaturesNotAccepted => Refuse::Legacy,
        BringUp::Queue(_) => Refuse::BlockSize,
    })
}

/// The largest queue 0 the device offers, before the driver writes a size.
pub fn max_queue(bar: &mut impl Regs) -> u16 {
    nacre_virtio::max_queue(bar, 0)
}

/// `queue_notify_off` for queue 0. Not a byte offset: the notify address is
/// this times the capability's multiplier (virtio 1.2, section 4.1.4.4).
pub fn notify_off(bar: &mut impl Regs) -> u16 {
    nacre_virtio::notify_off(bar, 0)
}

/// Points queue 0 at MSI-X vector `vector` (`0xffff` is none). The value the
/// device kept.
pub fn queue_vector(bar: &mut impl Regs, vector: u16) -> u16 {
    nacre_virtio::queue_vector(bar, 0, vector)
}
