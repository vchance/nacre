//! Numbers from virtio 1.2. Feature and request-type values are the
//! specification's; this file does not copy its tables.

/// Bytes in the sector the request header names. Always 512, whatever the
/// device's logical block is (virtio 1.2, section 5.2).
pub const SECTOR: u64 = 512;
/// A logical block this driver accepts.
pub const LOGICAL_512: u32 = 512;
/// A logical block this driver accepts.
pub const LOGICAL_4K: u32 = 4096;

/// `VIRTIO_F_VERSION_1`.
pub const VERSION_1: u64 = 1 << 32;
/// `VIRTIO_F_ACCESS_PLATFORM`. Negotiating it is what makes the device use
/// the addresses `DMA_MAP` installed.
pub const ACCESS_PLATFORM: u64 = 1 << 33;

/// `VIRTIO_BLK_F_RO`.
pub const RO: u64 = 1 << 5;
/// `VIRTIO_BLK_F_BLK_SIZE`.
pub const BLK_SIZE: u64 = 1 << 6;
/// `VIRTIO_BLK_F_FLUSH`.
pub const FLUSH: u64 = 1 << 9;
/// `VIRTIO_BLK_F_CONFIG_WCE`. The writeback byte exists when the device
/// offers this. Virtio 1.2 has no FUA request flag; a later draft adds one,
/// and this driver does not negotiate it.
pub const CONFIG_WCE: u64 = 1 << 11;

/// Read (`VIRTIO_BLK_T_IN`).
pub const T_IN: u32 = 0;
/// Write (`VIRTIO_BLK_T_OUT`).
pub const T_OUT: u32 = 1;
/// `VIRTIO_BLK_T_FLUSH`.
pub const T_FLUSH: u32 = 4;
/// `VIRTIO_BLK_T_GET_ID`.
pub const T_GET_ID: u32 = 8;
/// `VIRTIO_BLK_T_DISCARD`. Not negotiated, and answered `UNSUPPORTED`.
pub const T_DISCARD: u32 = 11;

/// The device wrote the request.
pub const S_OK: u8 = 0;
/// The medium failed the request.
pub const S_IOERR: u8 = 1;
/// The device does not do this request.
pub const S_UNSUPP: u8 = 2;

/// Bytes of `VIRTIO_BLK_T_GET_ID`'s answer.
pub const ID_BYTES: usize = 20;
/// Bytes of the request header: type, reserved, sector.
pub const HEADER_BYTES: usize = 16;

/// Transitional virtio-blk (`0x1001`) or the non-transitional id
/// (`0x1040 + 2`). Vendor `0x1af4`.
pub const VENDOR: u16 = 0x1af4;
/// Transitional block device.
pub const DEV_TRANSITIONAL: u16 = 0x1001;
/// Non-transitional block device, which `disable-legacy=on` selects.
pub const DEV_MODERN: u16 = 0x1042;

pub(crate) const ACKNOWLEDGE: u8 = 1;
pub(crate) const DRIVER: u8 = 2;
pub(crate) const DRIVER_OK: u8 = 4;
pub(crate) const FEATURES_OK: u8 = 8;
pub(crate) const FAILED: u8 = 128;

pub(crate) const DESC_NEXT: u16 = 1;
pub(crate) const DESC_WRITE: u16 = 2;

/// The most bytes one request may move. A DMA window is at most this.
pub const MAX_TRANSFER: u64 = 2 << 20;

/// True for a virtio block function, transitional or modern.
pub fn is_block(vendor: u16, device: u16) -> bool {
    vendor == VENDOR && (device == DEV_TRANSITIONAL || device == DEV_MODERN)
}

/// The header virtio 1.2 section 5.2 puts in front of the data.
pub fn header(kind: u32, sector: u64) -> [u8; HEADER_BYTES] {
    let mut bytes = [0; HEADER_BYTES];
    bytes[..4].copy_from_slice(&kind.to_le_bytes());
    bytes[8..16].copy_from_slice(&sector.to_le_bytes());
    bytes
}

/// The 512-byte sector a logical `block` names. `None` if `logical` is not
/// 512 or 4096, or the product does not fit.
pub fn sector_of(block: u64, logical: u32) -> Option<u64> {
    let per = match logical {
        LOGICAL_512 => 1,
        LOGICAL_4K => 8,
        _ => return None,
    };
    block.checked_mul(per)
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

pub(crate) fn read_header(bytes: &[u8]) -> Option<(u32, u64)> {
    if bytes.len() < HEADER_BYTES {
        return None;
    }
    let kind = u32::from_le_bytes(bytes[..4].try_into().ok()?);
    let sector = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
    Some((kind, sector))
}
