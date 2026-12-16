//! Finds the processors in ACPI's MADT, so boot starts exactly the cores the
//! machine has. Every read is bounds- and checksum-checked; anything odd means
//! `None`, and the caller falls back to guessing.
//!
//! Only tables below 4 GiB are read: the kernel maps that much at `DIRECT`.

use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use super::{DIRECT, efi};

const FOUR_GIB: usize = 1 << 32;
/// Where the tables are read: at their own addresses until the kernel moves,
/// and `DIRECT` above after (`moved`).
static OFFSET: AtomicUsize = AtomicUsize::new(0);

/// The kernel now runs in the upper half.
pub fn moved() {
    OFFSET.store(DIRECT, Relaxed);
}

/// How many processors the tables list as usable, this one and any listed
/// twice included; 1 if they do not say.
pub fn processor_count() -> usize {
    // No APIC ID is `u32::MAX`, so this counts every entry.
    other_processors(u32::MAX, &mut []).map_or(1, |listed| listed.max(1))
}
/// No table this big is believed.
const MAX_TABLE: usize = 1 << 20;

/// Reads `N` bytes at physical `address`, if all lie below 4 GiB.
fn bytes<const N: usize>(address: usize) -> Option<[u8; N]> {
    if address == 0 || address.checked_add(N)? > FOUR_GIB {
        return None;
    }
    // SAFETY: below 4 GiB, which the kernel maps; reading RAM or ROM bytes.
    Some(unsafe { ((OFFSET.load(Relaxed) + address) as *const [u8; N]).read_unaligned() })
}

fn u32_at(address: usize) -> Option<u32> {
    bytes::<4>(address).map(u32::from_le_bytes)
}

fn u64_at(address: usize) -> Option<u64> {
    bytes::<8>(address).map(u64::from_le_bytes)
}

fn checksum_ok(address: usize, length: usize) -> bool {
    let mut sum = 0u8;
    for i in 0..length {
        match bytes::<1>(address + i) {
            Some([b]) => sum = sum.wrapping_add(b),
            None => return false,
        }
    }
    sum == 0
}

/// A system description table's length, if it has `signature` and a good checksum.
fn table_length(address: usize, signature: Option<&[u8; 4]>) -> Option<usize> {
    let header = bytes::<8>(address)?;
    if signature.is_some_and(|s| header[..4] != s[..]) {
        return None;
    }
    let length = u32::from_le_bytes(header[4..].try_into().ok()?) as usize;
    if !(36..=MAX_TABLE).contains(&length) || address.checked_add(length)? > FOUR_GIB {
        return None;
    }
    checksum_ok(address, length).then_some(length)
}

/// The physical address of the MADT, through the XSDT or else the RSDT.
fn find_madt(rsdp: usize) -> Option<usize> {
    find(rsdp, b"APIC", true)
}

/// Copies the table with `signature` to `into`: its length, `Err(false)` if
/// the firmware lists none, and `Err(true)` if it lists one that cannot be
/// read (a bad checksum, above 4 GiB, or longer than `into`).
pub fn copy_table(signature: &[u8; 4], into: &mut [u8]) -> Result<usize, bool> {
    let Some(table) = find(efi::rsdp(), signature, false) else {
        return Err(false);
    };
    let length = table_length(table, Some(signature))
        .filter(|&length| length <= into.len())
        .ok_or(true)?;
    for (i, byte) in into[..length].iter_mut().enumerate() {
        *byte = bytes::<1>(table + i).ok_or(true)?[0];
    }
    Ok(length)
}

/// The physical address of the table with `signature`, through the XSDT or
/// else the RSDT: the first with a good length and checksum, or, if not
/// `checked`, the first with the signature.
fn find(rsdp: usize, wanted: &[u8; 4], checked: bool) -> Option<usize> {
    if bytes::<8>(rsdp)? != *b"RSD PTR " || !checksum_ok(rsdp, 20) {
        return None;
    }
    let revision = bytes::<1>(rsdp + 15)?[0];
    let mut roots = [(0usize, 8usize); 2];
    let mut n = 0;
    if revision >= 2 {
        let length = u32_at(rsdp + 20)? as usize;
        if (36..=64).contains(&length) && checksum_ok(rsdp, length) {
            roots[n] = (u64_at(rsdp + 24)? as usize, 8);
            n += 1;
        }
    }
    roots[n] = (u32_at(rsdp + 16)? as usize, 4);
    n += 1;
    for &(root, width) in &roots[..n] {
        let signature: &[u8; 4] = if width == 8 { b"XSDT" } else { b"RSDT" };
        let Some(length) = table_length(root, Some(signature)) else {
            continue;
        };
        for i in 0..(length - 36) / width {
            let at = root + 36 + i * width;
            let entry = if width == 8 {
                u64_at(at).map(|v| v as usize)
            } else {
                u32_at(at).map(|v| v as usize)
            };
            let Some(entry) = entry.filter(|&e| e != 0) else {
                continue;
            };
            let found = if checked {
                table_length(entry, Some(wanted)).is_some()
            } else {
                bytes::<4>(entry) == Some(*wanted)
            };
            if found {
                return Some(entry);
            }
        }
    }
    None
}

/// An I/O APIC, as the MADT lists it.
#[derive(Clone, Copy)]
pub struct IoApic {
    /// Its ID, by which the `DMAR` table names it.
    pub id: u8,
    pub address: usize,
    /// The global system interrupt of its first pin.
    pub base: u32,
}

/// A MADT entry that says an ISA interrupt request arrives as another global
/// system interrupt, or with another polarity or trigger.
#[derive(Clone, Copy)]
pub struct Override {
    pub irq: u8,
    pub line: u32,
    pub flags: u16,
}

/// Calls `apic` with each I/O APIC the MADT lists, and `source` with each
/// interrupt source override.
pub fn interrupt_controllers(mut apic: impl FnMut(IoApic), mut source: impl FnMut(Override)) {
    let _ = (|| -> Option<()> {
        let madt = find_madt(efi::rsdp())?;
        let length = table_length(madt, Some(b"APIC"))?;
        let mut offset = 44;
        while offset + 2 <= length {
            let [kind, size] = bytes::<2>(madt + offset)?;
            let size = size as usize;
            if size < 2 || offset + size > length {
                break;
            }
            match kind {
                // I/O APIC: ID, reserved, address, interrupt base.
                1 if size >= 12 => apic(IoApic {
                    id: bytes::<1>(madt + offset + 2)?[0],
                    address: u32_at(madt + offset + 4)? as usize,
                    base: u32_at(madt + offset + 8)?,
                }),
                // Override: bus, source, global interrupt, flags.
                2 if size >= 10 => source(Override {
                    irq: bytes::<1>(madt + offset + 3)?[0],
                    line: u32_at(madt + offset + 4)?,
                    flags: u16::from_le_bytes(bytes::<2>(madt + offset + 8)?),
                }),
                _ => {}
            }
            offset += size;
        }
        Some(())
    })();
}

/// The APIC IDs of the enabled processors other than `boot`, at most
/// `ids.len()` of them, and how many there are (counting any beyond that).
/// `None` if the firmware gives no usable table.
pub fn other_processors(boot: u32, ids: &mut [u32]) -> Option<usize> {
    let madt = find_madt(efi::rsdp())?;
    let length = table_length(madt, Some(b"APIC"))?;
    let mut count = 0;
    let mut seen_any = false;
    let mut offset = 44;
    while offset + 2 <= length {
        let [kind, size] = bytes::<2>(madt + offset)?;
        let size = size as usize;
        if size < 2 || offset + size > length {
            break;
        }
        let entry = match kind {
            // Processor Local APIC: ACPI ID, APIC ID, flags.
            0 if size >= 8 => {
                let flags = u32_at(madt + offset + 4)?;
                let id = bytes::<1>(madt + offset + 3)?[0] as u32;
                (flags & 3 != 0 && id != 0xff).then_some(id)
            }
            // Processor Local x2APIC: reserved, x2APIC ID, flags, ACPI ID.
            9 if size >= 16 => {
                let id = u32_at(madt + offset + 4)?;
                let flags = u32_at(madt + offset + 8)?;
                (flags & 3 != 0 && id != u32::MAX).then_some(id)
            }
            _ => None,
        };
        if let Some(id) = entry {
            seen_any = true;
            let listed = count.min(ids.len());
            if id != boot && !ids[..listed].contains(&id) {
                if count < ids.len() {
                    ids[count] = id;
                }
                count += 1;
            }
        }
        offset += size;
    }
    seen_any.then_some(count)
}
