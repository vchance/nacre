//! Reads an ELF executable and loads it at the addresses it was linked at: its
//! loadable segments and entry point. A position independent one is taken as
//! it stands, with no slide: the linker has written what each relocation
//! gives at none into the bytes (`kernel/build.rs` checks it). Portable.
//!
//! Only the kernel uses this, for the programs built into it. The design
//! (ARCHITECTURE.md section 9) moves loading out to a parent program later.
#![forbid(unsafe_code)]

use crate::arch::Arch;
use crate::frames::Frame;
use crate::mm::{Kind, PAGE};
use crate::space::{AddressSpace, USER_BASE, USER_END};

const LOAD: u32 = 1;
const GNU_RELRO: u32 = 0x6474_e552;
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

/// One loadable segment: `memory_size` bytes of program memory from `start`,
/// of which the first `file.len()` are `file` and the rest zero.
#[derive(Clone, Copy, Debug)]
pub struct Segment<'a> {
    pub start: usize,
    pub memory_size: usize,
    pub file: &'a [u8],
    pub kind: Kind,
}

impl Segment<'_> {
    /// The first page it touches, and the end of the last.
    pub fn pages(&self) -> (usize, usize) {
        let end = self.start + self.memory_size;
        (self.start - self.start % PAGE, end.next_multiple_of(PAGE))
    }

    /// Writes into `bytes`, the page at `page`, the part of the file that
    /// falls in it.
    pub fn fill(&self, page: usize, bytes: &mut [u8]) {
        let from = page.max(self.start);
        let to = (page + PAGE).min(self.start + self.file.len());
        if from < to {
            bytes[from - page..to - page]
                .copy_from_slice(&self.file[from - self.start..to - self.start]);
        }
    }
}

/// Checks the image and gives every loadable segment to `each`, in the order
/// of the program headers; returns the entry point. Nothing says the segments
/// do not share a page: mapping the second finds out.
pub fn segments<'a, A: Arch>(
    image: &'a [u8],
    mut each: impl FnMut(Segment<'a>) -> Result<(), &'static str>,
) -> Result<usize, &'static str> {
    if image.get(..6) != Some(b"\x7fELF\x02\x01") || !matches!(u16_at(image, 16)?, 2 | 3) {
        return Err("not a 64-bit little-endian executable");
    }
    if u16_at(image, 18)? != A::ELF_MACHINE {
        return Err("built for another architecture");
    }
    let entry = usize_at(image, 24)?;
    let table = usize_at(image, 32)?;
    let entry_size = usize::from(u16_at(image, 54)?);
    let count = usize::from(u16_at(image, 56)?);
    // The segment that is read-only once relocated, as it is here.
    let mut relro = None;
    // A header that cannot be read is left to the loop below to refuse.
    for i in 0..if u16_at(image, 16)? == 3 { count } else { 0 } {
        let Some(header) = table.checked_add(i * entry_size) else {
            break;
        };
        if u32_at(image, header).is_ok_and(|kind| kind == GNU_RELRO) && usize_at(image, header + 40)? != 0 {
            relro = Some(usize_at(image, header + 16)?);
        }
    }
    for i in 0..count {
        let header = i.checked_mul(entry_size).and_then(|at| table.checked_add(at)).ok_or("program header table too large")?;
        // The fields below are at most 56 bytes in.
        header.checked_add(64).ok_or("program header table too large")?;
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
            (false, true) if relro == Some(start) => Kind::ReadOnly,
            (false, true) => Kind::Data,
            (false, false) => Kind::ReadOnly,
        };
        each(Segment {
            start,
            memory_size,
            file,
            kind,
        })?;
    }
    if !(USER_BASE..USER_END).contains(&entry) {
        return Err("entry point outside program memory");
    }
    Ok(entry)
}

/// Maps every loadable segment in pages of their own, each given to `keep`,
/// whose they are (the space owns only its tables), and returns the entry
/// point. For the tests and the fuzzer; the kernel loads a program into
/// memory objects (`Scheduler::spawn`).
pub fn load<A: Arch>(
    image: &[u8],
    space: &mut AddressSpace<A>,
    mut keep: impl FnMut(Frame),
) -> Result<usize, &'static str> {
    segments::<A>(image, |segment| {
        let (mut page, end) = segment.pages();
        while page < end {
            let frame = space
                .map_fresh(page, segment.kind, |bytes| segment.fill(page, bytes))
                .ok_or("out of memory, or segments share a page")?;
            keep(frame);
            page += PAGE;
        }
        Ok(())
    })
}
