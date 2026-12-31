//! The simulated machine's PCI functions and IOMMU (`DmaHost` for `Fake`).
//!
//! The IOMMU is a model, not a recorder: a device's access is translated as
//! hardware would, through a **cache** that only an invalidation empties and
//! else through the tables in the machine's memory. A window unmapped
//! without its invalidation is therefore still reached, and a test that asks
//! the device to touch it sees so. Every confirmation is an [`Event`] that
//! says how many frames were free when it was given, which is how the tests
//! show that memory was freed after it and not before.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::vec::Vec;

use crate::arch::Arch;
use crate::dma::{DmaHost, Function, quality, reason};
use crate::fake::Fake;
use crate::mm::PAGE;

/// What the IOMMU was asked, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// Function, domain, root table.
    Attached(u32, u16, usize),
    /// Function, domain, and the frames free at the time.
    Detached(u32, u16, usize),
    /// Domain, device address, pages.
    Mapped(u16, u64, usize),
    /// Domain, device address, pages, and the frames free at the time.
    Unmapped(u16, u64, usize, usize),
    /// A message was asked for the function: true for MSI only (`MESSAGE`'s third word).
    Message(u32, bool),
    /// What is in its path was set up for it (`pci_prepare`).
    Prepared(u32),
    Claimed(u32),
    Released(u32),
}

/// What happened, in order, for tests of ordering: a function was blocked,
/// or a thread was made runnable (by a wake-up, among other things).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Detached(u32),
    /// Told to stop mastering the bus, with no IOMMU to do it.
    Quiesced(u32),
    Runnable,
}

/// The machine's functions and its IOMMU's state.
pub struct Iommu {
    pub functions: Vec<Function>,
    /// Table levels: 3 or 4.
    pub levels: usize,
    /// The IOMMU confirms nothing from now on (it has failed).
    pub broken: bool,
    /// Function to its domain and root table.
    pub attached: BTreeMap<u32, (u16, usize)>,
    /// Translations the hardware remembers: (domain, page) to (frame, write).
    pub cache: BTreeMap<(u16, u64), (usize, bool)>,
    pub faults: BTreeMap<u32, u64>,
    pub events: Vec<Event>,
    /// Detachments and wake-ups in the order they happened.
    pub order: Vec<Step>,
    /// Functions that may master the bus.
    pub mastering: BTreeSet<u32>,
    /// Functions that were held and released: not handed out again.
    pub spent: BTreeSet<u32>,
    /// Tables written and not yet synced, if the IOMMU needs that
    /// (`needs_sync`): it reads such a table as it was.
    pub needs_sync: bool,
    pub synced: usize,
    /// `(address, which, bar, offset, length, multiplier)` a test installed.
    pub regions: Vec<(u32, u64, u64, u64, u64, u64)>,
    /// Functions whose path cannot be set up (`pci_prepare`), as a root port
    /// that does not take its settings.
    pub unprepared: BTreeSet<u32>,
    /// Functions whose path no longer reads as their claim left it, as a
    /// device that resets itself behind its root port: an attach is refused.
    pub changed: BTreeSet<u32>,
    /// Functions whose claim rests on what `changed` ones rest on: once a
    /// change is seen, they are to be cut off too.
    pub with_changed: Vec<u32>,
    cuts: Vec<u32>,
    pub groups: Vec<Group>,
    /// Functions a program holds.
    pub claimed: BTreeSet<u32>,
    /// Calls that read a claimed group again.
    pub looks: u64,
}

/// A shared group: functions of one device that only one of may be handed
/// out, the others switched off. What a test does to them is `disturbed`.
pub struct Group {
    pub members: Vec<u32>,
    /// The member claimed this boot.
    pub owner: Option<u32>,
    /// A function held off is on again, which is seen at the next look.
    pub disturbed: bool,
    pub marked: bool,
    cut: bool,
}

impl Iommu {
    fn group(&mut self, address: u32) -> Option<&mut Group> {
        self.groups.iter_mut().find(|g| g.members.contains(&address))
    }

    /// Reads the group of a claimed function again. False if it is marked.
    fn look(&mut self, address: u32) -> bool {
        self.looks += 1;
        let Some(group) = self.group(address) else { return true };
        if group.disturbed && !group.marked && group.owner.is_some() {
            group.marked = true;
            group.cut = true;
        }
        !group.marked
    }

    /// The mark, as the group leaves it.
    fn state(&self, function: &Function) -> u64 {
        match self.groups.iter().find(|g| g.members.contains(&function.address)) {
            Some(g) if g.marked => reason::GROUP_CHANGED << quality::REASON_SHIFT,
            Some(g) if g.owner.is_some_and(|owner| owner != function.address) => {
                reason::HELD_OFF << quality::REASON_SHIFT
            }
            _ => function.state,
        }
    }
}

impl Iommu {
    const fn new() -> Self {
        Iommu {
            functions: Vec::new(),
            levels: 3,
            broken: false,
            attached: BTreeMap::new(),
            cache: BTreeMap::new(),
            faults: BTreeMap::new(),
            events: Vec::new(),
            order: Vec::new(),
            mastering: BTreeSet::new(),
            spent: BTreeSet::new(),
            needs_sync: false,
            synced: 0,
            regions: Vec::new(),
            unprepared: BTreeSet::new(),
            changed: BTreeSet::new(),
            with_changed: Vec::new(),
            cuts: Vec::new(),
            groups: Vec::new(),
            claimed: BTreeSet::new(),
            looks: 0,
        }
    }
}

thread_local! {
    static IOMMU: RefCell<Iommu> = const { RefCell::new(Iommu::new()) };
}

/// A new machine: no functions, a working IOMMU of three levels.
pub fn reset() {
    IOMMU.with(|iommu| *iommu.borrow_mut() = Iommu::new());
}

/// The function at `address` answers `PCI_INFO` for virtio structure `which`.
pub fn set_virtio(address: u32, which: u64, bar: u64, offset: u64, length: u64, multiplier: u64) {
    with(|iommu| iommu.regions.push((address, which, bar, offset, length, multiplier)));
}

/// Looks at or changes the machine's IOMMU.
pub fn with<R>(f: impl FnOnce(&mut Iommu) -> R) -> R {
    IOMMU.with(|iommu| f(&mut iommu.borrow_mut()))
}

/// Puts a function at `address` on the machine with the mark `state`, and
/// one BAR of `pages` pages at `bar` if `pages` is not 0.
pub fn add_function(address: u32, state: u64, bar: u64, pages: u64) {
    let mut bars = [(0, 0); 6];
    bars[0] = (bar, pages);
    with(|iommu| {
        iommu.functions.push(Function {
            address,
            ids: 0x11e8_1234 | 0x00ff_00 << 32 | 0x10 << 56,
            state,
            bars,
        })
    });
}

/// Puts the functions at `members` into one shared group: they are of one
/// device, and each was added marked `SHARED`.
pub fn add_group(members: &[u32]) {
    with(|iommu| {
        iommu.groups.push(Group {
            members: members.to_vec(),
            owner: None,
            disturbed: false,
            marked: false,
            cut: false,
        })
    });
}

pub fn take_events() -> Vec<Event> {
    with(|iommu| core::mem::take(&mut iommu.events))
}

fn free_frames() -> usize {
    Fake::frames().free_count() + Fake::kernel_frames().free_count()
}

fn word(frame: usize, index: usize) -> u64 {
    // SAFETY: a frame of the simulated machine's memory, which outlives the
    // test's use of its IOMMU, at a word inside it; read as hardware reads
    // memory, whatever the kernel thinks it is.
    unsafe { ((Fake::linear(frame)) as *const u64).add(index).read_volatile() }
}

/// What the device at `address` reaches when it reads (or, with `write`,
/// writes) device address `at`: the physical address, or `None` with a fault
/// counted, as the IOMMU would refuse it.
pub fn device_access(address: u32, at: u64, write: bool) -> Option<usize> {
    let found = with(|iommu| {
        if !iommu.mastering.contains(&address) {
            // It cannot ask: not a fault, nothing happens.
            return Err(false);
        }
        let Some(&(domain, root)) = iommu.attached.get(&address) else {
            return Err(true);
        };
        let page = at >> 12;
        if let Some(&(frame, writable)) = iommu.cache.get(&(domain, page)) {
            return if write && !writable { Err(true) } else { Ok(frame) };
        }
        if at >> (12 + 9 * iommu.levels) != 0 {
            return Err(true);
        }
        let mut table = root;
        for level in (1..iommu.levels).rev() {
            let entry = word(table, (at >> (12 + 9 * level)) as usize & 0x1ff);
            if entry & 3 == 0 {
                return Err(true);
            }
            table = Fake::dma_entry_address(entry);
        }
        let entry = word(table, page as usize & 0x1ff);
        if entry & 1 == 0 || (write && entry & 2 == 0) {
            return Err(true);
        }
        let frame = Fake::dma_entry_address(entry);
        iommu.cache.insert((domain, page), (frame, entry & 2 != 0));
        Ok(frame)
    });
    match found {
        Ok(frame) => Some(frame + (at as usize & (PAGE - 1))),
        Err(fault) => {
            if fault {
                with(|iommu| *iommu.faults.entry(address).or_insert(0) += 1);
            }
            None
        }
    }
}

impl DmaHost for Fake {
    fn pci_function(index: usize) -> Option<Function> {
        with(|iommu| {
            let mut function = *iommu.functions.get(index)?;
            function.state = iommu.state(&function);
            if iommu.spent.contains(&function.address) {
                function.state |= quality::SPENT;
            }
            Some(function)
        })
    }

    fn pci_quality(address: u32) -> Result<u64, u64> {
        with(|iommu| {
            let function = *iommu
                .functions
                .iter()
                .find(|f| f.address == address)
                .ok_or(abi::status::INVALID)?;
            if iommu.group(address).is_some_and(|g| g.owner.is_some_and(|owner| owner != address)) {
                iommu.look(address);
            }
            let handed = quality::CONFINED | quality::TRUSTED;
            let state = iommu.state(&function);
            if state & handed == 0 || iommu.spent.contains(&address) {
                return Err(abi::status::NOT_PERMITTED);
            }
            Ok(state & (handed | quality::WEAKER | quality::SHARED))
        })
    }

    fn pci_prepare(address: u32, log: &dyn Fn(core::fmt::Arguments)) -> Result<(), &'static str> {
        // A stage that says so before it begins, as the kernel's are.
        log(format_args!("fake: preparing {address:#x}"));
        with(|iommu| {
            iommu.events.push(Event::Prepared(address));
            if iommu.unprepared.contains(&address) {
                return Err("unprepared");
            }
            if let Some(group) = iommu.group(address) {
                if group.disturbed {
                    group.marked = true;
                    group.cut = true;
                    return Err("a function held off did not stay off");
                }
                group.owner = Some(address);
            }
            Ok(())
        })
    }

    fn pci_claimed(address: u32, log: &dyn Fn(core::fmt::Arguments)) {
        log(format_args!("fake: measuring {address:#x}"));
        with(|iommu| {
            iommu.events.push(Event::Claimed(address));
            iommu.claimed.insert(address);
            let trusted = iommu
                .functions
                .iter()
                .any(|f| f.address == address && f.state & quality::TRUSTED != 0);
            if trusted {
                iommu.mastering.insert(address);
            }
        });
    }

    fn pci_virtio(address: u32, which: u64) -> Option<(u64, u64, u64, u64)> {
        with(|iommu| {
            iommu
                .regions
                .iter()
                .find(|region| region.0 == address && region.1 == which)
                .map(|region| (region.2, region.3, region.4, region.5))
        })
    }

    fn pci_unchanged(address: u32) -> bool {
        with(|iommu| {
            let changed = iommu.changed.contains(&address);
            if changed {
                let others = std::mem::take(&mut iommu.with_changed);
                iommu.cuts.extend(others);
            }
            !changed
        })
    }

    fn pci_group(address: u32) -> Option<[u64; 4]> {
        with(|iommu| {
            let at = iommu.groups.iter().position(|g| g.members.contains(&address))?;
            let group = &iommu.groups[at];
            let bit = |address: u32| 1u64 << (address & 7);
            let all = group.members.iter().fold(0, |mask, &m| mask | bit(m));
            // Kept once it is marked: they are still off.
            let off = group.owner.map_or(0, |owner| all & !bit(owner));
            let claimed = group.members.iter().filter(|m| iommu.claimed.contains(m)).fold(0, |mask, &m| mask | bit(m));
            Some([at as u64, group.members.len() as u64, off, claimed])
        })
    }

    fn pci_group_intact(address: u32) -> bool {
        with(|iommu| iommu.look(address))
    }

    fn pci_cut() -> Option<(u32, &'static str)> {
        with(|iommu| {
            if let Some(address) = iommu.cuts.pop() {
                return Some((address, "what its claim rests on changed"));
            }
            let group = iommu.groups.iter_mut().find(|g| g.cut)?;
            group.cut = false;
            Some((group.owner?, "a function held off did not stay off"))
        })
    }

    fn dma_shadowed(function: u32, address: u64, pages: usize) -> bool {
        with(|iommu| {
            iommu.group(function).is_some()
                && iommu.functions.iter().filter(|f| f.address == function).any(|f| {
                    f.bars.iter().any(|&(base, size)| {
                        size != 0 && address < base + size * PAGE as u64 && base < address + (pages * PAGE) as u64
                    })
                })
        })
    }

    /// No machine here remaps interrupts: every ask is refused, and recorded.
    fn pci_message(address: u32, msi: bool) -> Option<u32> {
        with(|iommu| iommu.events.push(Event::Message(address, msi)));
        None
    }

    fn pci_quiesce(address: u32) {
        with(|iommu| {
            iommu.mastering.remove(&address);
            iommu.order.push(Step::Quiesced(address));
        });
    }

    fn pci_released(address: u32) {
        with(|iommu| {
            assert!(!iommu.attached.contains_key(&address), "released while attached");
            iommu.mastering.remove(&address);
            iommu.spent.insert(address);
            iommu.claimed.remove(&address);
            iommu.events.push(Event::Released(address));
        });
    }

    fn dma_levels() -> usize {
        with(|iommu| iommu.levels)
    }

    fn dma_sync(_table: usize) {
        with(|iommu| iommu.synced += 1);
    }

    fn dma_attach(address: u32, domain: u16, tables: usize) -> bool {
        with(|iommu| {
            if iommu.broken || iommu.changed.contains(&address) {
                return false;
            }
            assert!(domain != 0, "domain 0 is not used");
            assert!(iommu.attached.insert(address, (domain, tables)).is_none(), "attached twice");
            iommu.mastering.insert(address);
            iommu.events.push(Event::Attached(address, domain, tables));
            true
        })
    }

    fn dma_detach(address: u32, domain: u16) -> bool {
        let free = free_frames();
        with(|iommu| {
            if iommu.broken {
                return false;
            }
            assert_eq!(iommu.attached.remove(&address).map(|a| a.0), Some(domain));
            iommu.mastering.remove(&address);
            iommu.cache.retain(|&(d, _), _| d != domain);
            iommu.events.push(Event::Detached(address, domain, free));
            iommu.order.push(Step::Detached(address));
            true
        })
    }

    fn dma_mapped(domain: u16, at: u64, pages: usize) -> bool {
        with(|iommu| {
            iommu.events.push(Event::Mapped(domain, at, pages));
            !iommu.broken
        })
    }

    fn dma_unmapped(domain: u16, at: u64, pages: usize) -> bool {
        let free = free_frames();
        with(|iommu| {
            if iommu.broken {
                return false;
            }
            let pages_of = at >> 12..(at >> 12) + pages as u64;
            iommu.cache.retain(|&(d, page), _| d != domain || !pages_of.contains(&page));
            iommu.events.push(Event::Unmapped(domain, at, pages, free));
            true
        })
    }

    fn dma_cached(visit: &mut dyn FnMut(u16, u64, usize, bool)) {
        let cache: Vec<_> = with(|iommu| iommu.cache.iter().map(|(&k, &v)| (k, v)).collect());
        for ((domain, page), (frame, write)) in cache {
            visit(domain, page, frame, write);
        }
    }

    fn dma_faults(address: u32) -> (u64, bool) {
        with(|iommu| (iommu.faults.get(&address).copied().unwrap_or(0), false))
    }
}
