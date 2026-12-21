//! What the driver requires of a device before it serves anyone
//! (`docs/virtio-blk.md` section 3).

use crate::virtio::{
    is_block, ACCESS_PLATFORM, BLK_SIZE, CONFIG_WCE, FLUSH, LOGICAL_4K, LOGICAL_512, RO, VERSION_1,
};
use nacre_virtio::{check_common, mark_of, Reject};

pub use nacre_virtio::Mark;

/// Why the device is not driven. The function has not been claimed yet
/// when the reason is knowable from `PCI_INFO` alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refuse {
    /// Not a virtio block device.
    NotBlock,
    /// `VIRTIO_F_VERSION_1` is absent.
    Legacy,
    /// Confined or weaker, and `VIRTIO_F_ACCESS_PLATFORM` is absent.
    NoPlatform,
    /// The kernel marked it `TRUSTED`.
    Trusted,
    /// The logical block is neither 512 nor 4096.
    BlockSize,
    /// `PCI_INFO` did not report a mark this driver understands.
    Unmarked,
}

/// What `PCI_INFO` can already say, before `PCI_CLAIM`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BeforeClaim {
    /// Do not claim it.
    Refuse(Refuse),
    /// Claim it, then read the common configuration and [`features_of`].
    /// The kernel measures BAR addresses only as it hands the function
    /// out, so the feature bits are not visible until then. A refusal
    /// after that spends the function; the kernel's own check, which this
    /// note does not add, is what would keep it unspent.
    Proceed(Mark),
}

/// Vendor, device id, and the mark bits from `PCI_INFO`.
pub fn decide(vendor: u16, device: u16, quality: u64) -> BeforeClaim {
    if !is_block(vendor, device) {
        return BeforeClaim::Refuse(Refuse::NotBlock);
    }
    match mark_of(quality) {
        None => BeforeClaim::Refuse(Refuse::Unmarked),
        Some(Mark::Trusted) => BeforeClaim::Refuse(Refuse::Trusted),
        Some(mark) => BeforeClaim::Proceed(mark),
    }
}

/// What the device offered, once its configuration can be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Offer {
    /// Device feature bits, both halves.
    pub features: u64,
    /// The logical block in the device configuration, or 0 when
    /// `VIRTIO_BLK_F_BLK_SIZE` is not offered (the size is then 512).
    pub logical: u32,
    /// The writeback byte, meaningful when `VIRTIO_BLK_F_CONFIG_WCE` is
    /// offered. Non-zero means a volatile cache.
    pub writeback: u8,
}

/// What this driver will negotiate, and what `INFO` reports of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Negotiated {
    /// Bits the driver writes. A subset of what the device offered.
    pub features: u64,
    /// 512 or 4096.
    pub logical: u32,
    /// Reported equal to `logical`. Topology is not negotiated.
    pub physical: u32,
    /// `VIRTIO_BLK_F_FLUSH` was offered and is negotiated.
    pub flush: bool,
    /// The device offered `VIRTIO_BLK_F_CONFIG_WCE` and the writeback byte
    /// is set.
    pub volatile_cache: bool,
    /// `VIRTIO_BLK_F_RO`.
    pub read_only: bool,
    /// Virtio 1.2 section 5.2 defines no FUA flag. Always false.
    pub fua: bool,
    /// The kernel's mark, passed up unchanged.
    pub mark: Mark,
}

impl Negotiated {
    /// A write or a flush would acknowledge data the driver cannot make
    /// durable, or the device itself is read-only.
    pub fn writes_refused(&self) -> bool {
        self.read_only || (self.volatile_cache && !self.flush)
    }
}

/// The feature check of section 3, after the function has been claimed
/// far enough to read its configuration.
pub fn features_of(mark: Mark, offer: Offer) -> Result<Negotiated, Refuse> {
    check_common(mark, offer.features).map_err(|reject| match reject {
        Reject::Trusted => Refuse::Trusted,
        Reject::Legacy => Refuse::Legacy,
        Reject::NoPlatform => Refuse::NoPlatform,
    })?;
    let logical = if offer.features & BLK_SIZE == 0 {
        LOGICAL_512
    } else {
        offer.logical
    };
    if logical != LOGICAL_512 && logical != LOGICAL_4K {
        return Err(Refuse::BlockSize);
    }
    let flush = offer.features & FLUSH != 0;
    let read_only = offer.features & RO != 0;
    let volatile_cache = offer.features & CONFIG_WCE != 0 && offer.writeback != 0;
    let mut features = VERSION_1 | ACCESS_PLATFORM;
    if offer.features & BLK_SIZE != 0 {
        features |= BLK_SIZE;
    }
    if flush {
        features |= FLUSH;
    }
    if read_only {
        features |= RO;
    }
    Ok(Negotiated {
        features,
        logical,
        physical: logical,
        flush,
        volatile_cache,
        read_only,
        fua: false,
        mark,
    })
}
