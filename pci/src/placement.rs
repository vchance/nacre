//! Whether a range the firmware or a device names may be used as device
//! memory: the decision, and nothing that reads or writes the machine.
//!
//! A BAR is the device's own word, and a device that is hostile or broken can
//! name any address. A range that lies in RAM, or on registers the kernel
//! itself uses, must never reach a driver as "device memory", and the kernel
//! itself writes into BARs (MSI-X tables). So it is decided once, from the
//! values measured at the claim, and what is decided is what is used.
//!
//! What counts as RAM is what the firmware's memory map says is memory:
//! [`ram_like`]. A range the map calls reserved or memory-mapped I/O is **not**
//! refused for that alone, since real device windows are listed so; a reserved
//! range that the firmware says can be cached write-back is memory.

/// A range of physical addresses: where it starts and how many bytes.
pub type Span = (u64, u64);

const PAGE: u128 = 4096;

/// Why a range is not used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// No size was measured, or it is zero.
    Unsized,
    /// Its address and size run past the end of the address space.
    Wraps,
    /// It overlaps memory the firmware lists as RAM of some kind.
    Ram,
    /// It overlaps registers the kernel uses itself.
    Machine,
    /// It overlaps a BAR of another function (or another of its own).
    Neighbour,
}

impl Refusal {
    /// For the log.
    pub fn why(self) -> &'static str {
        match self {
            Refusal::Unsized => "its size is not known",
            Refusal::Wraps => "it runs past the end of the address space or of what the processor addresses",
            Refusal::Ram => "it overlaps RAM",
            Refusal::Machine => "it overlaps registers the kernel uses",
            Refusal::Neighbour => "it overlaps another BAR",
        }
    }
}

/// UEFI memory types that are memory the machine's software may use: loader,
/// boot services and runtime services code and data, conventional, unusable,
/// ACPI reclaim and NVS, PAL code, persistent memory. A reserved range (0), or
/// one of a kind not known, is taken as memory only if it can be cached
/// write-back (attribute bit 3): the attributes say what a range *can* do, not
/// what it is, so this is a further check and not proof. Memory-mapped I/O
/// (11, 12) is not RAM.
pub fn ram_like(kind: u32, attributes: u64) -> bool {
    const WRITE_BACK: u64 = 1 << 3;
    match kind {
        1..=10 | 13 | 14 => true,
        11 | 12 => false,
        // Reserved, and kinds this does not know: memory if it can be cached.
        _ => attributes & WRITE_BACK != 0,
    }
}

/// The whole pages a span touches, as `[start, end)`; `None` if it wraps.
fn pages(span: Span) -> Option<(u128, u128)> {
    let (base, bytes) = (u128::from(span.0), u128::from(span.1));
    let end = base + bytes;
    if end > 1 << 64 {
        return None;
    }
    Some((base & !(PAGE - 1), end.div_ceil(PAGE) * PAGE))
}

/// Two BARs smaller than a page that share one do not overlap unless their
/// bytes do: neither is given out (only whole pages are), so neither holds the
/// other's registers.
fn meets_other(bar: Span, a: (u128, u128), other: Span) -> bool {
    if u128::from(bar.1) < PAGE && u128::from(other.1) < PAGE {
        let (b, o) = (u128::from(bar.0), u128::from(other.0));
        return other.1 != 0 && b < o + u128::from(other.1) && o < b + u128::from(bar.1);
    }
    meets(a, other)
}

fn meets(a: (u128, u128), other: Span) -> bool {
    // A size of 0 is a point that lies nowhere.
    if other.1 == 0 {
        return false;
    }
    let (start, end) = (
        u128::from(other.0) & !(PAGE - 1),
        (u128::from(other.0) + u128::from(other.1)).div_ceil(PAGE) * PAGE,
    );
    a.0 < end && start < a.1
}

/// Whether the range `bar` (base and bytes) may be used: its whole extent, in
/// whole pages, is outside every range of `ram`, of `machine` and of `others`.
pub fn judge(
    bar: Span,
    ram: impl IntoIterator<Item = Span>,
    machine: impl IntoIterator<Item = Span>,
    others: impl IntoIterator<Item = Span>,
) -> Result<(), Refusal> {
    judge_met(bar, ram, machine, others).map_err(|(why, _)| why)
}

/// As [`judge`], and a refusal that lies on a listed range says which: the
/// range of `ram`, `machine` or `others` that was met (the first), for the log.
/// A refusal for the BAR itself (no size, a wrap) has none.
pub fn judge_met(
    bar: Span,
    ram: impl IntoIterator<Item = Span>,
    machine: impl IntoIterator<Item = Span>,
    others: impl IntoIterator<Item = Span>,
) -> Result<(), (Refusal, Option<Span>)> {
    if bar.1 == 0 {
        return Err((Refusal::Unsized, None));
    }
    let span = pages(bar).ok_or((Refusal::Wraps, None))?;
    if let Some(r) = ram.into_iter().find(|&r| meets(span, r)) {
        return Err((Refusal::Ram, Some(r)));
    }
    if let Some(r) = machine.into_iter().find(|&r| meets(span, r)) {
        return Err((Refusal::Machine, Some(r)));
    }
    if let Some(r) = others.into_iter().find(|&r| meets_other(bar, span, r)) {
        return Err((Refusal::Neighbour, Some(r)));
    }
    Ok(())
}

/// What a neighbour BAR that was read and not measured is taken to be when
/// judging `bar`. A BAR smaller than a page is never given out, so a page
/// that holds only it and unmeasured ones gives nothing away: such a
/// neighbour is compared by where it begins, as one byte, and is judged again
/// at its own claim, measured, against this one's true size. Against a BAR of
/// a page or more it is what `at_most` says, as before.
pub fn unmeasured_beside(bar: Span, neighbour: Span) -> Span {
    if bar.1 != 0 && u128::from(bar.1) < PAGE {
        (neighbour.0, neighbour.1.min(1))
    } else {
        neighbour
    }
}

/// The most a BAR at `base` whose size is not known can be: a page, or less
/// if `base` is not aligned to one, since a BAR is aligned to its size, so its
/// size is no more than the lowest set bit of its base.
pub fn at_most(base: u64) -> u64 {
    4096.min(base & base.wrapping_neg())
}

/// What a claim does to the function's command register once its BARs are
/// judged: bits to set and to clear (memory decoding is bit 1, bus mastering
/// bit 2). With no BAR refused the function decodes, and a trusted one masters
/// the bus at once. With one refused it is switched off whatever firmware left
/// on, except the screen's function, whose size is unknown: that one is left
/// as it is, or the display goes dark.
pub fn command_after(refused: bool, screen: bool, trusted: bool) -> (u32, u32) {
    const MEMORY: u32 = 2;
    const MASTER: u32 = 4;
    match (refused, screen) {
        (false, _) => (MEMORY | if trusted { MASTER } else { 0 }, 0),
        (true, false) => (0, MEMORY | MASTER),
        (true, true) => (0, 0),
    }
}
