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
            Refusal::Wraps => "it runs past the end of the address space",
            Refusal::Ram => "it overlaps RAM",
            Refusal::Machine => "it overlaps registers the kernel uses",
            Refusal::Neighbour => "it overlaps another BAR",
        }
    }
}

/// UEFI memory types that are memory the machine's software may use: loader,
/// boot services and runtime services code and data, conventional, unusable,
/// ACPI reclaim and NVS, PAL code, persistent memory. A reserved range (0) is
/// memory only if it can be cached write-back (attribute bit 3), which a
/// window of device registers never can. Memory-mapped I/O (11, 12) is not.
pub fn ram_like(kind: u32, attributes: u64) -> bool {
    const WRITE_BACK: u64 = 1 << 3;
    match kind {
        1..=10 | 13 | 14 => true,
        0 => attributes & WRITE_BACK != 0,
        _ => false,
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
    if bar.1 == 0 {
        return Err(Refusal::Unsized);
    }
    let span = pages(bar).ok_or(Refusal::Wraps)?;
    if ram.into_iter().any(|r| meets(span, r)) {
        return Err(Refusal::Ram);
    }
    if machine.into_iter().any(|r| meets(span, r)) {
        return Err(Refusal::Machine);
    }
    if others.into_iter().any(|r| meets(span, r)) {
        return Err(Refusal::Neighbour);
    }
    Ok(())
}
