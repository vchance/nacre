//! Numbers from virtio 1.2. Feature and request-type values are the
//! specification's; this file does not copy its tables.

use crate::requests::{Request, SLOT_DESCRIPTORS};

/// Bytes in the sector the request header names. Always 512, whatever the
/// device's logical block is (virtio 1.2, section 5.2).
pub const SECTOR: u64 = 512;
/// A logical block this driver accepts.
pub const LOGICAL_512: u32 = 512;
/// A logical block this driver accepts.
pub const LOGICAL_4K: u32 = 4096;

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
/// Transitional block device.
pub const DEV_TRANSITIONAL: u16 = 0x1001;
/// Non-transitional block device, which `disable-legacy=on` selects.
pub const DEV_MODERN: u16 = 0x1042;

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
pub const QUEUE_WANT: u16 = 64;

/// The queue size to ask for: `min(max, 64)`, when that is a non-zero power
/// of two. `None` when the device offers nothing this driver can program.
pub fn queue_size(max: u16) -> Option<u16> {
    nacre_virtio::queue_size(max, QUEUE_WANT)
}

pub use nacre_virtio::{
    descriptor, notify_at, virtqueue, Virtqueue, ACCESS_PLATFORM, AVAIL_IDX, AVAIL_RING, DESC_NEXT,
    DESC_WRITE, USED_IDX, VENDOR, VERSION_1,
};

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

/// Where the headers and status bytes of a queue's requests are, from the
/// start of the queue object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Parts {
    /// The headers, one after the other, 16-byte aligned.
    pub header_at: usize,
    /// The status bytes, one after the other.
    pub status_at: usize,
    /// The first byte after them.
    pub end: usize,
}

/// The headers and status bytes of `depth` requests, just after the rings.
/// `None` if the offsets overflow.
pub fn queue_parts(rings: Virtqueue, depth: usize) -> Option<Parts> {
    let header_at = rings.bytes.checked_add(15)? & !15;
    let status_at = header_at.checked_add(HEADER_BYTES.checked_mul(depth)?)?;
    Some(Parts { header_at, status_at, end: status_at.checked_add(depth)? })
}

/// One request whose payload, if it has one, lives at a separate device
/// address. The descriptors, the header and the status byte sit in the queue
/// object, at the places of the request's slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chain {
    /// The first descriptor's number: what the rings call the request.
    pub head: u16,
    /// Offset of the descriptors in the queue object.
    pub descriptors_at: usize,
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

/// The descriptors for one request in the first of `(slot, depth)`. Addresses in
/// them are device addresses. `None` when there is no such slot, an address
/// overflows, or a transfer has no bytes.
pub fn request_chain(
    rings: Virtqueue,
    queue_iova: u64,
    (slot, depth): (usize, usize),
    request: &Request,
) -> Option<Chain> {
    if slot >= depth {
        return None;
    }
    let parts = queue_parts(rings, depth)?;
    let header_at = parts.header_at + slot * HEADER_BYTES;
    let status_at = parts.status_at + slot;
    let descriptors_at = rings.desc as usize + slot * SLOT_DESCRIPTORS * 16;
    if descriptors_at + SLOT_DESCRIPTORS * 16 > rings.driver as usize {
        return None;
    }
    let head = u16::try_from(slot * SLOT_DESCRIPTORS).ok()?;
    let header_addr = queue_iova.checked_add(header_at as u64)?;
    let status_addr = queue_iova.checked_add(status_at as u64)?;
    let mut descriptors = [0u8; 48];
    descriptors[..16].copy_from_slice(&descriptor(header_addr, HEADER_BYTES as u32, DESC_NEXT, head + 1));
    let descriptor_bytes = if let Some((addr, len)) = request.data {
        if len == 0 || addr.checked_add(u64::from(len)).is_none() {
            return None;
        }
        let flags = DESC_NEXT | if request.device_writes { DESC_WRITE } else { 0 };
        descriptors[16..32].copy_from_slice(&descriptor(addr, len, flags, head + 2));
        descriptors[32..48].copy_from_slice(&descriptor(status_addr, 1, DESC_WRITE, 0));
        48
    } else {
        descriptors[16..32].copy_from_slice(&descriptor(status_addr, 1, DESC_WRITE, 0));
        32
    };
    let header = header(request.kind, request.sector);
    Some(Chain { head, descriptors_at, header_at, status_at, descriptors, descriptor_bytes, header })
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

pub(crate) fn read_header(bytes: &[u8]) -> Option<(u32, u64)> {
    if bytes.len() < HEADER_BYTES {
        return None;
    }
    let kind = u32::from_le_bytes(bytes[..4].try_into().ok()?);
    let sector = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
    Some((kind, sector))
}
