//! Capability lists: the classic one in the first 256 bytes and PCI Express's
//! extended one above. Both are linked lists the device writes, so each
//! offset is followed once.

use crate::{ConfigRead, ConfigWrite, Function, Header, reg};

/// An entry of the classic list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capability {
    pub id: u8,
    /// Where it starts: a multiple of 4 in `0x40..0x100`.
    pub offset: u8,
}

const MSI: u8 = 0x05;
const VENDOR: u8 = 0x09;
const PCIE: u8 = 0x10;
const MSIX: u8 = 0x11;

/// The function's capabilities, in list order.
pub fn capabilities<'a>(
    config: &'a impl ConfigRead,
    function: &Function,
) -> impl Iterator<Item = Capability> + 'a {
    let at = function.address;
    let listed = matches!(
        function.header,
        Header::Endpoint { .. } | Header::Bridge { .. }
    ) && config.read(at, reg::COMMAND) >> 16 & 0x10 != 0;
    let mut next = if listed {
        config.read(at, reg::CAPABILITIES) as u8
    } else {
        0
    };
    // One bit for each dword of the first 256 bytes.
    let mut seen = 0u64;
    core::iter::from_fn(move || {
        let offset = next & !3;
        // Anything inside the header ends the list, zero included.
        if offset < 0x40 || seen & 1 << (offset / 4) != 0 {
            return None;
        }
        seen |= 1 << (offset / 4);
        let word = config.read(at, u16::from(offset));
        let id = word as u8;
        if id == 0xff {
            return None;
        }
        next = (word >> 8) as u8;
        Some(Capability { id, offset })
    })
}

/// The first capability with this ID.
pub fn find_capability(
    config: &impl ConfigRead,
    function: &Function,
    id: u8,
) -> Option<Capability> {
    capabilities(config, function).find(|cap| cap.id == id)
}

/// The dword `add` bytes into a capability, if it is still in the first 256.
fn field(config: &impl ConfigRead, function: &Function, cap: Capability, add: u8) -> Option<u32> {
    let offset = cap.offset.checked_add(add)?;
    Some(config.read(function.address, u16::from(offset)))
}

/// An entry of the extended list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtendedCapability {
    /// For example 0x0d for ACS and 0x0f for ATS.
    pub id: u16,
    pub version: u8,
    /// A multiple of 4 in `0x100..0x1000`.
    pub offset: u16,
}

/// The function's extended capabilities. Empty for a function without them,
/// or where configuration space stops at 256 bytes.
pub fn extended_capabilities<'a>(
    config: &'a impl ConfigRead,
    function: &Function,
) -> impl Iterator<Item = ExtendedCapability> + 'a {
    let at = function.address;
    let mut next = 0x100u16;
    let mut seen = [0u64; 16];
    core::iter::from_fn(move || {
        let offset = next & !3;
        let (index, bit) = (usize::from(offset / 4), 1u64 << (offset / 4 % 64));
        if !(0x100..0x1000).contains(&offset) || seen[index / 64] & bit != 0 {
            return None;
        }
        seen[index / 64] |= bit;
        let word = config.read(at, offset);
        if word == 0 || word == u32::MAX {
            return None;
        }
        next = (word >> 20) as u16;
        Some(ExtendedCapability {
            id: word as u16,
            version: (word >> 16) as u8 & 0xf,
            offset,
        })
    })
}

/// Message-signalled interrupts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Msi {
    pub offset: u8,
    /// How many vectors the function can use: 1, 2, 4, 8, 16 or 32.
    pub vectors: u8,
    pub address_64: bool,
    pub masking: bool,
}

/// Where a message the kernel programs is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessagePlace {
    /// The MSI capability in configuration space. [`arm_message`] wrote it.
    Config,
    /// Vector 0 of the MSI-X table: 16 bytes at `offset` in BAR `bar`.
    /// The caller writes the address, a zero high half, the data and a zero
    /// control word, then [`enable_msix`].
    Table { bar: u8, offset: u32 },
}

/// Turns MSI and MSI-X off. A function with neither is unchanged.
pub fn disarm_messages(config: &mut impl ConfigWrite, function: &Function) {
    let at = function.address;
    if let Some(cap) = find_capability(config, function, MSI) {
        let base = u16::from(cap.offset);
        let word = config.read(at, base);
        config.write(at, base, word & !(1 << 16));
    }
    if let Some(cap) = find_capability(config, function, MSIX) {
        let base = u16::from(cap.offset);
        let word = config.read(at, base);
        config.write(at, base, word & !(1 << 31));
    }
}

/// Which kind of message a driver asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageKind {
    /// MSI-X if the function has it, else MSI (what `MESSAGE` always did).
    MsixFirst,
    /// MSI only. A function without it gets nothing, not MSI-X in its place.
    Msi,
}

/// Programs one message. MSI is enabled here. MSI-X, when that is all the
/// function has, is left disabled until the table entry is written.
/// `None` leaves the function as it was found when `kind` is `Msi` and it has
/// no (usable) MSI capability; an unusable capability of the kind that
/// `MsixFirst` picks still disarms first, as it always did.
pub fn arm_message(
    config: &mut impl ConfigWrite,
    function: &Function,
    address: u32,
    data: u32,
    kind: MessageKind,
) -> Option<MessagePlace> {
    if kind == MessageKind::Msi {
        let cap = find_capability(config, function, MSI)?;
        msi(config, function, cap)?;
    }
    disarm_messages(config, function);
    // MSI-X first. A virtio function notifies through it, and falls back to
    // its pin when MSI-X is off, not through MSI.
    if kind == MessageKind::MsixFirst
        && let Some(cap) = find_capability(config, function, MSIX)
    {
        let info = msix(config, function, cap)?;
        return Some(MessagePlace::Table { bar: info.table.0, offset: info.table.1 });
    }
    let cap = find_capability(config, function, MSI)?;
    let info = msi(config, function, cap)?;
    let at = function.address;
    let base = u16::from(cap.offset);
    config.write(at, base + 4, address);
    if info.address_64 {
        config.write(at, base + 8, 0);
        let old = config.read(at, base + 12);
        config.write(at, base + 12, (old & !0xffff) | (data & 0xffff));
    } else {
        let old = config.read(at, base + 8);
        config.write(at, base + 8, (old & !0xffff) | (data & 0xffff));
    }
    let word = config.read(at, base);
    // One vector, enabled. The multiple-message field is bits 22:20.
    config.write(at, base, (word & !(0b111 << 20)) | (1 << 16));
    Some(MessagePlace::Config)
}

/// Enables MSI-X with the function mask clear. The table entry is the caller's.
pub fn enable_msix(config: &mut impl ConfigWrite, function: &Function) -> bool {
    let Some(cap) = find_capability(config, function, MSIX) else {
        return false;
    };
    let at = function.address;
    let base = u16::from(cap.offset);
    let word = config.read(at, base);
    config.write(at, base, (word & !(1 << 30)) | (1 << 31));
    true
}

/// `cap` as MSI, if it is one and makes sense.
pub fn msi(config: &impl ConfigRead, function: &Function, cap: Capability) -> Option<Msi> {
    let control = field(config, function, cap, 0)? >> 16;
    let log = control >> 1 & 7;
    (cap.id == MSI && log <= 5).then_some(Msi {
        offset: cap.offset,
        vectors: 1 << log,
        address_64: control & 1 << 7 != 0,
        masking: control & 1 << 8 != 0,
    })
}

/// MSI-X: where the vector table and the pending bits are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MsiX {
    pub offset: u8,
    /// Table entries, 1 to 2048, 16 bytes each.
    pub vectors: u16,
    /// The BAR register holding the table, and the offset in it.
    pub table: (u8, u32),
    /// The same for the pending bit array.
    pub pending: (u8, u32),
}

/// `cap` as MSI-X, if it is one and names real BAR registers. Whether the
/// table fits inside its BAR is for the caller to check against its size.
pub fn msix(config: &impl ConfigRead, function: &Function, cap: Capability) -> Option<MsiX> {
    let control = field(config, function, cap, 0)? >> 16;
    let place = |word: u32| {
        let bar = (word & 7) as u8;
        (bar < 6).then_some((bar, word & !7))
    };
    let table = place(field(config, function, cap, 4)?)?;
    let pending = place(field(config, function, cap, 8)?)?;
    (cap.id == MSIX).then_some(MsiX {
        offset: cap.offset,
        vectors: (control & 0x7ff) as u16 + 1,
        table,
        pending,
    })
}

/// What kind of PCI Express function or port this is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortType {
    Endpoint,
    LegacyEndpoint,
    RootPort,
    Upstream,
    Downstream,
    /// Behind this, devices share a requester ID (docs/iommu.md section 3).
    PcieToPci,
    PciToPcie,
    RootComplexEndpoint,
    EventCollector,
    Unknown(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Express {
    pub offset: u8,
    pub version: u8,
    pub port: PortType,
    /// Function Level Reset is offered.
    pub function_reset: bool,
}

/// `cap` as the PCI Express capability, if it is one.
pub fn express(config: &impl ConfigRead, function: &Function, cap: Capability) -> Option<Express> {
    let register = field(config, function, cap, 0)? >> 16;
    let device = field(config, function, cap, 4)?;
    let port = match (register >> 4 & 0xf) as u8 {
        0 => PortType::Endpoint,
        1 => PortType::LegacyEndpoint,
        4 => PortType::RootPort,
        5 => PortType::Upstream,
        6 => PortType::Downstream,
        7 => PortType::PcieToPci,
        8 => PortType::PciToPcie,
        9 => PortType::RootComplexEndpoint,
        10 => PortType::EventCollector,
        other => PortType::Unknown(other),
    };
    (cap.id == PCIE).then_some(Express {
        offset: cap.offset,
        version: (register & 0xf) as u8,
        port,
        function_reset: device & 1 << 28 != 0,
    })
}

/// Which `virtio` structure a capability points to (virtio 1.2, section
/// 4.1.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VirtioKind {
    Common,
    /// A queue is notified at `queue_notify_off * multiplier` in the region.
    Notify {
        multiplier: u32,
    },
    Isr,
    Device,
    /// The window through configuration space itself.
    PciConfig,
    SharedMemory,
    Vendor,
}

/// A region of a BAR that a `virtio` device names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtioCapability {
    pub kind: VirtioKind,
    pub bar: u8,
    /// Tells apart several regions of one kind.
    pub id: u8,
    pub offset: u64,
    pub length: u64,
}

const VIRTIO_VENDOR: u16 = 0x1af4;

/// `cap` as a `virtio` capability: a vendor capability of a `virtio` device.
/// `None` for unknown kinds and BAR numbers, which the specification says to
/// ignore, and for one too short for its kind. Whether the region fits in the
/// BAR is for the caller to check.
pub fn virtio(
    config: &impl ConfigRead,
    function: &Function,
    cap: Capability,
) -> Option<VirtioCapability> {
    if cap.id != VENDOR || function.vendor != VIRTIO_VENDOR {
        return None;
    }
    let head = field(config, function, cap, 0)?;
    let length = (head >> 16) as u8;
    let (kind, needs) = ((head >> 24) as u8, |n: u8| {
        (length >= n && u16::from(cap.offset) + u16::from(n) <= 256).then_some(())
    });
    needs(16)?;
    let [bar, id, ..] = field(config, function, cap, 4)?.to_le_bytes();
    let mut offset = u64::from(field(config, function, cap, 8)?);
    let mut size = u64::from(field(config, function, cap, 12)?);
    let kind = match kind {
        1 => VirtioKind::Common,
        2 => {
            needs(20)?;
            VirtioKind::Notify {
                multiplier: field(config, function, cap, 16)?,
            }
        }
        3 => VirtioKind::Isr,
        4 => VirtioKind::Device,
        5 => VirtioKind::PciConfig,
        8 => {
            needs(24)?;
            offset |= u64::from(field(config, function, cap, 16)?) << 32;
            size |= u64::from(field(config, function, cap, 20)?) << 32;
            VirtioKind::SharedMemory
        }
        9 => VirtioKind::Vendor,
        _ => return None,
    };
    offset.checked_add(size)?;
    (bar < 6).then_some(VirtioCapability {
        kind,
        bar,
        id,
        offset,
        length: size,
    })
}

fn is_which(kind: VirtioKind, which: u8) -> bool {
    matches!(
        (which, kind),
        (1, VirtioKind::Common)
            | (2, VirtioKind::Notify { .. })
            | (3, VirtioKind::Isr)
            | (4, VirtioKind::Device)
    )
}

/// The first virtio structure `which` names: 1 common, 2 notify, 3 ISR,
/// 4 device. `bars` is the byte length of each BAR, 0 when that BAR's size
/// is not known. There is no result when the device has none of that kind,
/// or when the first one does not fit in its BAR. A later one is not reported
/// in its place.
pub fn virtio_of(
    config: &impl ConfigRead,
    function: &Function,
    bars: [u64; 6],
    which: u8,
) -> Option<VirtioCapability> {
    if !matches!(which, 1..=4) {
        return None;
    }
    for cap in capabilities(config, function) {
        let Some(region) = virtio(config, function, cap) else {
            continue;
        };
        if !is_which(region.kind, which) {
            continue;
        }
        let Some(end) = region.offset.checked_add(region.length) else {
            return None;
        };
        let fits = region.length > 0
            && usize::from(region.bar) < bars.len()
            && bars[usize::from(region.bar)] >= end;
        return fits.then_some(region);
    }
    None
}
