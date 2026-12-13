//! Loads a static ELF executable into an address space. Portable.
//!
//! Only the kernel uses this, for the programs built into it. The design
//! (ARCHITECTURE.md section 9) moves loading out to a parent program later.
#![forbid(unsafe_code)]

use crate::arch::Arch;
use crate::mm::{Kind, PAGE};
use crate::space::{AddressSpace, USER_BASE, USER_END};

const LOAD: u32 = 1;
const EXECUTE: u32 = 1;
const WRITE: u32 = 2;

fn field<const N: usize>(image: &[u8], offset: usize) -> Result<[u8; N], &'static str> {
    let end = offset.checked_add(N).ok_or("truncated")?;
    image
        .get(offset..end)
        .ok_or("truncated")?
        .try_into()
        .map_err(|_| "truncated")
}

fn u16_at(image: &[u8], offset: usize) -> Result<u16, &'static str> {
    field(image, offset).map(u16::from_le_bytes)
}

fn u32_at(image: &[u8], offset: usize) -> Result<u32, &'static str> {
    field(image, offset).map(u32::from_le_bytes)
}

fn usize_at(image: &[u8], offset: usize) -> Result<usize, &'static str> {
    let value = field(image, offset).map(u64::from_le_bytes)?;
    usize::try_from(value).map_err(|_| "value too large")
}

/// Maps every loadable segment and returns the entry point.
pub fn load<A: Arch>(image: &[u8], space: &mut AddressSpace<A>) -> Result<usize, &'static str> {
    if image.get(..6) != Some(b"\x7fELF\x02\x01") || u16_at(image, 16)? != 2 {
        return Err("not a 64-bit little-endian executable");
    }
    if u16_at(image, 18)? != A::ELF_MACHINE {
        return Err("built for another architecture");
    }
    let entry = usize_at(image, 24)?;
    let table = usize_at(image, 32)?;
    let entry_size = usize::from(u16_at(image, 54)?);
    for i in 0..usize::from(u16_at(image, 56)?) {
        let header = table + i * entry_size;
        if u32_at(image, header)? != LOAD {
            continue;
        }
        let flags = u32_at(image, header + 4)?;
        let offset = usize_at(image, header + 8)?;
        let start = usize_at(image, header + 16)?;
        let file_size = usize_at(image, header + 32)?;
        let memory_size = usize_at(image, header + 40)?;

        let end = start.checked_add(memory_size).ok_or("segment too large")?;
        if file_size > memory_size || start < USER_BASE || end > USER_END {
            return Err("segment outside program memory");
        }
        let file_end = offset.checked_add(file_size).ok_or("truncated")?;
        let file = image.get(offset..file_end).ok_or("truncated")?;
        let kind = match (flags & EXECUTE != 0, flags & WRITE != 0) {
            (true, true) => return Err("segment both writable and executable"),
            (true, false) => Kind::Code,
            (false, true) => Kind::Data,
            (false, false) => Kind::ReadOnly,
        };

        let mut page = start - start % PAGE;
        while page < end {
            let address = space
                .map(page, kind, |bytes| {
                    // The part of the file that falls in this page.
                    let from = page.max(start);
                    let to = (page + PAGE).min(start + file_size);
                    if from < to {
                        bytes[from - page..to - page]
                            .copy_from_slice(&file[from - start..to - start]);
                    }
                })
                .ok_or("out of memory, or segments share a page")?;
            if matches!(kind, Kind::Code) {
                A::sync_code(address, PAGE);
            }
            page += PAGE;
        }
    }
    if !(USER_BASE..USER_END).contains(&entry) {
        return Err("entry point outside program memory");
    }
    Ok(entry)
}
