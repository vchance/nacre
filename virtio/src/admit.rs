//! The part of admission that does not depend on the device type.

/// `VIRTIO_F_VERSION_1`.
pub const VERSION_1: u64 = 1 << 32;
/// `VIRTIO_F_ACCESS_PLATFORM`. Negotiating it is what makes the device use
/// the addresses `DMA_MAP` installed.
pub const ACCESS_PLATFORM: u64 = 1 << 33;

/// The kernel's mark, the part a driver acts on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    /// DMA goes through an IOMMU the kernel drives.
    Confined,
    /// DMA is confined. Interrupt remapping is off.
    Weaker,
    /// No IOMMU. Drivers here refuse it.
    Trusted,
}

/// Why a device fails the checks every virtio device must pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reject {
    /// The kernel marked it `TRUSTED`.
    Trusted,
    /// `VIRTIO_F_VERSION_1` is absent.
    Legacy,
    /// `VIRTIO_F_ACCESS_PLATFORM` is absent.
    NoPlatform,
}

/// The same values as `abi::dma::quality`, copied so this crate does not
/// depend on `abi`. The programs, which have both, check them against `abi`.
mod abi_bits {
    pub const CONFINED: u64 = 1;
    pub const WEAKER: u64 = 2;
    pub const TRUSTED: u64 = 4;
}

/// The mark bits of `PCI_INFO`'s quality word. `None` for a word that names
/// no mark.
pub fn mark_of(quality: u64) -> Option<Mark> {
    use abi_bits::*;
    if quality & TRUSTED != 0 {
        Some(Mark::Trusted)
    } else if quality & CONFINED != 0 && quality & WEAKER != 0 {
        Some(Mark::Weaker)
    } else if quality & CONFINED != 0 {
        Some(Mark::Confined)
    } else {
        None
    }
}

/// The checks of every device type, in the order drivers report them: a
/// trusted mark, then `VERSION_1`, then `ACCESS_PLATFORM`.
pub fn check_common(mark: Mark, offered: u64) -> Result<(), Reject> {
    if mark == Mark::Trusted {
        return Err(Reject::Trusted);
    }
    if offered & VERSION_1 == 0 {
        return Err(Reject::Legacy);
    }
    if offered & ACCESS_PLATFORM == 0 {
        return Err(Reject::NoPlatform);
    }
    Ok(())
}
