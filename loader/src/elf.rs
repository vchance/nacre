//! A strict parser for the images this system builds: little-endian ELF64
//! executables, static (`ET_EXEC`) or position independent (`ET_DYN`). The
//! program headers that matter are `PT_LOAD`, and in a position independent
//! image `PT_DYNAMIC`, for its relocations, and `PT_GNU_RELRO`.
//!
//! A position independent image may be moved from the addresses it was linked
//! at by a *slide* ([`Image::slid`]). The only relocation is the relative one:
//! eight bytes that hold an address of the image, to which the slide is added.
//! The parent writes them into the bytes it copies, so no program relocates
//! itself and no code is ever written.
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
/// The bytes of one program header.
pub const PROGRAM_HEADER: usize = 56;
const LOAD: u32 = 1;
const DYNAMIC: u32 = 2;
const GNU_RELRO: u32 = 0x6474_e552;
/// Program headers a position independent image may not have: an interpreter
/// or thread-local storage, which nothing here provides.
const INTERP: u32 = 3;
const TLS: u32 = 7;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
/// An `Elf64_Rela`: where, what kind, what value.
const RELA: usize = 24;
/// The bytes of a relocated address.
const WORD: u64 = 8;

/// `R_X86_64_RELATIVE` or `R_AARCH64_RELATIVE`, with no symbol; `None` for a
/// machine whose images are not relocated here.
fn relative(machine: u16) -> Option<u64> {
    match machine {
        machine::X86_64 => Some(8),
        machine::AARCH64 => Some(1027),
        _ => None,
    }
}

/// Entries of a dynamic section.
mod tag {
    pub const NULL: u64 = 0;
    pub const PLTRELSZ: u64 = 2;
    pub const RELA: u64 = 7;
    pub const RELASZ: u64 = 8;
    pub const RELAENT: u64 = 9;
    pub const REL: u64 = 17;
    pub const RELSZ: u64 = 18;
    pub const TEXTREL: u64 = 22;
    pub const JMPREL: u64 = 23;
    pub const FLAGS: u64 = 30;
    pub const NEEDED: u64 = 1;
    pub const INIT: u64 = 12;
    pub const FINI: u64 = 13;
    pub const INIT_ARRAY: u64 = 25;
    pub const FINI_ARRAY: u64 = 26;
    pub const PREINIT_ARRAY: u64 = 32;
    /// Android's packed tables: `REL`, its size, `RELA`, its size, and `RELR`
    /// and its size.
    pub const ANDROID_REL: u64 = 0x6000_000f;
    pub const ANDROID_RELSZ: u64 = 0x6000_0010;
    pub const ANDROID_RELA: u64 = 0x6000_0011;
    pub const ANDROID_RELASZ: u64 = 0x6000_0012;
    pub const ANDROID_RELR: u64 = 0x6fff_e000;
    pub const ANDROID_RELRSZ: u64 = 0x6fff_e001;
    pub const RELRSZ: u64 = 35;
    pub const RELR: u64 = 36;
    /// The bit of `FLAGS` that says code is relocated.
    pub const DF_TEXTREL: u64 = 4;
}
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
    /// Neither `ET_EXEC` nor `ET_DYN`.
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
    /// The dynamic section, or the relocation table it names, is not inside
    /// the image, is not where a table may be (in a segment that is neither
    /// writable nor executable), is misaligned or not a whole number of
    /// entries, or there are two.
    RelocationTable,
    /// A position independent image that asks for something no loader here
    /// does: an interpreter, thread-local storage, a library, or functions
    /// run before or after it.
    Needs,
    /// A relocation of another kind than the relative one.
    RelocationKind,
    /// A relocation of something other than eight aligned bytes of a writable
    /// segment's file bytes, or one that is not above the one before it.
    RelocationTarget,
    /// `PT_GNU_RELRO` covers something other than one whole writable segment,
    /// or there are two.
    Relro,
    /// A slide of an image that cannot be moved, one that is not of whole
    /// pages, or one that takes a segment, the entry or a relocated address
    /// out of program memory or past the end of the numbers.
    Slide,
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
    /// What the parent is to write into its copy of `data`.
    pub relocations: Relocations<'a>,
    pub access: Access,
}

/// The relocations of one segment: entries of the image's table, checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Relocations<'a> {
    table: &'a [u8],
    /// The segment's address as linked, and the bytes of the file in it.
    start: u64,
    length: u64,
    slide: u64,
}

impl<'a> Relocations<'a> {
    /// No relocations.
    pub const NONE: Relocations<'static> = Relocations { table: &[], start: 0, length: 0, slide: 0 };

    /// Each as where in the segment's `data` eight bytes go, and their value,
    /// little-endian.
    pub fn iter(&self) -> impl Iterator<Item = (u64, u64)> + use<'a> {
        let Relocations { table, start, length, slide } = *self;
        // The table is in ascending order of target, so the segment's are one
        // run of it.
        let first = lower_bound(table, start);
        table[first * RELA..]
            .chunks_exact(RELA)
            .map_while(move |entry| {
                let (target, value) = (word(entry, 0), word(entry, 16));
                let at = target.checked_sub(start).filter(|&at| at < length)?;
                Some((at, value.wrapping_add(slide)))
            })
    }
}

/// The index of the first entry of `table` whose target is not below `address`.
fn lower_bound(table: &[u8], address: u64) -> usize {
    let (mut low, mut high) = (0, table.len() / RELA);
    while low < high {
        let middle = low + (high - low) / 2;
        if word(table, middle * RELA) < address {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    low
}

/// The eight bytes at `at`, or zero past the end.
fn word(bytes: &[u8], at: usize) -> u64 {
    u64_at(bytes, at).unwrap_or(0)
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
    moving: Moving<'a>,
    slide: u64,
}

/// What a position independent image says of being moved.
#[derive(Clone, Copy, Debug)]
struct Moving<'a> {
    position_independent: bool,
    relocations: &'a [u8],
    /// The address of the segment that is read-only once relocated.
    relro: Option<u64>,
}

impl<'a> Image<'a> {
    /// The entry point, at the slide.
    pub fn entry(&self) -> u64 {
        self.entry.wrapping_add(self.slide)
    }

    /// Whether the image may be loaded at a slide other than 0.
    pub fn position_independent(&self) -> bool {
        self.moving.position_independent
    }

    /// The pages from the first of the lowest segment to the end of the
    /// highest, as linked: what a slide moves together.
    pub fn span(&self) -> (u64, u64) {
        let mut segments = Image { slide: 0, ..*self }.segments();
        // An image that was parsed has a segment, the one with the entry.
        let Some(first) = segments.next() else { return (0, 0) };
        let (start, mut end) = first.page_range();
        for segment in segments {
            end = segment.page_range().1;
        }
        (start, end)
    }

    /// The image moved up by `slide` from where it was linked.
    pub fn slid(&self, slide: u64) -> Result<Image<'a>, ElfError> {
        if slide == 0 {
            return Ok(Image { slide, ..*self });
        }
        if !self.moving.position_independent || !slide.is_multiple_of(PAGE) {
            return Err(ElfError::Slide);
        }
        let (start, end) = self.span();
        let moved = |at: u64| at.checked_add(slide);
        match (moved(start), moved(end)) {
            (Some(from), Some(to)) if self.limits.holds(from, to) => {}
            _ => return Err(ElfError::Slide),
        }
        // The addresses the image holds may point just past it, not anywhere.
        if self
            .moving
            .relocations
            .chunks_exact(RELA)
            .any(|entry| moved(word(entry, 16)).is_none_or(|value| value > self.limits.user_end))
        {
            return Err(ElfError::Slide);
        }
        Ok(Image { slide, ..*self })
    }

    /// This image, of [`parse_needing`] and already moved, with `table` to
    /// write into it: entries of 24 bytes as of `DT_RELA`, each an address as
    /// linked and, in the third word, a value to which the slide is added.
    /// They are in ascending order, and each in the file bytes of a writable
    /// segment.
    pub fn with_relocations<'b>(self, table: &'b [u8]) -> Result<Image<'b>, ElfError>
    where
        'a: 'b,
    {
        if !self.moving.position_independent || !table.len().is_multiple_of(RELA) {
            return Err(ElfError::RelocationTable);
        }
        // The one that is read-only once written is among them.
        let relro = self.moving.relro;
        let mut writable = Image { slide: 0, ..self }
            .segments()
            .filter(move |s| s.access == Access::ReadWrite || Some(s.address) == relro);
        let mut under = writable.next();
        let mut above = 0;
        for entry in table.chunks_exact(RELA) {
            let target = word(entry, 0);
            let end = target.checked_add(WORD).ok_or(ElfError::RelocationTarget)?;
            if !target.is_multiple_of(WORD) || target < above {
                return Err(ElfError::RelocationTarget);
            }
            above = end;
            while under.is_some_and(|s| s.address + s.data.len() as u64 <= target) {
                under = writable.next();
            }
            if !under.is_some_and(|s| target >= s.address && end <= s.address + s.data.len() as u64) {
                return Err(ElfError::RelocationTarget);
            }
        }
        Ok(Image { moving: Moving { relocations: table, ..self.moving }, ..self })
    }

    /// The loadable segments of non-zero size, in the order of the program
    /// headers, which is ascending order of address.
    pub fn segments(&self) -> Segments<'a> {
        Segments {
            image: self.image,
            headers: self.table.chunks_exact(PROGRAM_HEADER),
            limits: self.limits,
            moving: self.moving,
            slide: self.slide,
        }
    }
}

/// The segments of an [`Image`].
#[derive(Clone, Debug)]
pub struct Segments<'a> {
    image: &'a [u8],
    headers: core::slice::ChunksExact<'a, u8>,
    limits: Limits,
    moving: Moving<'a>,
    slide: u64,
}

impl<'a> Iterator for Segments<'a> {
    type Item = Segment<'a>;

    fn next(&mut self) -> Option<Segment<'a>> {
        loop {
            let header = self.headers.next()?;
            // `parse` accepted every header, so none fails here.
            if let Ok(Some(mut segment)) = segment(self.image, header, &self.limits) {
                if !self.moving.relocations.is_empty() {
                    segment.relocations = Relocations {
                        table: self.moving.relocations,
                        start: segment.address,
                        length: segment.data.len() as u64,
                        slide: self.slide,
                    };
                }
                if self.moving.relro == Some(segment.address) {
                    segment.access = Access::ReadOnly;
                }
                segment.address = segment.address.wrapping_add(self.slide);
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

/// The file header of an ELF64 image built for `machine`, checked: its type
/// (`ET_EXEC`, 2, or `ET_DYN`, 3) and its program headers, [`PROGRAM_HEADER`]
/// bytes each. For [`parse`] and for what reads a shared library.
pub fn headers(image: &[u8], machine: u16) -> Result<(u16, &[u8]), ElfError> {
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
    let kind = u16_at(image, 16)?;
    if kind != ET_EXEC && kind != ET_DYN {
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
    Ok((kind, table))
}

/// Checks `image`, built for `machine`, against `limits`.
pub fn parse<'a>(image: &'a [u8], machine: u16, limits: &Limits) -> Result<Image<'a>, ElfError> {
    read(image, machine, limits, false)
}

fn read<'a>(image: &'a [u8], machine: u16, limits: &Limits, needing: bool) -> Result<Image<'a>, ElfError> {
    if !limits.valid() {
        return Err(ElfError::BadLimits);
    }
    let (kind, table) = headers(image, machine)?;
    let entry = u64_at(image, 24)?;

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
    let moving = if kind == ET_DYN {
        moving(image, table, machine, limits, needing)?
    } else if needing {
        return Err(ElfError::Needs);
    } else {
        Moving {
            position_independent: false,
            relocations: &[],
            relro: None,
        }
    };
    Ok(Image {
        entry,
        image,
        table,
        limits: *limits,
        moving,
        slide: 0,
    })
}

/// As [`parse`], of a position independent program that needs libraries, whose
/// starter finds what goes into it: its dynamic section is not read, and it has
/// no relocations until [`Image::with_relocations`].
pub fn parse_needing<'a>(image: &'a [u8], machine: u16, limits: &Limits) -> Result<Image<'a>, ElfError> {
    read(image, machine, limits, true)
}

/// The relocations and the read-only-once-relocated segment of a position
/// independent image whose `PT_LOAD` headers, in `headers`, have been checked.
fn moving<'a>(
    image: &'a [u8],
    headers: &'a [u8],
    machine: u16,
    limits: &Limits,
    needing: bool,
) -> Result<Moving<'a>, ElfError> {
    let mut dynamic = None;
    let mut relro = None;
    for header in headers.chunks_exact(PROGRAM_HEADER) {
        match u32_at(header, 0)? {
            DYNAMIC => {
                let section = range(image, u64_at(header, 8)?, u64_at(header, 32)?);
                if dynamic.replace(section.ok_or(ElfError::RelocationTable)?).is_some() {
                    return Err(ElfError::RelocationTable);
                }
            }
            // One of no size covers nothing.
            GNU_RELRO if u64_at(header, 40)? != 0 => {
                let covered = (u64_at(header, 16)?, u64_at(header, 40)?);
                if relro.replace(covered).is_some() {
                    return Err(ElfError::Relro);
                }
            }
            INTERP | TLS => return Err(ElfError::Needs),
            _ => {}
        }
    }
    let segments = || {
        headers
            .chunks_exact(PROGRAM_HEADER)
            .filter_map(|header| segment(image, header, limits).ok().flatten())
    };
    // Whole segments only: the pages of one are one object with one access.
    let relro = match relro {
        None => None,
        Some((address, size)) => {
            let covered = segments().find(|s| s.address == address && s.access == Access::ReadWrite);
            let end = address.checked_add(size).ok_or(ElfError::Relro)?;
            match covered {
                // From its first byte to its last, and not past its pages.
                Some(s) if end >= s.address + s.memory_size && end <= s.page_range().1 => Some(address),
                _ => return Err(ElfError::Relro),
            }
        }
    };

    let dynamic = dynamic.filter(|_| !needing);
    let (mut at, mut size, mut entry) = (None, None, None);
    for pair in dynamic.unwrap_or(&[]).chunks_exact(16) {
        let value = word(pair, 8);
        let kept = match word(pair, 0) {
            tag::NULL => break,
            tag::RELA => &mut at,
            tag::RELASZ => &mut size,
            tag::RELAENT => &mut entry,
            tag::NEEDED | tag::INIT | tag::FINI | tag::INIT_ARRAY | tag::FINI_ARRAY | tag::PREINIT_ARRAY => {
                return Err(ElfError::Needs);
            }
            tag::ANDROID_REL | tag::ANDROID_RELSZ | tag::ANDROID_RELA | tag::ANDROID_RELASZ | tag::ANDROID_RELR
            | tag::ANDROID_RELRSZ => return Err(ElfError::RelocationKind),
            tag::REL | tag::RELSZ | tag::JMPREL | tag::PLTRELSZ | tag::TEXTREL | tag::RELR | tag::RELRSZ => {
                return Err(ElfError::RelocationKind);
            }
            tag::FLAGS if value & tag::DF_TEXTREL != 0 => return Err(ElfError::RelocationKind),
            _ => continue,
        };
        if kept.replace(value).is_some() {
            return Err(ElfError::RelocationTable);
        }
    }
    let mut found = Moving {
        position_independent: true,
        relocations: &[],
        relro,
    };
    let (at, size) = match (at, size, entry) {
        (None, None, None) => return Ok(found),
        (Some(at), Some(size), Some(entry)) if entry == RELA as u64 => (at, size),
        _ => return Err(ElfError::RelocationTable),
    };
    if !at.is_multiple_of(WORD) || !size.is_multiple_of(RELA as u64) {
        return Err(ElfError::RelocationTable);
    }
    let end = at.checked_add(size).ok_or(ElfError::RelocationTable)?;
    // Inside the file bytes of one segment that is only read.
    let holder = segments()
        .find(|s| s.access == Access::ReadOnly && at >= s.address && end <= s.address + s.data.len() as u64)
        .ok_or(ElfError::RelocationTable)?;
    let from = (at - holder.address) as usize;
    found.relocations = &holder.data[from..from + size as usize];

    let kind = relative(machine).ok_or(ElfError::RelocationKind)?;
    // Both ascend, so one pass over each.
    let mut writable = segments().filter(|s| s.access == Access::ReadWrite);
    let mut under = writable.next();
    // The end of the target before.
    let mut above = 0;
    for entry in found.relocations.chunks_exact(RELA) {
        if word(entry, 8) != kind {
            return Err(ElfError::RelocationKind);
        }
        let target = word(entry, 0);
        let end = target.checked_add(WORD).ok_or(ElfError::RelocationTarget)?;
        if !target.is_multiple_of(WORD) || target < above {
            return Err(ElfError::RelocationTarget);
        }
        above = end;
        while under.is_some_and(|s| s.address + s.data.len() as u64 <= target) {
            under = writable.next();
        }
        if !under.is_some_and(|s| target >= s.address && end <= s.address + s.data.len() as u64) {
            return Err(ElfError::RelocationTarget);
        }
    }
    Ok(found)
}

/// The segment program header `header` of `image` describes: `None` if it is
/// not loadable or loads nothing, an error if it is not acceptable.
pub fn segment<'a>(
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
        relocations: Relocations::NONE,
        access,
    }))
}
