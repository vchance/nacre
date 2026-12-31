//! One remapping unit: what it can do ([`Caps`]), and the sequences that set
//! it up, attach and detach devices, invalidate its caches, read its faults
//! and remap interrupts ([`Unit`]).
//!
//! The caller supplies the registers ([`Registers`]) and the frames the
//! unit's structures are in ([`Memory`]), and keeps one caller at a time on a
//! unit. Second-stage page tables are not written here: whoever owns a DMA
//! space writes them with [`entry`] and [`table_entry`], and tells the unit
//! what changed ([`Unit::mapped`], [`Unit::unmapped`]).
//!
//! # The order that matters
//!
//! A frame a device could reach is reused only after [`Unit::unmapped`] or
//! [`Unit::detach`] has returned `Ok`. Both invalidate with read and write
//! draining, which the specification completes only once requests already
//! translated have been committed to memory (6.5.4), and both wait for the
//! unit to say so. If one returns an error the unit is [`Unit::failed`] for
//! good: the caller keeps the frames for ever.

/// Register offsets (11.4).
mod reg {
    pub const VERSION: usize = 0x00;
    pub const CAPABILITY: usize = 0x08;
    pub const EXTENDED: usize = 0x10;
    pub const COMMAND: usize = 0x18;
    pub const STATUS: usize = 0x1c;
    pub const ROOT: usize = 0x20;
    pub const CONTEXT_COMMAND: usize = 0x28;
    pub const FAULT_STATUS: usize = 0x34;
    pub const FAULT_CONTROL: usize = 0x38;
    pub const FAULT_DATA: usize = 0x3c;
    pub const FAULT_ADDRESS: usize = 0x40;
    pub const FAULT_UPPER: usize = 0x44;
    pub const PROTECTED: usize = 0x64;
    pub const QUEUE_HEAD: usize = 0x80;
    pub const QUEUE_TAIL: usize = 0x88;
    pub const QUEUE_ADDRESS: usize = 0x90;
    pub const INTERRUPT_TABLE: usize = 0xb8;
}

/// Bits of the global command and status registers, which share positions
/// (11.4.4).
pub mod global {
    pub const TRANSLATION: u32 = 1 << 31;
    pub const SET_ROOT: u32 = 1 << 30;
    pub const FLUSH_WRITES: u32 = 1 << 27;
    pub const QUEUE: u32 = 1 << 26;
    pub const INTERRUPTS: u32 = 1 << 25;
    pub const SET_INTERRUPT_TABLE: u32 = 1 << 24;
    pub const COMPATIBILITY: u32 = 1 << 23;
    /// The bits that stay as they were written; the others are commands.
    pub const STATE: u32 = TRANSLATION | QUEUE | INTERRUPTS | COMPATIBILITY;
}

/// Bits of the fault status register (11.4.7.1).
pub mod fault_status {
    /// A fault was lost for want of a free record.
    pub const OVERFLOW: u32 = 1;
    pub const PENDING: u32 = 2;
    /// Invalidation queue error, completion error, time-out.
    pub const QUEUE_ERRORS: u32 = 0x70;
}

/// How many times a wait reads its register or status word before the unit
/// is given up as failed (docs/iommu.md 11.7).
pub const POLLS: usize = 1 << 16;

/// Entries in the invalidation queue: one frame of 128-bit descriptors.
const QUEUE_ENTRIES: usize = 256;

/// Entries in the interrupt remapping table the kernel uses: one frame.
pub const INTERRUPT_ENTRIES: usize = 256;

/// A unit's registers, by offset from their base. The unit decodes 32- and
/// 64-bit accesses to registers of those sizes.
pub trait Registers {
    fn read32(&self, offset: usize) -> u32;
    fn write32(&self, offset: usize, value: u32);
    fn read64(&self, offset: usize) -> u64;
    fn write64(&self, offset: usize, value: u64);
}

/// The frames a unit's structures are in, as 512 words each, by the frame's
/// physical address. `index` is below 512.
pub trait Memory {
    fn read(&self, frame: u64, index: usize) -> u64;
    fn write(&self, frame: u64, index: usize, value: u64);
    /// Makes the words written to `frame` visible to a unit that does not
    /// snoop the processor's caches. Called only for such a unit.
    fn flush(&self, _frame: u64) {}
}

/// A second-stage entry that maps the page at physical `frame`: the device
/// may read it, and write it if `write` (9.8).
pub const fn entry(frame: u64, write: bool) -> u64 {
    frame | 1 | (write as u64) << 1
}

/// A second-stage entry that points at the table at physical `table`. What a
/// device may do is the leaf's to say.
pub const fn table_entry(table: u64) -> u64 {
    table | 3
}

/// The physical address a second-stage entry holds.
pub const fn entry_address(entry: u64) -> u64 {
    entry & 0x000f_ffff_ffff_f000
}

/// Why the kernel will not drive a unit (docs/iommu.md 11.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// It has neither three- nor four-level second-stage tables.
    Width,
    /// It cannot drain reads and writes on invalidation, so nothing says when
    /// a frame may be reused.
    Draining,
    /// It has fewer domain numbers than the kernel has DMA spaces.
    Domains,
    /// It has no invalidation queue and refuses the registers (version 6 on).
    Invalidation,
    /// Its fault records or its IOTLB registers lie past the registers its
    /// table says it has.
    Registers,
}

/// What a unit reports of itself (11.4.1 to 11.4.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    pub version: u32,
    pub capability: u64,
    pub extended: u64,
}

impl Caps {
    pub fn read(registers: &impl Registers) -> Caps {
        Caps {
            version: registers.read32(reg::VERSION),
            capability: registers.read64(reg::CAPABILITY),
            extended: registers.read64(reg::EXTENDED),
        }
    }

    /// The architecture's major version.
    pub fn major(&self) -> u32 {
        self.version >> 4 & 0xf
    }

    /// How many domain numbers it has: 2^(4 + 2N).
    pub fn domains(&self) -> u32 {
        1 << (4 + 2 * (self.capability & 7))
    }

    /// How many levels the second-stage tables the kernel gives it have:
    /// three (39 bits) if it can, else four (48 bits).
    pub fn levels(&self) -> Option<u8> {
        let widths = self.capability >> 8 & 0x1f;
        if widths & 2 != 0 {
            Some(3)
        } else if widths & 4 != 0 {
            Some(4)
        } else {
            None
        }
    }

    /// It caches entries that are not present, so every change must be
    /// followed by an invalidation (6.1). Only emulations do.
    pub fn caching(&self) -> bool {
        self.capability & 1 << 7 != 0
    }

    /// Its table walks may miss writes still in the memory controller's
    /// buffer (6.8).
    pub fn buffered(&self) -> bool {
        self.capability & 1 << 4 != 0
    }

    /// It drains both reads and writes on request (6.5.4).
    pub fn drains(&self) -> bool {
        self.capability >> 54 & 3 == 3
    }

    /// The largest order of pages one page-selective invalidation covers, if
    /// it has them.
    pub fn page_selective(&self) -> Option<u32> {
        (self.capability & 1 << 39 != 0).then_some((self.capability >> 48 & 0x3f) as u32)
    }

    /// It has protected memory regions (11.4.8).
    pub fn protects(&self) -> bool {
        self.capability & 0x60 != 0
    }

    fn fault_offset(&self) -> usize {
        (self.capability >> 24 & 0x3ff) as usize * 16
    }

    /// How many fault records it has, 1 to 256.
    pub fn fault_records(&self) -> usize {
        (self.capability >> 40 & 0xff) as usize + 1
    }

    fn iotlb_offset(&self) -> usize {
        (self.extended >> 8 & 0x3ff) as usize * 16
    }

    /// Its walks see the processor's caches (page-walk coherency).
    pub fn coherent(&self) -> bool {
        self.extended & 1 != 0
    }

    pub fn queued(&self) -> bool {
        self.extended & 2 != 0
    }

    pub fn remaps_interrupts(&self) -> bool {
        self.extended & 8 != 0
    }

    /// Its interrupt table entries can name 32-bit APIC IDs.
    pub fn extended_interrupts(&self) -> bool {
        self.extended & 16 != 0
    }

    /// Whether the registers this unit says it has, in `bytes` bytes from its
    /// base, include its fault records and, without an invalidation queue, its
    /// IOTLB registers: they may lie past the first page (11.4), and the
    /// kernel reads only what is in the bytes it maps.
    pub fn within(&self, bytes: usize) -> Result<(), Refusal> {
        let faults = self.fault_offset() + self.fault_records() * 16;
        let iotlb = if self.queued() { 0 } else { self.iotlb_offset() + 16 };
        if faults > bytes || iotlb > bytes {
            return Err(Refusal::Registers);
        }
        Ok(())
    }

    /// Whether the kernel drives a unit like this, with `spaces` DMA spaces
    /// (domain numbers 1 to `spaces`).
    pub fn usable(&self, spaces: u32) -> Result<(), Refusal> {
        if self.levels().is_none() {
            return Err(Refusal::Width);
        }
        if !self.drains() {
            return Err(Refusal::Draining);
        }
        if self.domains() <= spaces {
            return Err(Refusal::Domains);
        }
        if !self.queued() && self.major() >= 6 {
            return Err(Refusal::Invalidation);
        }
        Ok(())
    }
}

/// Why a sequence did not finish. After any of these but `Busy` the unit is
/// failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The unit did not confirm within `POLLS` reads.
    Timeout,
    /// The unit reported an error in the invalidation queue (these bits of
    /// the fault status register).
    Queue(u32),
    /// The unit failed before; nothing more is asked of it.
    Failed,
    /// The context entry is in use: the device is attached already.
    Busy,
    /// Interrupt remapping needs the invalidation queue and `ECAP.IR`.
    Unsupported,
}

/// How much an invalidation covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    Global,
    /// Everything of this domain number.
    Domain(u16),
    /// `2^order` pages of a domain from an address aligned to as many.
    Pages(u16, u64, u32),
}

/// A fault the unit recorded (11.4.7.6): a request it refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault {
    /// Who asked: bus, device and function.
    pub source: u16,
    /// Why it was refused (the specification's table of fault reasons).
    pub reason: u8,
    /// The page asked for; for an interrupt request, its index.
    pub address: u64,
    /// A read rather than a write.
    pub read: bool,
}

/// The most buses a unit has context tables for: bus 0 and those behind root
/// ports whose endpoint may be handed out (docs/design-nvme.md K2).
pub const CONTEXTS: usize = 8;

/// The context tables of a unit, by bus. A bus without one has no root
/// entry, so every request from it is refused (9.1).
#[derive(Clone, Copy, Debug)]
pub struct Contexts {
    tables: [(u8, u64); CONTEXTS],
    count: usize,
}

impl Contexts {
    pub const fn new() -> Contexts {
        Contexts {
            tables: [(0, 0); CONTEXTS],
            count: 0,
        }
    }

    /// Gives bus `bus` the context table `frame`, zeroed (every entry not
    /// present), in the root table at `root`. Done before [`Unit::start`],
    /// whose invalidations make the unit see it. `false`, with nothing
    /// written, if the bus has one already or there is no room.
    pub fn add(&mut self, m: &impl Memory, root: u64, bus: u8, frame: u64) -> bool {
        if self.of(bus).is_some() || self.count == CONTEXTS || frame == 0 || frame % 4096 != 0 {
            return false;
        }
        m.write(root, usize::from(bus) * 2, frame | 1);
        self.tables[self.count] = (bus, frame);
        self.count += 1;
        true
    }

    /// No more buses can be given a table.
    pub fn full(&self) -> bool {
        self.count == CONTEXTS
    }

    /// The context table of bus `bus`, if it has one.
    pub fn of(&self, bus: u8) -> Option<u64> {
        self.tables[..self.count].iter().find(|&&(b, _)| b == bus).map(|&(_, frame)| frame)
    }

    /// Every bus with a table, and the table.
    pub fn each(&self) -> impl Iterator<Item = (u8, u64)> + '_ {
        self.tables[..self.count].iter().copied()
    }
}

impl Default for Contexts {
    fn default() -> Contexts {
        Contexts::new()
    }
}

/// The MSI address that names interrupt-table entry `index` (VT-d 5.1.6).
/// The format bit is set and the subhandle is not, so the data register stays
/// zero and the index is the handle in the address.
pub fn message_address(index: u16) -> u32 {
    0xFEE0_0000 | (u32::from(index & 0x7fff) << 5) | (u32::from(index >> 15) << 2) | (1 << 4)
}

/// An interrupt remapping table entry for a remapped interrupt (9.9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interrupt {
    pub vector: u8,
    /// The APIC ID it goes to.
    pub destination: u32,
    /// Level- rather than edge-triggered.
    pub level: bool,
    /// The only source ID allowed to raise it, if one is named.
    pub source: Option<u16>,
}

/// A remapping unit the kernel drives.
#[derive(Debug)]
pub struct Unit {
    pub caps: Caps,
    /// The state bits of the global command register, as last written.
    command: u32,
    /// The invalidation queue's frame, or 0 when the registers are used.
    queue: u64,
    /// The frame whose first word the unit writes a wait's status to.
    status: u64,
    tail: usize,
    serial: u32,
    failed: bool,
    /// Interrupt table entries name 32-bit APIC IDs.
    wide: bool,
    /// Invalidations asked for and confirmed, for the metrics.
    pub invalidations: u64,
}

impl Unit {
    /// A unit with these capabilities, not yet started.
    pub fn new(caps: Caps) -> Unit {
        Unit {
            caps,
            command: 0,
            queue: 0,
            status: 0,
            tail: 0,
            serial: 0,
            failed: false,
            wide: false,
            invalidations: 0,
        }
    }

    /// It did not confirm something once: nothing it confines can be
    /// trusted to be confined, and nothing more is asked of it.
    pub fn failed(&self) -> bool {
        self.failed
    }

    fn fail<T>(&mut self, failure: Failure) -> Result<T, Failure> {
        self.failed = true;
        Err(failure)
    }

    /// Reads the status register until `done` holds of it.
    fn wait_status(&mut self, r: &impl Registers, done: impl Fn(u32) -> bool) -> Result<(), Failure> {
        for _ in 0..POLLS {
            if done(r.read32(reg::STATUS)) {
                return Ok(());
            }
        }
        self.fail(Failure::Timeout)
    }

    /// Writes the command register with `once` added to the state bits, and
    /// waits for the status register to show `mask` as `set`.
    fn command(&mut self, r: &impl Registers, once: u32, mask: u32, set: bool) -> Result<(), Failure> {
        r.write32(reg::COMMAND, self.command | once);
        self.wait_status(r, |status| (status & mask != 0) == set)
    }

    /// Takes the unit over: the invalidation queue in `queue` (a zeroed
    /// frame, with a second for wait statuses) if the unit has one and one is
    /// given, the root table at `root`, whose context tables have every entry
    /// not present, and translation on. From `Ok` on, no device under the
    /// unit reaches memory until it is attached.
    ///
    /// Translation is not turned off on the way if firmware left it on:
    /// that would open what firmware had closed.
    pub fn start(
        &mut self,
        r: &impl Registers,
        m: &impl Memory,
        root: u64,
        queue: Option<(u64, u64)>,
    ) -> Result<(), Failure> {
        if self.failed {
            return Err(Failure::Failed);
        }
        self.command = r.read32(reg::STATUS) & global::STATE;
        // Interrupt remapping firmware left on would go on using a table the
        // kernel does not own, through a queue it is about to replace.
        if self.command & global::INTERRUPTS != 0 {
            self.command &= !global::INTERRUPTS;
            self.command(r, 0, global::INTERRUPTS, false)?;
        }
        if self.command & global::QUEUE != 0 {
            // Let it finish what firmware queued (11.4.9), then stop it.
            for _ in 0..POLLS {
                if r.read64(reg::QUEUE_HEAD) == r.read64(reg::QUEUE_TAIL) {
                    break;
                }
            }
            self.command &= !global::QUEUE;
            self.command(r, 0, global::QUEUE, false)?;
        }
        match queue {
            Some((queue, status)) if self.caps.queued() => {
                r.write64(reg::QUEUE_TAIL, 0);
                // 128-bit descriptors, 2^8 of them.
                r.write64(reg::QUEUE_ADDRESS, queue);
                self.queue = queue;
                self.status = status;
                self.tail = 0;
                self.command |= global::QUEUE;
                self.command(r, 0, global::QUEUE, true)?;
            }
            _ if self.caps.major() >= 6 => return self.fail(Failure::Unsupported),
            _ => {}
        }
        // Legacy mode: bits 11:10 zero.
        r.write64(reg::ROOT, root);
        self.command(r, global::SET_ROOT, global::SET_ROOT, true)?;
        // 6.6: after the pointer is set, both caches, globally, in this order.
        self.invalidate_context(r, m)?;
        self.invalidate(r, m, Scope::Global, false)?;
        if self.command & global::TRANSLATION == 0 {
            self.command |= global::TRANSLATION;
            self.command(r, 0, global::TRANSLATION, true)?;
        }
        // Protected regions firmware set would refuse DMA the tables allow;
        // with translation on they protect nothing more (Linux does the same).
        if self.caps.protects() && r.read32(reg::PROTECTED) & 1 << 31 != 0 {
            r.write32(reg::PROTECTED, 0);
            for _ in 0..POLLS {
                if r.read32(reg::PROTECTED) & 1 == 0 {
                    break;
                }
            }
        }
        Ok(())
    }

    /// Puts `descriptors` and a wait descriptor in the queue and waits for
    /// the unit to write the wait's status (6.5.2.8).
    fn submit(&mut self, r: &impl Registers, m: &impl Memory, descriptors: &[[u64; 2]]) -> Result<(), Failure> {
        debug_assert!(descriptors.len() < QUEUE_ENTRIES - 1);
        self.serial = self.serial.wrapping_add(1).max(1);
        m.write(self.status, 0, 0);
        // Type 5, status write, the data; then where to write it.
        let wait = [5 | 1 << 5 | u64::from(self.serial) << 32, self.status];
        for descriptor in descriptors.iter().chain([&wait]) {
            m.write(self.queue, 2 * self.tail, descriptor[0]);
            m.write(self.queue, 2 * self.tail + 1, descriptor[1]);
            self.tail = (self.tail + 1) % QUEUE_ENTRIES;
        }
        if !self.caps.coherent() {
            m.flush(self.status);
            m.flush(self.queue);
        }
        r.write64(reg::QUEUE_TAIL, (self.tail as u64) << 4);
        for _ in 0..POLLS {
            if m.read(self.status, 0) as u32 == self.serial {
                return Ok(());
            }
            let errors = r.read32(reg::FAULT_STATUS) & fault_status::QUEUE_ERRORS;
            if errors != 0 {
                r.write32(reg::FAULT_STATUS, errors);
                return self.fail(Failure::Queue(errors));
            }
        }
        self.fail(Failure::Timeout)
    }

    /// Empties the context cache, all of it. Attaching and detaching are
    /// rare, so nothing finer is used.
    fn invalidate_context(&mut self, r: &impl Registers, m: &impl Memory) -> Result<(), Failure> {
        if self.failed {
            return Err(Failure::Failed);
        }
        self.invalidations += 1;
        if self.queue != 0 {
            // Type 1, global (6.5.2.1).
            return self.submit(r, m, &[[1 | 1 << 4, 0]]);
        }
        // Invalidate, global (11.4.6.1).
        r.write64(reg::CONTEXT_COMMAND, 1 << 63 | 1 << 61);
        for _ in 0..POLLS {
            if r.read64(reg::CONTEXT_COMMAND) >> 63 == 0 {
                return Ok(());
            }
        }
        self.fail(Failure::Timeout)
    }

    /// Empties the IOTLB of `scope`, and waits. With `drain`, requests the
    /// unit had translated are committed before it confirms.
    fn invalidate(&mut self, r: &impl Registers, m: &impl Memory, scope: Scope, drain: bool) -> Result<(), Failure> {
        if self.failed {
            return Err(Failure::Failed);
        }
        self.invalidations += 1;
        let (granularity, domain, address) = match scope {
            Scope::Global => (1u64, 0, 0),
            Scope::Domain(domain) => (2, u64::from(domain), 0),
            Scope::Pages(domain, address, order) => (3, u64::from(domain), address | u64::from(order)),
        };
        let drain = u64::from(drain);
        if self.queue != 0 {
            // Type 2; drain writes is bit 6, drain reads bit 7 (6.5.2.3).
            let low = 2 | granularity << 4 | drain << 6 | drain << 7 | domain << 16;
            return self.submit(r, m, &[[low, address]]);
        }
        let at = self.caps.iotlb_offset();
        if granularity == 3 {
            r.write64(at, address);
        }
        // Invalidate; drain reads is bit 49, drain writes bit 48 (11.4.6.3).
        r.write64(at + 8, 1 << 63 | granularity << 60 | drain << 49 | drain << 48 | domain << 32);
        for _ in 0..POLLS {
            if r.read64(at + 8) >> 63 == 0 {
                return Ok(());
            }
        }
        self.fail(Failure::Timeout)
    }

    /// The scope that covers `pages` pages of `domain` from `address`: the
    /// smallest aligned block of a power of two of pages that holds them, if
    /// the unit takes one that large, else the whole domain.
    fn pages(&self, domain: u16, address: u64, pages: u64) -> Scope {
        let Some(most) = self.caps.page_selective() else {
            return Scope::Domain(domain);
        };
        let end = address.saturating_add(pages.saturating_mul(4096));
        let mut order = pages.max(1).next_power_of_two().trailing_zeros();
        while order <= most {
            let size = 4096u64 << order;
            let base = address & !(size - 1);
            if base.saturating_add(size) >= end {
                return Scope::Pages(domain, base, order);
            }
            order += 1;
        }
        Scope::Domain(domain)
    }

    /// Lets the function with number `function` on the bus whose context
    /// table is the frame `context` use the tables at `tables`, of `levels`
    /// levels, as domain `domain` (not 0). The caller turns bus mastering on
    /// after this returns `Ok`, not before.
    pub fn attach(
        &mut self,
        r: &impl Registers,
        m: &impl Memory,
        context: u64,
        function: u8,
        domain: u16,
        tables: u64,
        levels: u8,
    ) -> Result<(), Failure> {
        if self.failed {
            return Err(Failure::Failed);
        }
        let at = usize::from(function) * 2;
        if m.read(context, at) & 1 != 0 {
            return Err(Failure::Busy);
        }
        // Address width, domain; then the pointer with translation type 00
        // (untranslated requests only) and present (9.3). Fault recording on.
        m.write(context, at + 1, u64::from(levels - 2) | u64::from(domain) << 8);
        m.write(context, at, tables | 1);
        if !self.caps.coherent() {
            m.flush(context);
        }
        // A unit that caches what is not present has the old entry; one that
        // does not may still have the write in a buffer, which an
        // invalidation flushes first (6.8). Either way, the same two.
        self.invalidate_context(r, m)?;
        self.invalidate(r, m, Scope::Domain(domain), false)
    }

    /// Takes the function's context entry away: it is blocked again. The
    /// caller turns bus mastering off first. `Ok` means no request of the
    /// device translated before this is still on its way to memory.
    pub fn detach(
        &mut self,
        r: &impl Registers,
        m: &impl Memory,
        context: u64,
        function: u8,
        domain: u16,
    ) -> Result<(), Failure> {
        if self.failed {
            return Err(Failure::Failed);
        }
        let at = usize::from(function) * 2;
        m.write(context, at, 0);
        m.write(context, at + 1, 0);
        if !self.caps.coherent() {
            m.flush(context);
        }
        self.invalidate_context(r, m)?;
        self.invalidate(r, m, Scope::Domain(domain), true)
    }

    /// Entries of `domain` that were not present were written, `pages` pages
    /// from `address`: makes the unit see them, if it would not by itself.
    pub fn mapped(&mut self, r: &impl Registers, m: &impl Memory, domain: u16, address: u64, pages: u64) -> Result<(), Failure> {
        if self.failed {
            return Err(Failure::Failed);
        }
        if self.caps.caching() {
            let scope = self.pages(domain, address, pages);
            return self.invalidate(r, m, scope, false);
        }
        if self.caps.buffered() {
            return self.command(r, global::FLUSH_WRITES, global::FLUSH_WRITES, false);
        }
        Ok(())
    }

    /// Entries of `domain` were cleared, `pages` pages from `address`: `Ok`
    /// once no device can reach the frames they named, by a cached
    /// translation or by a request under way.
    pub fn unmapped(&mut self, r: &impl Registers, m: &impl Memory, domain: u16, address: u64, pages: u64) -> Result<(), Failure> {
        let scope = self.pages(domain, address, pages);
        self.invalidate(r, m, scope, true)
    }

    /// Stops the unit recording faults of the function (9.3: the flag counts
    /// whether or not the entry is present).
    pub fn quiet(&mut self, r: &impl Registers, m: &impl Memory, context: u64, function: u8) -> Result<(), Failure> {
        if self.failed {
            return Err(Failure::Failed);
        }
        let at = usize::from(function) * 2;
        m.write(context, at, m.read(context, at) | 2);
        if !self.caps.coherent() {
            m.flush(context);
        }
        self.invalidate_context(r, m)
    }

    /// Aims the unit's fault interrupt: the message's address (low and high)
    /// and data, as for a message-signalled interrupt in compatibility
    /// format (5.1.6), and unmasks it.
    pub fn fault_interrupt(&mut self, r: &impl Registers, address: u32, upper: u32, data: u32) {
        r.write32(reg::FAULT_DATA, data);
        r.write32(reg::FAULT_ADDRESS, address);
        r.write32(reg::FAULT_UPPER, upper);
        r.write32(reg::FAULT_CONTROL, 0);
    }

    /// Passes each recorded fault to `visit` and clears it. Returns how many
    /// there were, and whether the unit says it lost some for want of a free
    /// record. Reads each record once, so it ends whatever the registers say.
    pub fn faults(&mut self, r: &impl Registers, mut visit: impl FnMut(Fault)) -> (usize, bool) {
        let at = self.caps.fault_offset();
        let mut count = 0;
        for record in 0..self.caps.fault_records() {
            let high = r.read64(at + record * 16 + 8);
            if high >> 63 == 0 {
                continue;
            }
            let low = r.read64(at + record * 16);
            visit(Fault {
                source: high as u16,
                reason: (high >> 32) as u8,
                address: low & !0xfff,
                read: high >> 62 & 1 != 0,
            });
            // Writing the flag clears the record.
            r.write64(at + record * 16 + 8, 1 << 63);
            count += 1;
        }
        let overflow = r.read32(reg::FAULT_STATUS) & fault_status::OVERFLOW != 0;
        if overflow {
            r.write32(reg::FAULT_STATUS, fault_status::OVERFLOW);
        }
        (count, overflow)
    }

    /// Turns interrupt remapping on with the table in the zeroed frame
    /// `table` ([`INTERRUPT_ENTRIES`] entries, none present), blocking
    /// requests in the old format. `wide` if destinations are 32-bit APIC IDs
    /// (the processors run in x2APIC mode and the unit can).
    pub fn remap_interrupts(&mut self, r: &impl Registers, m: &impl Memory, table: u64, wide: bool) -> Result<(), Failure> {
        if self.failed {
            return Err(Failure::Failed);
        }
        if !self.caps.remaps_interrupts() || self.queue == 0 || (wide && !self.caps.extended_interrupts()) {
            return Err(Failure::Unsupported);
        }
        self.wide = wide;
        // 2^(7 + 1) entries; bit 11 is the extended mode (11.4.10).
        r.write64(reg::INTERRUPT_TABLE, table | u64::from(wide) << 11 | 7);
        self.command(r, global::SET_INTERRUPT_TABLE, global::SET_INTERRUPT_TABLE, true)?;
        // 6.7: the interrupt entry cache, globally (type 4).
        self.submit(r, m, &[[4, 0]])?;
        self.command &= !global::COMPATIBILITY;
        self.command |= global::INTERRUPTS;
        self.command(r, 0, global::INTERRUPTS, true)
    }

    /// Whether interrupts are remapped.
    pub fn remapping(&self) -> bool {
        self.command & global::INTERRUPTS != 0 && !self.failed
    }

    /// Writes entry `index` of the interrupt table in frame `table`, present
    /// or (`None`) not, and makes the unit forget the old one. The source ID
    /// is in the second word, written first, so that an entry that changes
    /// only where it goes changes in one write.
    pub fn interrupt(
        &mut self,
        r: &impl Registers,
        m: &impl Memory,
        table: u64,
        index: usize,
        interrupt: Option<Interrupt>,
    ) -> Result<(), Failure> {
        if self.failed {
            return Err(Failure::Failed);
        }
        let index = index % INTERRUPT_ENTRIES;
        let (low, high) = match interrupt {
            None => (0, 0),
            Some(i) => {
                let destination = if self.wide { u64::from(i.destination) } else { u64::from(i.destination & 0xff) << 8 };
                // Present, physical destination, fixed delivery, remapped.
                let low = 1 | u64::from(i.level) << 4 | u64::from(i.vector) << 16 | destination << 32;
                // Verify all 16 bits of the source ID (SVT 01, SQ 00).
                let high = i.source.map_or(0, |source| u64::from(source) | 1 << 18);
                (low, high)
            }
        };
        if interrupt.is_none() {
            m.write(table, 2 * index, 0);
        }
        m.write(table, 2 * index + 1, high);
        m.write(table, 2 * index, low);
        if !self.caps.coherent() {
            m.flush(table);
        }
        if self.queue == 0 {
            return Ok(());
        }
        // Type 4, one index (6.5.2.7).
        self.submit(r, m, &[[4 | 1 << 4 | (index as u64) << 32, 0]])
    }
}
