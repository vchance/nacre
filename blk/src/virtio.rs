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

/// The next descriptor is chained.
pub const DESC_NEXT: u16 = 1;
/// The device writes this buffer.
pub const DESC_WRITE: u16 = 2;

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

/// Logical blocks in `sectors` of 512 bytes. `None` if `logical` is not
/// 512 or 4096. A remainder is not a whole logical block and is left out.
pub fn blocks_of(sectors: u64, logical: u32) -> Option<u64> {
    let per = match logical {
        LOGICAL_512 => 1,
        LOGICAL_4K => 8,
        _ => return None,
    };
    Some(sectors / per)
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

/// Byte offset of `blk_size` in `virtio_blk_config` (virtio 1.2, section 5.2).
pub const BLK_SIZE_AT: usize = 20;
/// Byte offset of `writeback` in `virtio_blk_config`.
pub const WRITEBACK_AT: usize = 32;

/// Entries this driver asks for when the device offers at least this many.
pub const QUEUE_WANT: u16 = 8;

/// One split virtqueue (virtio 1.2, section 2.7). The addresses are byte
/// offsets from a 16-byte-aligned base. The used ring is padded to 4 bytes.
/// The sizes are the specification's: available is `6 + 2 * size` (it
/// includes the used-event field) and used is `6 + 8 * size`.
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

/// The queue size to ask for: `min(max, 8)`, when that is a non-zero power
/// of two. `None` when the device offers nothing this driver can program.
pub fn queue_size(max: u16) -> Option<u16> {
    let size = max.min(QUEUE_WANT);
    if size == 0 || !size.is_power_of_two() {
        None
    } else {
        Some(size)
    }
}

/// `idx` of a split available ring, in bytes from the ring's start.
pub const AVAIL_IDX: usize = 2;
/// First entry of a split available ring.
pub const AVAIL_RING: usize = 4;
/// `idx` of a split used ring, in bytes from the ring's start.
pub const USED_IDX: usize = 2;

/// One read posted behind the rings of `rings`.
///
/// The descriptor table is three entries: the 16-byte header, `logical`
/// bytes of device-written data, and a status byte. Addresses in the
/// descriptors are `iova` plus the offset of each part. `logical` is 512
/// or 4096. `None` for any other size, or if an address overflows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadChain {
    /// Bytes from the start of the queue object through the status byte.
    pub bytes: usize,
    /// Offset of the header.
    pub header_at: usize,
    /// Offset of the data.
    pub data_at: usize,
    /// Offset of the status byte.
    pub status_at: usize,
    /// The three descriptors, 48 bytes, already little-endian.
    pub descriptors: [u8; 48],
    /// The header for `T_IN` at `sector`.
    pub header: [u8; HEADER_BYTES],
}

/// Header and status offsets in the queue object, just after the rings.
/// The header is 16-byte aligned. `None` if the offsets overflow.
pub fn queue_parts(rings: Virtqueue) -> Option<(usize, usize)> {
    let header_at = (rings.bytes + 15) & !15;
    let status_at = header_at.checked_add(HEADER_BYTES)?;
    Some((header_at, status_at))
}

/// One request whose payload, if it has one, lives at a separate device
/// address. The header and the status byte sit in the queue object.
///
/// `data` is that address and its length. `None` is a flush: header then
/// status. `device_writes` is set for a read and for `GET_ID`. `None` when
/// an address overflows, or a transfer has no bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chain {
    /// Offset of the header in the queue object.
    pub header_at: usize,
    /// Offset of the status byte in the queue object.
    pub status_at: usize,
    /// The descriptors, little-endian. [`Chain::descriptor_bytes`] of them are live.
    pub descriptors: [u8; 48],
    /// 32 for a flush, 48 when there is a payload.
    pub descriptor_bytes: usize,
    /// The request header.
    pub header: [u8; HEADER_BYTES],
}

/// The descriptors for one request. Addresses in them are device addresses.
pub fn request_chain(
    rings: Virtqueue,
    queue_iova: u64,
    kind: u32,
    sector: u64,
    data: Option<(u64, u32)>,
    device_writes: bool,
) -> Option<Chain> {
    let (header_at, status_at) = queue_parts(rings)?;
    let header_addr = queue_iova.checked_add(header_at as u64)?;
    let status_addr = queue_iova.checked_add(status_at as u64)?;
    let header = header(kind, sector);
    let mut descriptors = [0u8; 48];
    let descriptor_bytes = if let Some((addr, len)) = data {
        if len == 0 {
            return None;
        }
        let flags = DESC_NEXT | if device_writes { DESC_WRITE } else { 0 };
        descriptors[..16].copy_from_slice(&descriptor(header_addr, HEADER_BYTES as u32, DESC_NEXT, 1));
        descriptors[16..32].copy_from_slice(&descriptor(addr, len, flags, 2));
        descriptors[32..48].copy_from_slice(&descriptor(status_addr, 1, DESC_WRITE, 0));
        48
    } else {
        descriptors[..16].copy_from_slice(&descriptor(header_addr, HEADER_BYTES as u32, DESC_NEXT, 1));
        descriptors[16..32].copy_from_slice(&descriptor(status_addr, 1, DESC_WRITE, 0));
        32
    };
    Some(Chain {
        header_at,
        status_at,
        descriptors,
        descriptor_bytes,
        header,
    })
}

/// Where a one-block read sits, and the bytes that name it.
pub fn read_chain(rings: Virtqueue, iova: u64, logical: u32, sector: u64) -> Option<ReadChain> {
    if logical != LOGICAL_512 && logical != LOGICAL_4K {
        return None;
    }
    let header_at = (rings.bytes + 15) & !15;
    let data_at = header_at + HEADER_BYTES;
    let status_at = data_at + logical as usize;
    let bytes = status_at + 1;
    let header_addr = iova.checked_add(header_at as u64)?;
    let data_addr = iova.checked_add(data_at as u64)?;
    let status_addr = iova.checked_add(status_at as u64)?;
    let mut descriptors = [0u8; 48];
    descriptors[..16].copy_from_slice(&descriptor(header_addr, HEADER_BYTES as u32, DESC_NEXT, 1));
    descriptors[16..32].copy_from_slice(&descriptor(
        data_addr,
        logical,
        DESC_NEXT | DESC_WRITE,
        2,
    ));
    descriptors[32..].copy_from_slice(&descriptor(status_addr, 1, DESC_WRITE, 0));
    Some(ReadChain {
        bytes,
        header_at,
        data_at,
        status_at,
        descriptors,
        header: header(T_IN, sector),
    })
}

/// Byte offset of queue 0's notify register inside the notify region.
///
/// `notify_off` is `queue_notify_off`, not a byte offset. A multiplier of
/// zero is a real multiplier: every queue shares the start of the region
/// (virtio 1.2, section 4.1.4.4). The register is two bytes. `None` when
/// that pair does not fit in `length`, or the address is not 2-byte aligned.
pub fn notify_at(notify_off: u16, multiplier: u64, length: u64) -> Option<u64> {
    let at = u64::from(notify_off).checked_mul(multiplier)?;
    let end = at.checked_add(2)?;
    if end > length || at % 2 != 0 {
        None
    } else {
        Some(at)
    }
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
    Some(Virtqueue {
        bytes: device + used,
        desc: 0,
        driver: driver as u64,
        device: device as u64,
    })
}

/// Logical block and writeback byte from the device configuration.
///
/// `features` are what the device offered. A field it did not offer is not
/// read: the logical size is then 0, which [`crate::features_of`] reads as
/// 512, and the writeback byte is 0. `None` when an offered field does not
/// fit in `config`.
pub fn device_config(features: u64, config: &[u8]) -> Option<(u32, u8)> {
    let logical = if features & BLK_SIZE == 0 {
        0
    } else {
        let at = config.get(BLK_SIZE_AT..BLK_SIZE_AT + 4)?;
        u32::from_le_bytes([at[0], at[1], at[2], at[3]])
    };
    let writeback = if features & CONFIG_WCE == 0 {
        0
    } else {
        *config.get(WRITEBACK_AT)?
    };
    Some((logical, writeback))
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
