//! The two Identify structures, as far as the driver reads them. The drive
//! wrote them: nothing here is trusted further than it is checked.

use crate::{FIRMWARE_BYTES, MODEL_BYTES, SERIAL_BYTES};

/// Identify Controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControllerData {
    /// Serial number, padded with spaces.
    pub serial: [u8; SERIAL_BYTES],
    /// Model number, padded with spaces.
    pub model: [u8; MODEL_BYTES],
    /// Firmware revision, padded with spaces.
    pub firmware: [u8; FIRMWARE_BYTES],
    /// Maximum Data Transfer Size: a power of two of minimum pages, 0 for no
    /// limit.
    pub mdts: u8,
    /// Number of namespaces.
    pub namespaces: u32,
    /// A volatile write cache is present.
    pub volatile_cache: bool,
}

/// Identify Namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NamespaceData {
    /// Size in logical blocks.
    pub blocks: u64,
    /// Bytes of a logical block.
    pub block_bytes: u32,
    /// Metadata bytes a block.
    pub metadata: u16,
}

/// Bytes of either structure that the parsers read, at least. A program's
/// stack is small, so the driver copies no more than this.
pub const IDENTIFY_READ: usize = 1024;

impl ControllerData {
    /// From the first [`IDENTIFY_READ`] bytes. `None` if there are fewer.
    pub fn parse(bytes: &[u8]) -> Option<ControllerData> {
        let bytes = bytes.get(..IDENTIFY_READ)?;
        Some(ControllerData {
            serial: bytes[4..24].try_into().ok()?,
            model: bytes[24..64].try_into().ok()?,
            firmware: bytes[64..72].try_into().ok()?,
            mdts: bytes[77],
            namespaces: u32::from_le_bytes(bytes[516..520].try_into().ok()?),
            volatile_cache: bytes[525] & 1 != 0,
        })
    }
}

impl NamespaceData {
    /// From the first [`IDENTIFY_READ`] bytes. `None` for a format this driver cannot read: no
    /// blocks, a block that is not 512 or 4096, or a format past the table.
    pub fn parse(bytes: &[u8]) -> Option<NamespaceData> {
        let bytes = bytes.get(..IDENTIFY_READ)?;
        let blocks = u64::from_le_bytes(bytes[..8].try_into().ok()?);
        let flbas = bytes[26];
        let index = usize::from(flbas & 0xf | (flbas >> 5 & 3) << 4);
        if index > usize::from(bytes[25]) || index >= 64 {
            return None;
        }
        let format = bytes.get(128 + index * 4..132 + index * 4)?;
        let shift = format[2];
        if blocks == 0 || (shift != 9 && shift != 12) {
            return None;
        }
        Some(NamespaceData {
            blocks,
            block_bytes: 1 << shift,
            metadata: u16::from_le_bytes([format[0], format[1]]),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostile_buffers_do_not_panic() {
        let mut x = 1u64;
        let mut page = [0u8; 4096];
        for round in 0..20_000 {
            for byte in &mut page[..600] {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                *byte = if round % 2 == 0 { (x >> 56) as u8 } else { 0xff };
            }
            let _ = ControllerData::parse(&page);
            if let Some(n) = NamespaceData::parse(&page) {
                assert!(n.blocks > 0 && (n.block_bytes == 512 || n.block_bytes == 4096));
            }
        }
        assert_eq!(ControllerData::parse(&page[..100]), None);
        assert_eq!(NamespaceData::parse(&page[..100]), None);
    }
}
