//! The split virtqueue (virtio 1.2, section 2.7) and where its notify
//! register is.

/// The next descriptor is chained.
pub const DESC_NEXT: u16 = 1;
/// The device writes this buffer.
pub const DESC_WRITE: u16 = 2;

/// `idx` of a split available ring, in bytes from the ring's start.
pub const AVAIL_IDX: usize = 2;
/// First entry of a split available ring.
pub const AVAIL_RING: usize = 4;
/// `idx` of a split used ring, in bytes from the ring's start.
pub const USED_IDX: usize = 2;

/// One split virtqueue. The addresses are byte offsets from a 16-byte-aligned
/// base. The used ring is padded to 4 bytes. The sizes are the
/// specification's: available is `6 + 2 * size` (it includes the used-event
/// field) and used is `6 + 8 * size`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Virtqueue {
    /// Bytes the three parts occupy, including the pad before the used ring.
    pub bytes: usize,
    /// Descriptor table.
    pub desc: u64,
    /// Available ring (the driver area).
    pub driver: u64,
    /// Used ring (the device area).
    pub device: u64,
}

/// Offsets of one split virtqueue. `None` when `size` is zero or not a
/// power of two.
pub fn virtqueue(size: u16) -> Option<Virtqueue> {
    if size == 0 || !size.is_power_of_two() {
        return None;
    }
    let n = usize::from(size);
    let driver = 16 * n;
    let avail = 6 + 2 * n;
    let device = (driver + avail + 3) & !3;
    let used = 6 + 8 * n;
    Some(Virtqueue { bytes: device + used, desc: 0, driver: driver as u64, device: device as u64 })
}

/// The queue size to ask for: `min(max, want)`, when that is a non-zero power
/// of two. `None` when the device offers nothing a driver can program.
pub fn queue_size(max: u16, want: u16) -> Option<u16> {
    let size = max.min(want);
    if size == 0 || !size.is_power_of_two() { None } else { Some(size) }
}

/// One split-queue descriptor, 16 bytes, little-endian.
pub fn descriptor(addr: u64, len: u32, flags: u16, next: u16) -> [u8; 16] {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&addr.to_le_bytes());
    bytes[8..12].copy_from_slice(&len.to_le_bytes());
    bytes[12..14].copy_from_slice(&flags.to_le_bytes());
    bytes[14..16].copy_from_slice(&next.to_le_bytes());
    bytes
}

/// Byte offset of a queue's notify register inside the notify region.
///
/// `notify_off` is that queue's `queue_notify_off`, not a byte offset. A
/// multiplier of zero is a real multiplier: every queue shares the start of
/// the region (virtio 1.2, section 4.1.4.4). The register is two bytes.
/// `None` when that pair does not fit in `length`, or the address is not
/// 2-byte aligned.
pub fn notify_at(notify_off: u16, multiplier: u64, length: u64) -> Option<u64> {
    let at = u64::from(notify_off).checked_mul(multiplier)?;
    let end = at.checked_add(2)?;
    if end > length || at % 2 != 0 { None } else { Some(at) }
}
