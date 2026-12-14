//! Makes ELF images for the tests.

use loader::{Limits, machine};

pub const BASE: u64 = Limits::NACRE.user_base;
pub const X: u32 = 1;
pub const W: u32 = 2;
pub const R: u32 = 4;

#[derive(Clone, Copy, Debug)]
pub struct Seg {
    pub kind: u32,
    pub flags: u32,
    /// From the start of the payload.
    pub offset: u64,
    pub address: u64,
    pub file_size: u64,
    pub memory_size: u64,
    pub align: u64,
}

pub fn seg(flags: u32, address: u64, file_size: u64, memory_size: u64) -> Seg {
    Seg {
        kind: 1,
        flags,
        offset: 0,
        address,
        file_size,
        memory_size,
        align: 1,
    }
}

pub fn put(image: &mut [u8], at: usize, bytes: &[u8]) {
    image[at..at + bytes.len()].copy_from_slice(bytes);
}

/// The header, the program headers, then `payload`.
pub fn image(entry: u64, segments: &[Seg], payload: &[u8]) -> Vec<u8> {
    let table_end = 64 + 56 * segments.len();
    let mut image = vec![0u8; table_end];
    put(&mut image, 0, b"\x7fELF\x02\x01\x01");
    put(&mut image, 16, &2u16.to_le_bytes());
    put(&mut image, 18, &machine::AARCH64.to_le_bytes());
    put(&mut image, 20, &1u32.to_le_bytes());
    put(&mut image, 24, &entry.to_le_bytes());
    put(&mut image, 32, &64u64.to_le_bytes());
    put(&mut image, 52, &64u16.to_le_bytes());
    put(&mut image, 54, &56u16.to_le_bytes());
    put(&mut image, 56, &(segments.len() as u16).to_le_bytes());
    for (i, s) in segments.iter().enumerate() {
        let h = 64 + 56 * i;
        put(&mut image, h, &s.kind.to_le_bytes());
        put(&mut image, h + 4, &s.flags.to_le_bytes());
        let offset = s.offset.wrapping_add(table_end as u64);
        put(&mut image, h + 8, &offset.to_le_bytes());
        put(&mut image, h + 16, &s.address.to_le_bytes());
        put(&mut image, h + 32, &s.file_size.to_le_bytes());
        put(&mut image, h + 40, &s.memory_size.to_le_bytes());
        put(&mut image, h + 48, &s.align.to_le_bytes());
    }
    image.extend_from_slice(payload);
    image
}
