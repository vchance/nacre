//! DMA spaces (`docs/iommu.md` section 11): what a device may reach of
//! memory, as tables the machine's IOMMU walks, and what the portable code
//! needs of that IOMMU and of the machine's PCI functions ([`DmaHost`]).
//!
//! A [`Space`] owns its page tables and a list of its **windows**, both in
//! kernel frames that the budget it was made from pays for, and nothing else:
//! the pages a window maps are a memory object's, which the window holds a
//! reference to. The calls that use it, and what goes when a capability goes,
//! are in `scheduler::dma`.
//!
//! # The one rule
//!
//! **A frame a device could reach is not reused until the IOMMU has confirmed
//! that it cannot.** Here that is an order: [`Space::unmap`] clears the
//! entries, asks the machine to invalidate and waits for it
//! ([`DmaHost::dma_unmapped`]), and only then gives the window back to its
//! caller, who drops the reference that kept the memory. If the machine does
//! not confirm, the kernel stops (`refused`): nothing is reused, which is
//! safe, and nothing else is promised of a machine whose IOMMU has failed.

use core::marker::PhantomData;

use crate::arch::Arch;
use crate::cap::ObjectId;
use crate::frames::release_kernel;
use crate::mm::PAGE;

/// How many DMA spaces can exist at once. A space's domain number at the
/// IOMMU is its slot plus one, and every unit has at least 16.
pub const SPACES: usize = if cfg!(loom) { 1 } else { abi::dma::SPACES };
/// How many windows a space has at most: its list is one frame.
pub const WINDOWS: usize = abi::dma::WINDOWS;
/// How many pages a window has at most: what one hold may map or unmap
/// (`docs/realtime.md` section 7).
pub const WINDOW_PAGES: usize = abi::dma::WINDOW_PAGES;
/// Device addresses are below this: 39 bits, three levels of tables.
pub const LIMIT: u64 = abi::dma::ADDRESS_LIMIT;
/// Device addresses in this range are interrupt requests on x86 whatever the
/// tables say, so no window may cover them.
pub const INTERRUPTS: (u64, u64) = abi::dma::INTERRUPTS;

pub use abi::dma::{accept, access, quality, reason};

/// How many PCI functions can be held at once: the device slots.
pub const FUNCTIONS: usize = if cfg!(loom) { 2 } else { 32 };

/// A PCI function as the machine found it at boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Function {
    /// Segment, bus, device and function: `segment << 16 | bus << 8 | devfn`.
    pub address: u32,
    /// Vendor, device, class code and revision, from the low bits up: 16, 16,
    /// 24 and 8 bits.
    pub ids: u64,
    /// `quality` bits.
    pub state: u64,
    /// Its memory BARs as firmware left them: physical base and pages, 0 for
    /// one that is not there, is of I/O ports, or is not page aligned.
    pub bars: [(u64, u64); 6],
}

/// What DMA needs of the machine: its PCI functions and its IOMMU. All may be
/// called with locks held. The defaults are a machine with neither.
pub trait DmaHost: Arch {
    /// The `index`-th PCI function found at boot, in no order that means
    /// anything.
    fn pci_function(_index: usize) -> Option<Function> {
        None
    }
    /// Whether the function at `address` may be handed out now, and its
    /// `quality` if so; else the status to answer (`INVALID` for no such
    /// function, `NOT_PERMITTED` for one the rule refuses). It changes
    /// nothing on the machine.
    fn pci_quality(_address: u32) -> Result<u64, u64> {
        Err(abi::status::INVALID)
    }
    /// Sets up what is in the path of the function at `address` before it
    /// is handed out (a root port's isolation and forwarding), once the claim
    /// is known to succeed but for this. If it could not be, why, for the
    /// log, and the function is not handed out. The default is a machine where
    /// nothing is.
    ///
    /// A stage that could stop the machine says so through `log` first: the
    /// line is out before the stage begins, so that the last line of a machine
    /// that stopped names it. The implementation holds no lock of its own
    /// while it calls `log`.
    fn pci_prepare(_address: u32, _log: &dyn Fn(core::fmt::Arguments)) -> Result<(), &'static str> {
        Err("this machine hands out none")
    }
    /// A program now holds the function: its memory BARs may be given out.
    /// A trusted one may master the bus from here on.
    /// `log` is as in `pci_prepare`.
    fn pci_claimed(_address: u32, _log: &dyn Fn(core::fmt::Arguments)) {}
    /// No program holds the function any more: it may not master the bus,
    /// and its BARs are given out no longer.
    fn pci_released(_address: u32) {}
    /// The function may master the bus no longer, ahead of `pci_released`:
    /// for a trusted function, which no IOMMU holds back.
    fn pci_quiesce(_address: u32) {}
    /// Asked before the claimed function at `address` is attached: whether
    /// what its claim rests on still reads as the claim left it. If not, the
    /// machine refuses it for the boot. This is asked here and not left to
    /// `dma_attach`, whose `false` stops the kernel: a driver can make its own
    /// device change.
    fn pci_unchanged(_address: u32) -> bool {
        true
    }
    /// The shared group of the function at `address` (`PCI_INFO` with `which`
    /// 5): its number, how many functions it has, and which are held off and
    /// which claimed, a bit for each function number. `None` when it is in
    /// none.
    fn pci_group(_address: u32) -> Option<[u64; 4]> {
        None
    }
    /// Asked before the claimed function at `address` is attached: whether a
    /// shared function's group is still as its claim left it. It is read
    /// again, and marked for the boot if not.
    fn pci_group_intact(_address: u32) -> bool {
        true
    }
    /// A claimed function whose group was found changed since the last ask,
    /// and what was found, for the log: it is to be cut off now. Asked after
    /// each call that reads a group again, until `None`.
    fn pci_cut() -> Option<(u32, &'static str)> {
        None
    }
    /// Whether a window of `pages` pages at device address `address` would
    /// lie on registers that transfers of the function at `function` could
    /// reach instead of memory: a shared function's own memory BARs.
    fn dma_shadowed(_function: u32, _address: u64, _pages: usize) -> bool {
        false
    }
    /// The virtio structure `which` names on the function at `address`:
    /// 1 common, 2 notify, 3 ISR, 4 device. The words are its BAR number,
    /// its offset, its length, and the notify multiplier (zero otherwise).
    /// `None` when it has none, or the first of that kind does not fit its
    /// BAR. The default is a machine with no virtio device.
    fn pci_virtio(_address: u32, _which: u64) -> Option<(u64, u64, u64, u64)> {
        None
    }
    /// Arms one message interrupt of the claimed function at `address` and
    /// returns the line it raises. `msi` asks for MSI and nothing else (see
    /// `abi::message`). `None` when the machine does not remap interrupts or
    /// the function has no message capability of the asked kind.
    fn pci_message(_address: u32, _msi: bool) -> Option<u32> {
        None
    }
    /// The message on `line` is gone: the table entry is cleared and the
    /// function stops raising it. A line that is not a message is unchanged.
    fn pci_message_drop(_line: u32) {}

    /// How many levels the tables the IOMMU walks have: 3 or 4.
    fn dma_levels() -> usize {
        3
    }
    /// An entry that lets a device read the page at `frame`, and write it if
    /// `write`. The default is VT-d's second-stage format.
    fn dma_entry(frame: usize, write: bool) -> u64 {
        frame as u64 | 1 | u64::from(write) << 1
    }
    /// An entry that points at the next table.
    fn dma_table_entry(table: usize) -> u64 {
        table as u64 | 3
    }
    /// The physical address an entry holds.
    fn dma_entry_address(entry: u64) -> usize {
        (entry & 0x000f_ffff_ffff_f000) as usize
    }
    /// Entries of the table at `table` were written: makes them visible to an
    /// IOMMU that does not see the processor's caches.
    fn dma_sync(_table: usize) {}
    /// Lets the function use the tables at `tables` as domain `domain`, and
    /// then master the bus. False if the IOMMU did not confirm.
    fn dma_attach(_address: u32, _domain: u16, _tables: usize) -> bool {
        false
    }
    /// Stops the function mastering the bus and takes its tables away: it is
    /// blocked. True once nothing it asked for is still on its way to memory.
    fn dma_detach(_address: u32, _domain: u16) -> bool {
        false
    }
    /// `pages` pages from device address `at` of `domain` were mapped, with
    /// a function attached. True once the IOMMU sees them.
    fn dma_mapped(_domain: u16, _at: u64, _pages: usize) -> bool {
        false
    }
    /// Those pages were unmapped, with a function attached. True once no
    /// device can reach the frames they named: no cached translation, and no
    /// request under way.
    fn dma_unmapped(_domain: u16, _at: u64, _pages: usize) -> bool {
        false
    }
    /// Every translation the IOMMU may still use without reading the
    /// tables: domain, page number, frame, and whether it lets a device
    /// write. For the checks of the simulated machine; real hardware cannot
    /// be asked.
    #[cfg(any(test, feature = "fake"))]
    fn dma_cached(_visit: &mut dyn FnMut(u16, u64, usize, bool)) {}
    /// How many of the function's requests the IOMMU has refused, and
    /// whether it refused so many that they are no longer recorded.
    fn dma_faults(_address: u32) -> (u64, bool) {
        (0, false)
    }
}

/// The IOMMU did not confirm `what`. Nothing a device could reach is reused
/// after this, because nothing runs.
pub fn refused(what: &str) -> ! {
    panic!("the IOMMU did not confirm {what}: memory a device may still reach cannot be reused, so the kernel stops");
}

/// One window: the `pages` pages of memory object `object` at device address
/// `address`, made through the capability with id `via`, which it goes with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub address: u64,
    pub object: ObjectId,
    pub via: u64,
    pub pages: u32,
    /// The device may write, not only read.
    pub write: bool,
}

impl Window {
    fn end(&self) -> u64 {
        self.address + u64::from(self.pages) * PAGE as u64
    }
}

/// Words a window takes in the list.
const WORDS: usize = 4;
const USED: u64 = 1 << 63;
const WRITE: u64 = 1 << 62;
const _: () = assert!(WINDOWS * WORDS <= PAGE / 8);

/// Why a window could not be mapped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapError {
    /// The space has `WINDOWS` windows.
    Full,
    /// A window is there already.
    Taken,
    /// A table was needed and the budget cannot pay, or memory ran out.
    NoMemory,
}

/// Whether a window of `pages` pages may be at device address `address`.
pub fn allowed(address: u64, pages: usize) -> bool {
    let Some(end) = (pages as u64)
        .checked_mul(PAGE as u64)
        .and_then(|bytes| address.checked_add(bytes))
    else {
        return false;
    };
    address % PAGE as u64 == 0
        && (1..=WINDOW_PAGES).contains(&pages)
        && end <= LIMIT
        && (end <= INTERRUPTS.0 || address >= INTERRUPTS.1)
}

/// A DMA space: tables for an IOMMU, and the windows they map.
pub struct Space<H: DmaHost> {
    /// The table the IOMMU starts at; 0 once everything is freed.
    root: usize,
    /// The table whose entries cover 1 GiB each: the root, or with four
    /// levels the one table below it.
    top: usize,
    /// The frame that lists the windows.
    list: usize,
    /// How many tables it holds.
    tables: usize,
    /// How many it may hold: the caller sets it to what the budget allows.
    limit: usize,
    /// How many windows it has.
    count: usize,
    /// Where `trim` goes on from.
    cursor: u64,
    /// Its number at the IOMMU, never 0.
    pub domain: u16,
    /// The budget that pays for its frames.
    pub budget: ObjectId,
    /// The PCI function attached, by address.
    pub device: Option<u32>,
    machine: PhantomData<H>,
}

/// Bytes one middle table covers, and one last-level table.
const MIDDLE_SPAN: u64 = 1 << 30;
const LEAF_SPAN: u64 = 1 << 21;

impl<H: DmaHost> Space<H> {
    /// How many frames a new space takes: its list, its root, and with four
    /// levels the table below the root.
    pub fn cost() -> usize {
        H::dma_levels() - 1
    }

    /// A space with no window, as domain `domain`. `None` if out of memory.
    /// The caller has charged `budget` for `cost()` pages.
    pub fn new(domain: u16, budget: ObjectId) -> Option<Self> {
        let mut space = Space {
            root: 0,
            top: 0,
            list: 0,
            tables: 0,
            limit: usize::MAX,
            count: 0,
            cursor: 0,
            domain,
            budget,
            device: None,
            machine: PhantomData,
        };
        // On failure, dropping the space frees what it took.
        space.list = Self::frame()?;
        space.root = space.table()?;
        space.top = space.root;
        if H::dma_levels() == 4 {
            space.top = space.table()?;
            space.set(space.root, 0, H::dma_table_entry(space.top));
            H::dma_sync(space.root);
        }
        Some(space)
    }

    fn frame() -> Option<usize> {
        let frame = H::kernel_frames().allocate::<H>()?;
        let address = frame.address();
        // Kept by its address, and freed by `trim` or when the space drops.
        core::mem::forget(frame);
        Some(address)
    }

    fn table(&mut self) -> Option<usize> {
        if self.tables >= self.limit {
            return None;
        }
        let table = Self::frame()?;
        self.tables += 1;
        Some(table)
    }

    fn free_table(&mut self, table: usize) {
        release_kernel::<H>(table);
        self.tables -= 1;
    }

    /// Word `index` of the frame at `frame`, one of this space's.
    fn get(&self, frame: usize, index: usize) -> u64 {
        assert!(frame != 0 && index < PAGE / 8);
        // SAFETY: `frame` is a kernel frame this space took and has not
        // freed (its list or one of its tables: only those are passed), so it
        // is mapped at `kernel_virt` and nothing else in the kernel refers
        // to it; `index` is inside it, and the frame is page aligned. An
        // IOMMU may read it meanwhile, which is not a Rust reference.
        unsafe { H::kernel_ptr(frame).cast_const().cast::<u64>().add(index).read_volatile() }
    }

    fn set(&mut self, frame: usize, index: usize, value: u64) {
        assert!(frame != 0 && index < PAGE / 8);
        // SAFETY: as in `get`; one aligned word is written whole, so an
        // IOMMU walking the table sees the old entry or the new.
        unsafe { H::kernel_ptr(frame).cast::<u64>().add(index).write_volatile(value) }
    }

    /// The root table's physical address, for the IOMMU.
    pub fn root(&self) -> usize {
        self.root
    }

    /// How many frames it holds, which its budget is charged: its tables and
    /// its list.
    pub fn frames(&self) -> usize {
        self.tables + usize::from(self.list != 0)
    }

    /// Lets it hold at most `limit` tables from now on.
    pub fn set_limit(&mut self, limit: usize) {
        self.limit = limit;
    }

    pub fn table_count(&self) -> usize {
        self.tables
    }

    pub fn window_count(&self) -> usize {
        self.count
    }

    /// Whether it is as it was made: no window, no device, no table but the
    /// first ones. Only then may its object go.
    pub fn is_empty(&self) -> bool {
        self.count == 0 && self.device.is_none() && self.tables <= H::dma_levels() - 2
    }

    /// The window in place `index` of the list.
    pub fn window(&self, index: usize) -> Option<Window> {
        let at = index * WORDS;
        let flags = self.get(self.list, at + 3);
        (flags & USED != 0).then(|| {
            let object = self.get(self.list, at + 1);
            Window {
                address: self.get(self.list, at),
                object: ObjectId::new(object as u32 as usize, (object >> 32) as u32),
                via: self.get(self.list, at + 2),
                pages: flags as u32,
                write: flags & WRITE != 0,
            }
        })
    }

    /// The places and windows of the list: at most `WINDOWS` looked at.
    pub fn windows(&self) -> impl Iterator<Item = (usize, Window)> + '_ {
        let listed = if self.list == 0 { 0 } else { WINDOWS };
        (0..listed).filter_map(|index| Some((index, self.window(index)?)))
    }

    /// The place of the window that begins at `address`.
    pub fn find(&self, address: u64) -> Option<usize> {
        self.windows().find(|(_, w)| w.address == address).map(|(index, _)| index)
    }

    fn put(&mut self, index: usize, window: Option<Window>) {
        let at = index * WORDS;
        match window {
            Some(w) => {
                self.set(self.list, at, w.address);
                let object = w.object.index() as u64 | u64::from(w.object.generation()) << 32;
                self.set(self.list, at + 1, object);
                self.set(self.list, at + 2, w.via);
                self.set(self.list, at + 3, USED | if w.write { WRITE } else { 0 } | u64::from(w.pages));
            }
            None => self.set(self.list, at + 3, 0),
        }
    }

    /// The last-level table for `address`, made with the tables above it if
    /// `make`. `Ok(None)` if there is none and none was to be made.
    fn leaf(&mut self, address: u64, make: bool) -> Result<Option<usize>, MapError> {
        let mut table = self.top;
        for shift in [30, 21] {
            let index = (address >> shift) as usize & 0x1ff;
            let entry = self.get(table, index);
            table = if entry != 0 {
                H::dma_entry_address(entry)
            } else if make {
                let new = self.table().ok_or(MapError::NoMemory)?;
                // The new table is zeroed, and seen so before it is linked.
                H::dma_sync(new);
                self.set(table, index, H::dma_table_entry(new));
                H::dma_sync(table);
                new
            } else {
                return Ok(None);
            };
        }
        Ok(Some(table))
    }

    /// Clears the entries of the first `pages` pages from `address`.
    fn clear(&mut self, address: u64, pages: usize) {
        let mut last = 0;
        for page in 0..pages {
            let at = address + (page * PAGE) as u64;
            if let Ok(Some(table)) = self.leaf(at, false) {
                if last != 0 && last != table {
                    H::dma_sync(last);
                }
                self.set(table, (at >> 12) as usize & 0x1ff, 0);
                last = table;
            }
        }
        if last != 0 {
            H::dma_sync(last);
        }
    }

    /// Maps `window`, whose range the caller has checked (`allowed`), with
    /// `frame(n)` the physical address of its page `n`; then, if a device is
    /// attached, has the IOMMU see it. On an error nothing of it is mapped;
    /// tables made on the way stay, counted.
    pub fn map(&mut self, window: Window, frame: impl Fn(usize) -> usize) -> Result<(), MapError> {
        let place = (0..WINDOWS)
            .find(|&index| self.window(index).is_none())
            .ok_or(MapError::Full)?;
        // The tables would say so a page at a time; the list says it before
        // anything is written.
        if self.windows().any(|(_, w)| w.address < window.end() && window.address < w.end()) {
            return Err(MapError::Taken);
        }
        let mut last = 0;
        for page in 0..window.pages as usize {
            let at = window.address + (page * PAGE) as u64;
            let table = match self.leaf(at, true) {
                Ok(table) => table.expect("made"),
                Err(error) => {
                    if last != 0 {
                        H::dma_sync(last);
                    }
                    self.clear(window.address, page);
                    // The entries were written while a device may be
                    // attached: the unit may have read them, and says
                    // that it has let them go before the frames are.
                    if page != 0
                        && self.device.is_some()
                        && !H::dma_unmapped(self.domain, window.address, page)
                    {
                        refused("an invalidation");
                    }
                    return Err(error);
                }
            };
            if last != 0 && last != table {
                H::dma_sync(last);
            }
            let index = (at >> 12) as usize & 0x1ff;
            debug_assert_eq!(self.get(table, index), 0, "an entry no window owns");
            self.set(table, index, H::dma_entry(frame(page), window.write));
            last = table;
        }
        if last != 0 {
            H::dma_sync(last);
        }
        self.put(place, Some(window));
        self.count += 1;
        if self.device.is_some() && !H::dma_mapped(self.domain, window.address, window.pages as usize) {
            refused("a mapping");
        }
        Ok(())
    }

    /// Unmaps the window in place `index`: clears its entries and, if a
    /// device is attached, waits for the IOMMU to confirm that the device can
    /// no longer reach the frames. Returns the window, whose reference to its
    /// memory the caller may drop now, and not before.
    pub fn unmap(&mut self, index: usize) -> Window {
        let window = self.window(index).expect("a window to unmap");
        self.clear(window.address, window.pages as usize);
        if self.device.is_some() && !H::dma_unmapped(self.domain, window.address, window.pages as usize) {
            refused("an invalidation");
        }
        self.put(index, None);
        self.count -= 1;
        window
    }

    /// Lets the function at `address` use this space.
    pub fn attach(&mut self, address: u32) {
        assert!(self.device.is_none(), "one device a space");
        if !H::dma_attach(address, self.domain, self.root) {
            refused("an attachment");
        }
        self.device = Some(address);
    }

    /// Blocks the attached function, if there is one. Once this returns it
    /// reaches nothing, and nothing it asked for is on its way.
    pub fn detach(&mut self) {
        if let Some(address) = self.device.take() {
            if !H::dma_detach(address, self.domain) {
                refused("a detachment");
            }
        }
    }

    /// Frees tables below the first ones, a bounded number of them, as an
    /// address space does (`AddressSpace::free_step`): reads at most `look`
    /// entries of the tables above the last level and frees at most about
    /// `most` tables (one more, when a table above empties). Returns how many
    /// it freed; the space `is_empty` once there is nothing more to free.
    ///
    /// The space has no window and no device, and gets none before it is
    /// empty: whoever trims it has seen to that.
    pub fn trim(&mut self, mut look: usize, most: usize) -> usize {
        assert!(self.count == 0 && self.device.is_none(), "a space in use is trimmed");
        let before = self.tables;
        let first = H::dma_levels() - 2;
        while self.tables > first && look > 0 && before - self.tables < most {
            if self.cursor >= LIMIT {
                self.cursor = 0;
            }
            let slot = (self.cursor >> 30) as usize;
            let entry = self.get(self.top, slot);
            if entry == 0 {
                self.cursor = (self.cursor & !(MIDDLE_SPAN - 1)) + MIDDLE_SPAN;
                look -= 1;
                continue;
            }
            let middle = H::dma_entry_address(entry);
            let mut at = (self.cursor >> 21) as usize & 0x1ff;
            while at < 512 && look > 0 && before - self.tables < most {
                let leaf = self.get(middle, at);
                if leaf != 0 {
                    self.set(middle, at, 0);
                    self.free_table(H::dma_entry_address(leaf));
                }
                at += 1;
                self.cursor += LEAF_SPAN;
                look -= 1;
            }
            if at == 512 {
                self.set(self.top, slot, 0);
                self.free_table(middle);
            }
        }
        if self.tables == first {
            self.cursor = 0;
        }
        before - self.tables
    }

    /// The entry for device address `address`, if one is there: for tests.
    #[cfg(any(test, feature = "fake"))]
    pub fn entry(&mut self, address: u64) -> Option<u64> {
        let table = self.leaf(address, false).ok()??;
        let entry = self.get(table, (address >> 12) as usize & 0x1ff);
        (entry != 0).then_some(entry)
    }
}

/// Frees every frame it has, in one go. The paths that must stay bounded
/// have unmapped its windows, detached its device and trimmed its tables
/// before, so that this frees two or three frames.
impl<H: DmaHost> Drop for Space<H> {
    fn drop(&mut self) {
        if self.root != 0 {
            self.count = 0;
            self.device = None;
            self.trim(usize::MAX, usize::MAX);
            if self.top != self.root {
                release_kernel::<H>(self.top);
            }
            release_kernel::<H>(self.root);
        }
        if self.list != 0 {
            release_kernel::<H>(self.list);
        }
    }
}

/// What a claimed PCI function is, by device slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Held {
    pub address: u32,
    pub quality: u64,
    /// The space it is attached to, by slot.
    pub space: Option<usize>,
}

/// What the kernel counts of DMA, for the metrics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Functions handed out since boot: confined with interrupts confined
    /// too, confined but weaker, and trusted.
    pub confined: u64,
    pub weaker: u64,
    pub trusted: u64,
    /// Of those, how many share an isolation group whose other functions are
    /// held off.
    pub shared: u64,
    /// Windows mapped and unmapped, and the pages of each.
    pub mapped: u64,
    pub unmapped: u64,
    pub pages_mapped: u64,
    pub pages_unmapped: u64,
    /// Devices attached and detached.
    pub attached: u64,
    pub detached: u64,
}

/// Everything of DMA that the world lock guards.
pub struct Dma<H: DmaHost> {
    pub spaces: [Option<Space<H>>; SPACES],
    /// Per device slot: the PCI function whose object is in it.
    pub held: [Option<Held>; FUNCTIONS],
    /// How many windows there are, in all spaces: nothing is looked for when
    /// there are none.
    pub windows: usize,
    pub counts: Counts,
}

impl<H: DmaHost> Dma<H> {
    pub const fn new() -> Self {
        Dma {
            spaces: [const { None }; SPACES],
            held: [None; FUNCTIONS],
            windows: 0,
            counts: Counts {
                confined: 0,
                weaker: 0,
                trusted: 0,
                shared: 0,
                mapped: 0,
                unmapped: 0,
                pages_mapped: 0,
                pages_unmapped: 0,
                attached: 0,
                detached: 0,
            },
        }
    }

    /// A window made through the capability with id `via`, as its space's
    /// slot and its place there. A sweep of at most `SPACES * WINDOWS`
    /// entries, and of none when there is no window.
    pub fn window_via(&self, via: u64) -> Option<(usize, usize)> {
        self.find(|window| window.via == via)
    }

    /// A window of memory object `object`.
    pub fn window_of(&self, object: ObjectId) -> Option<(usize, usize)> {
        self.find(|window| window.object == object)
    }

    fn find(&self, wanted: impl Fn(&Window) -> bool) -> Option<(usize, usize)> {
        if self.windows == 0 {
            return None;
        }
        self.spaces.iter().enumerate().find_map(|(slot, space)| {
            let (place, _) = space.as_ref()?.windows().find(|(_, window)| wanted(window))?;
            Some((slot, place))
        })
    }
}

impl<H: DmaHost> Default for Dma<H> {
    fn default() -> Self {
        Self::new()
    }
}
