//! A strict parser for the images this system builds: static, little-endian
//! ELF64 executables (`ET_EXEC`). Only `PT_LOAD` program headers matter.
//!
//! The rules are those of the kernel's loader (`core/src/elf.rs`) and more;
//! docs/domains.md, "Loader (as built)", lists where they differ.

use crate::PAGE;

/// Numbers of an ELF header's `e_machine`.
pub mod machine {
    pub const X86_64: u16 = 62;
    pub const AARCH64: u16 = 183;
}

const HEADER: usize = 64;
const PROGRAM_HEADER: usize = 56;
const LOAD: u32 = 1;
const EXECUTE: u32 = 1;
const WRITE: u32 = 2;

/// The addresses a program's memory may use: `[user_base, user_end)`. Both
/// must be page aligned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub user_base: u64,
    pub user_end: u64,
}

impl Limits {
    /// Nacre's program memory: the kernel's `USER_BASE` and `USER_END`, which
    /// `abi` does not give. A test holds these to the kernel's.
    pub const NACRE: Limits = Limits {
        user_base: 128 << 39,
        user_end: 129 << 39,
    };

    pub(crate) fn valid(&self) -> bool {
        self.user_base.is_multiple_of(PAGE)
            && self.user_end.is_multiple_of(PAGE)
            && self.user_base < self.user_end
    }

    pub(crate) fn holds(&self, start: u64, end: u64) -> bool {
        start >= self.user_base && end <= self.user_end
    }
}

/// How a child may use a mapping. There is no writable and executable one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    ReadOnly,
    ReadWrite,
    ReadExecute,
}

impl Access {
    /// Every mapping of a program can be read.
    pub fn read(self) -> bool {
        true
    }

    pub fn write(self) -> bool {
        self == Access::ReadWrite
    }

    pub fn execute(self) -> bool {
        self == Access::ReadExecute
    }
}

/// Why an image was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElfError {
    /// The limits given are empty or not page aligned.
    BadLimits,
    /// Shorter than an ELF header.
    Truncated,
    /// Not ELF, not 64-bit or not little-endian.
    NotElf64Le,
    /// Not version 1 of ELF.
    Version,
    /// Not `ET_EXEC`.
    NotExecutable,
    /// Built for another architecture.
    WrongMachine,
    /// The ELF header or a program header is not the size ELF64 gives it.
    HeaderSize,
    /// The program header table is empty, extended, or not inside the image.
    ProgramHeaders,
    /// A segment's file bytes are not inside the image.
    FileRange,
    /// A segment has more file bytes than memory.
    FileLargerThanMemory,
    /// A segment is not inside program memory, or its end overflows.
    OutsideUserMemory,
    /// `p_align` is not a power of two, or the address and file offset
    /// disagree modulo it.
    Alignment,
    /// A segment shares a page with the one before it.
    Overlap,
    /// A segment starts below the one before it. ELF has loadable segments
    /// in ascending order of address; any number of them can then be checked
    /// against each other in one pass and with no table.
    Unordered,
    /// A segment is both writable and executable.
    WritableAndExecutable,
    /// The entry point is not inside an executable segment.
    Entry,
}

/// A loadable segment of non-zero size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment<'a> {
    /// Where it starts in the program; not necessarily page aligned.
    pub address: u64,
    /// Its size in memory: `data`, then zeros.
    pub memory_size: u64,
    /// The bytes of the file that start it.
    pub data: &'a [u8],
    pub access: Access,
}

impl Segment<'_> {
    /// The pages it touches, as addresses. A parsed segment's end is inside
    /// program memory, which ends on a page, so neither overflows.
    pub(crate) fn page_range(&self) -> (u64, u64) {
        let start = self.address - self.address % PAGE;
        let end = (self.address + self.memory_size).next_multiple_of(PAGE);
        (start, end)
    }
}

/// An image that passed every check: its entry point and its program
/// headers, which [`Image::segments`] reads again. Nothing is copied out of
/// the image, so it has as many segments as its file holds.
#[derive(Clone, Copy, Debug)]
pub struct Image<'a> {
    entry: u64,
    image: &'a [u8],
    table: &'a [u8],
    limits: Limits,
}

impl<'a> Image<'a> {
    pub fn entry(&self) -> u64 {
        self.entry
    }

    /// The loadable segments of non-zero size, in the order of the program
    /// headers, which is ascending order of address.
    pub fn segments(&self) -> Segments<'a> {
        Segments {
            image: self.image,
            headers: self.table.chunks_exact(PROGRAM_HEADER),
            limits: self.limits,
        }
    }
}

/// The segments of an [`Image`].
#[derive(Clone, Debug)]
pub struct Segments<'a> {
    image: &'a [u8],
    headers: core::slice::ChunksExact<'a, u8>,
    limits: Limits,
}

impl<'a> Iterator for Segments<'a> {
    type Item = Segment<'a>;

    fn next(&mut self) -> Option<Segment<'a>> {
        loop {
            let header = self.headers.next()?;
            // `parse` accepted every header, so none fails here.
            if let Ok(Some(segment)) = segment(self.image, header, &self.limits) {
                return Some(segment);
            }
        }
    }
}

fn field<const N: usize>(bytes: &[u8], at: usize) -> Result<[u8; N], ElfError> {
    at.checked_add(N)
        .and_then(|end| bytes.get(at..end))
        .and_then(|b| b.try_into().ok())
        .ok_or(ElfError::Truncated)
}

fn u16_at(bytes: &[u8], at: usize) -> Result<u16, ElfError> {
    field(bytes, at).map(u16::from_le_bytes)
}

fn u32_at(bytes: &[u8], at: usize) -> Result<u32, ElfError> {
    field(bytes, at).map(u32::from_le_bytes)
}

fn u64_at(bytes: &[u8], at: usize) -> Result<u64, ElfError> {
    field(bytes, at).map(u64::from_le_bytes)
}

/// The `length` bytes of `image` at `offset`, if they are all there.
fn range(image: &[u8], offset: u64, length: u64) -> Option<&[u8]> {
    let start = usize::try_from(offset).ok()?;
    let end = start.checked_add(usize::try_from(length).ok()?)?;
    image.get(start..end)
}

/// Checks `image`, built for `machine`, against `limits`.
pub fn parse<'a>(image: &'a [u8], machine: u16, limits: &Limits) -> Result<Image<'a>, ElfError> {
    if !limits.valid() {
        return Err(ElfError::BadLimits);
    }
    if image.len() < HEADER {
        return Err(ElfError::Truncated);
    }
    // Magic, class 64, little-endian.
    if image[..6] != *b"\x7fELF\x02\x01" {
        return Err(ElfError::NotElf64Le);
    }
    if image[6] != 1 || u32_at(image, 20)? != 1 {
        return Err(ElfError::Version);
    }
    if u16_at(image, 16)? != 2 {
        return Err(ElfError::NotExecutable);
    }
    if u16_at(image, 18)? != machine {
        return Err(ElfError::WrongMachine);
    }
    if usize::from(u16_at(image, 52)?) != HEADER
        || usize::from(u16_at(image, 54)?) != PROGRAM_HEADER
    {
        return Err(ElfError::HeaderSize);
    }
    let entry = u64_at(image, 24)?;
    let count = u16_at(image, 56)?;
    // 0xffff says the count is elsewhere (PN_XNUM).
    if count == 0 || count == u16::MAX {
        return Err(ElfError::ProgramHeaders);
    }
    let table = range(
        image,
        u64_at(image, 32)?,
        u64::from(count) * PROGRAM_HEADER as u64,
    )
    .ok_or(ElfError::ProgramHeaders)?;

    let mut entry_is_code = false;
    // The pages of the last segment: the next is wholly above them.
    let mut last: Option<(u64, u64)> = None;
    for header in table.chunks_exact(PROGRAM_HEADER) {
        let Some(segment) = segment(image, header, limits)? else {
            continue;
        };
        let (start, page_end) = segment.page_range();
        if let Some((from, to)) = last {
            if start < from {
                return Err(ElfError::Unordered);
            }
            if start < to {
                return Err(ElfError::Overlap);
            }
        }
        last = Some((start, page_end));
        let end = segment.address + segment.memory_size;
        entry_is_code |= segment.access.execute() && (segment.address..end).contains(&entry);
    }
    if !entry_is_code {
        return Err(ElfError::Entry);
    }
    Ok(Image {
        entry,
        image,
        table,
        limits: *limits,
    })
}

/// The segment program header `header` of `image` describes: `None` if it is
/// not loadable or loads nothing, an error if it is not acceptable.
fn segment<'a>(
    image: &'a [u8],
    header: &[u8],
    limits: &Limits,
) -> Result<Option<Segment<'a>>, ElfError> {
    if u32_at(header, 0)? != LOAD {
        return Ok(None);
    }
    let flags = u32_at(header, 4)?;
    let offset = u64_at(header, 8)?;
    let address = u64_at(header, 16)?;
    let file_size = u64_at(header, 32)?;
    let memory_size = u64_at(header, 40)?;
    let align = u64_at(header, 48)?;

    if file_size > memory_size {
        return Err(ElfError::FileLargerThanMemory);
    }
    address
        .checked_add(memory_size)
        .filter(|&end| limits.holds(address, end))
        .ok_or(ElfError::OutsideUserMemory)?;
    let data = range(image, offset, file_size).ok_or(ElfError::FileRange)?;
    if align > 1 && (!align.is_power_of_two() || address % align != offset % align) {
        return Err(ElfError::Alignment);
    }
    let access = match (flags & EXECUTE != 0, flags & WRITE != 0) {
        (true, true) => return Err(ElfError::WritableAndExecutable),
        (true, false) => Access::ReadExecute,
        (false, true) => Access::ReadWrite,
        (false, false) => Access::ReadOnly,
    };
    if memory_size == 0 {
        return Ok(None);
    }
    Ok(Some(Segment {
        address,
        memory_size,
        data,
        access,
    }))
}
