//! A model of a VT-d remapping unit, for the tests: its registers, the
//! memory its structures are in, and what the hardware does with them when a
//! device asks for memory (specification 3.4.2) or raises an interrupt
//! (5.1.4).
//!
//! It keeps a context cache, an IOTLB and an interrupt entry cache that only
//! an invalidation empties, so a driver that forgets one, or does them in
//! the wrong order, is seen: the device still reaches what was unmapped.
#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use iommu::vtd::{Memory, Registers, fault_status, global};

/// What the model unit was asked to do, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    ContextInvalidation,
    /// Granularity (1 global, 2 domain, 3 pages), domain, address, order,
    /// and whether both drains were asked for.
    Invalidation(u64, u16, u64, u32, bool),
    InterruptInvalidation,
    Wait,
    WriteFlush,
    RootSet(u64),
    Translation(bool),
    Remapping(bool),
}

#[derive(Clone, Copy, Debug)]
struct Context {
    present: bool,
    quiet: bool,
    domain: u16,
    tables: u64,
    levels: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub queued: bool,
    pub caching: bool,
    pub four_levels: bool,
    pub page_selective: bool,
    pub records: usize,
    pub interrupts: bool,
    pub buffered: bool,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            queued: true,
            caching: false,
            four_levels: false,
            page_selective: true,
            records: 1,
            interrupts: true,
            buffered: false,
        }
    }
}

const FAULT_OFFSET: usize = 0x220;
const IOTLB_OFFSET: usize = 0x0f0;

pub struct Model {
    pub options: Options,
    frames: RefCell<HashMap<u64, Box<[u64; 512]>>>,
    next: Cell<u64>,
    status: Cell<u32>,
    root: Cell<u64>,
    root_live: Cell<u64>,
    queue: Cell<u64>,
    head: Cell<u64>,
    table: Cell<u64>,
    table_live: Cell<u64>,
    fault_status: Cell<u32>,
    fault_control: Cell<u32>,
    records: RefCell<Vec<[u64; 2]>>,
    context_command: Cell<u64>,
    iotlb: Cell<u64>,
    iva: Cell<u64>,
    contexts: RefCell<HashMap<u16, Context>>,
    translations: RefCell<HashMap<(u16, u64), Option<(u64, bool)>>>,
    entries: RefCell<HashMap<usize, [u64; 2]>>,
    pub events: RefCell<Vec<Event>>,
    /// Fault interrupts raised.
    pub interrupts: Cell<usize>,
    /// The unit stops confirming anything.
    pub stuck: Cell<bool>,
    /// The unit reports this queue error at the next submission.
    pub queue_error: Cell<u32>,
    /// Writes to memory are buffered until flushed, for `buffered` units.
    pending: RefCell<Vec<(u64, usize, u64)>>,
}

impl Model {
    pub fn new(options: Options) -> Model {
        Model {
            options,
            frames: RefCell::new(HashMap::new()),
            next: Cell::new(0x10_0000),
            status: Cell::new(0),
            root: Cell::new(0),
            root_live: Cell::new(0),
            queue: Cell::new(0),
            head: Cell::new(0),
            table: Cell::new(0),
            table_live: Cell::new(0),
            fault_status: Cell::new(0),
            fault_control: Cell::new(1 << 31),
            records: RefCell::new(vec![[0; 2]; options.records]),
            context_command: Cell::new(0),
            iotlb: Cell::new(0),
            iva: Cell::new(0),
            contexts: RefCell::new(HashMap::new()),
            translations: RefCell::new(HashMap::new()),
            entries: RefCell::new(HashMap::new()),
            events: RefCell::new(Vec::new()),
            interrupts: Cell::new(0),
            stuck: Cell::new(false),
            queue_error: Cell::new(0),
            pending: RefCell::new(Vec::new()),
        }
    }

    /// A new zeroed frame.
    pub fn frame(&self) -> u64 {
        let at = self.next.get();
        self.next.set(at + 4096);
        self.frames.borrow_mut().insert(at, Box::new([0; 512]));
        at
    }

    pub fn capability(&self) -> u64 {
        let o = &self.options;
        // 256 domains, 39 bits (and 48), drains, fault records, MGAW 48.
        let widths = if o.four_levels { 4 } else { 2 };
        2 | u64::from(o.buffered) << 4
            | u64::from(o.caching) << 7
            | widths << 8
            | 47 << 16
            | (FAULT_OFFSET as u64 / 16) << 24
            | u64::from(o.page_selective) << 39
            | (o.records as u64 - 1) << 40
            | 9 << 48
            | 3 << 54
    }

    pub fn extended(&self) -> u64 {
        let o = &self.options;
        u64::from(o.queued) << 1 | u64::from(o.interrupts) << 3 | (IOTLB_OFFSET as u64 / 16) << 8
    }

    fn word(&self, frame: u64, index: usize) -> u64 {
        self.frames.borrow().get(&frame).map_or(0, |f| f[index])
    }

    fn log(&self, event: Event) {
        self.events.borrow_mut().push(event);
    }

    /// What was asked since the last call.
    pub fn take_events(&self) -> Vec<Event> {
        std::mem::take(&mut self.events.borrow_mut())
    }

    fn flush_writes(&self) {
        let mut frames = self.frames.borrow_mut();
        for (frame, index, value) in self.pending.borrow_mut().drain(..) {
            frames.entry(frame).or_insert_with(|| Box::new([0; 512]))[index] = value;
        }
    }

    fn record(&self, source: u16, reason: u8, address: u64, read: bool) {
        let mut records = self.records.borrow_mut();
        match records.iter_mut().find(|r| r[1] >> 63 == 0) {
            Some(record) => {
                *record = [
                    address & !0xfff,
                    1 << 63 | u64::from(read) << 62 | u64::from(reason) << 32 | u64::from(source),
                ];
                self.fault_status.set(self.fault_status.get() | fault_status::PENDING);
            }
            None => self.fault_status.set(self.fault_status.get() | fault_status::OVERFLOW),
        }
        if self.fault_control.get() >> 31 == 0 {
            self.interrupts.set(self.interrupts.get() + 1);
        }
    }

    fn context(&self, source: u16) -> Context {
        if let Some(&cached) = self.contexts.borrow().get(&source) {
            return cached;
        }
        let absent = |quiet| Context {
            present: false,
            quiet,
            domain: 0,
            tables: 0,
            levels: 0,
        };
        let root = self.root_live.get();
        let low = self.word(root, usize::from(source >> 8) * 2);
        let context = if low & 1 == 0 {
            absent(false)
        } else {
            let table = low & !0xfff;
            let at = usize::from(source & 0xff) * 2;
            let (low, high) = (self.word(table, at), self.word(table, at + 1));
            if low & 1 == 0 || low >> 2 & 3 != 0 {
                absent(low & 2 != 0)
            } else {
                Context {
                    present: true,
                    quiet: low & 2 != 0,
                    domain: (high >> 8) as u16,
                    tables: low & !0xfff,
                    levels: (high & 7) as u32 + 2,
                }
            }
        };
        if context.present || self.options.caching {
            self.contexts.borrow_mut().insert(source, context);
        }
        context
    }

    /// A device with source ID `source` asks to read or write the page at
    /// `address`: the physical address it reaches, or the fault reason.
    pub fn translate(&self, source: u16, address: u64, write: bool) -> Result<u64, u8> {
        if self.status.get() & global::TRANSLATION == 0 {
            return Ok(address);
        }
        let context = self.context(source);
        let fail = |reason: u8| {
            if !context.quiet {
                self.record(source, reason, address, !write);
            }
            Err(reason)
        };
        if !context.present {
            return fail(2);
        }
        if address >> (12 + 9 * context.levels) != 0 {
            return fail(4);
        }
        let page = address >> 12;
        let cached = self.translations.borrow().get(&(context.domain, page)).copied();
        let found = match cached {
            Some(found) => found,
            None => {
                let mut table = context.tables;
                let mut found = None;
                for level in (0..context.levels).rev() {
                    let entry = self.word(table, (address >> (12 + 9 * level)) as usize & 0x1ff);
                    if entry & 3 == 0 {
                        break;
                    }
                    if level == 0 {
                        found = Some((entry & 0x000f_ffff_ffff_f000, entry & 2 != 0));
                    }
                    table = entry & 0x000f_ffff_ffff_f000;
                }
                if found.is_some() || self.options.caching {
                    self.translations.borrow_mut().insert((context.domain, page), found);
                }
                found
            }
        };
        match found {
            None => fail(if write { 5 } else { 6 }),
            Some((_, false)) if write => fail(5),
            Some((frame, _)) => Ok(frame | address & 0xfff),
        }
    }

    /// A device writes `value` to the first word of the page at `address`.
    pub fn device_write(&self, source: u16, address: u64, value: u64) -> Result<(), u8> {
        let frame = self.translate(source, address, true)?;
        self.frames.borrow_mut().entry(frame & !0xfff).or_insert_with(|| Box::new([0; 512]))[0] = value;
        Ok(())
    }

    pub fn device_read(&self, source: u16, address: u64) -> Result<u64, u8> {
        let frame = self.translate(source, address, false)?;
        Ok(self.word(frame & !0xfff, 0))
    }

    /// A device with source ID `source` raises interrupt `index` in the
    /// remappable format: the vector and destination delivered, if any.
    pub fn interrupt(&self, source: u16, index: usize) -> Option<(u8, u32)> {
        if self.status.get() & global::INTERRUPTS == 0 {
            return None;
        }
        let cached = self.entries.borrow().get(&index).copied();
        let [low, high] = cached.unwrap_or_else(|| {
            let table = self.table_live.get() & !0xfff;
            let entry = [self.word(table, 2 * index), self.word(table, 2 * index + 1)];
            if entry[0] & 1 != 0 || self.options.caching {
                self.entries.borrow_mut().insert(index, entry);
            }
            entry
        });
        if low & 1 == 0 {
            return None;
        }
        if high >> 18 & 3 == 1 && high as u16 != source {
            return None;
        }
        let wide = self.table_live.get() >> 11 & 1 != 0;
        let destination = (low >> 32) as u32;
        Some(((low >> 16) as u8, if wide { destination } else { destination >> 8 & 0xff }))
    }

    /// A device raises an interrupt in the compatibility format: whether it
    /// is delivered.
    pub fn old_interrupt(&self) -> bool {
        self.status.get() & global::INTERRUPTS == 0 || self.status.get() & global::COMPATIBILITY != 0
    }

    fn invalidate(&self, granularity: u64, domain: u16, address: u64, drain: bool) {
        self.flush_writes();
        let order = (address & 0x3f) as u32;
        let base = address >> 12 & !((1 << order) - 1);
        self.log(Event::Invalidation(granularity, domain, address & !0xfff, order, drain));
        self.translations.borrow_mut().retain(|&(d, page), _| match granularity {
            1 => false,
            2 => d != domain,
            _ => d != domain || !(base..base + (1 << order)).contains(&page),
        });
    }

    fn run_queue(&self, tail: u64) {
        let queue = self.queue.get() & !0xfff;
        while self.head.get() != tail {
            let at = (self.head.get() >> 4) as usize;
            let (low, high) = (self.word(queue, 2 * at), self.word(queue, 2 * at + 1));
            match low & 0xf {
                1 => {
                    self.flush_writes();
                    self.log(Event::ContextInvalidation);
                    self.contexts.borrow_mut().clear();
                }
                2 => self.invalidate(low >> 4 & 3, (low >> 16) as u16, high, low >> 6 & 3 == 3),
                4 => {
                    self.flush_writes();
                    self.log(Event::InterruptInvalidation);
                    if low >> 4 & 1 == 0 {
                        self.entries.borrow_mut().clear();
                    } else {
                        self.entries.borrow_mut().remove(&((low >> 32) as usize & 0xffff));
                    }
                }
                5 => {
                    self.log(Event::Wait);
                    if low >> 5 & 1 != 0 {
                        let mut frames = self.frames.borrow_mut();
                        let frame = frames.entry(high & !0xfff).or_insert_with(|| Box::new([0; 512]));
                        frame[(high & 0xfff) as usize / 8] = low >> 32;
                    }
                }
                _ => {
                    self.fault_status.set(self.fault_status.get() | 1 << 4);
                    return;
                }
            }
            self.head.set((self.head.get() + 16) % 4096);
        }
    }
}

impl Registers for Model {
    fn read32(&self, offset: usize) -> u32 {
        match offset {
            0x00 => 0x10,
            0x1c => self.status.get(),
            0x34 => self.fault_status.get(),
            0x38 => self.fault_control.get(),
            0x64 => 0,
            _ => 0,
        }
    }

    fn write32(&self, offset: usize, value: u32) {
        match offset {
            0x18 => {
                if self.stuck.get() {
                    return;
                }
                let mut status = self.status.get() & !global::STATE | value & global::STATE;
                if value & global::SET_ROOT != 0 {
                    self.root_live.set(self.root.get() & !0xfff);
                    self.log(Event::RootSet(self.root_live.get()));
                    status |= global::SET_ROOT;
                }
                if value & global::SET_INTERRUPT_TABLE != 0 {
                    self.table_live.set(self.table.get());
                    status |= global::SET_INTERRUPT_TABLE;
                }
                if value & global::FLUSH_WRITES != 0 {
                    self.flush_writes();
                    self.log(Event::WriteFlush);
                }
                let changed = status ^ self.status.get();
                if changed & global::TRANSLATION != 0 {
                    self.log(Event::Translation(status & global::TRANSLATION != 0));
                }
                if changed & global::INTERRUPTS != 0 {
                    self.log(Event::Remapping(status & global::INTERRUPTS != 0));
                }
                if changed & global::QUEUE != 0 {
                    self.head.set(0);
                }
                self.status.set(status);
            }
            0x34 => self.fault_status.set(self.fault_status.get() & !(value & 0x71)),
            0x38 => self.fault_control.set(value & 1 << 31),
            _ => {}
        }
    }

    fn read64(&self, offset: usize) -> u64 {
        match offset {
            0x08 => self.capability(),
            0x10 => self.extended(),
            0x28 => self.context_command.get(),
            0x80 => self.head.get(),
            o if o == IOTLB_OFFSET + 8 => self.iotlb.get(),
            o if (FAULT_OFFSET..FAULT_OFFSET + 16 * self.options.records).contains(&o) => {
                self.records.borrow()[(o - FAULT_OFFSET) / 16][(o - FAULT_OFFSET) / 8 % 2]
            }
            _ => 0,
        }
    }

    fn write64(&self, offset: usize, value: u64) {
        match offset {
            0x20 => self.root.set(value),
            0x28 => {
                if value >> 63 != 0 && !self.stuck.get() {
                    self.flush_writes();
                    self.log(Event::ContextInvalidation);
                    self.contexts.borrow_mut().clear();
                    self.context_command.set(value & !(1 << 63));
                } else {
                    self.context_command.set(value);
                }
            }
            0x88 => {
                if self.stuck.get() {
                    return;
                }
                self.flush_writes();
                let error = self.queue_error.take();
                if error != 0 {
                    self.fault_status.set(self.fault_status.get() | error);
                    return;
                }
                self.run_queue(value);
            }
            0x90 => self.queue.set(value),
            0xb8 => self.table.set(value),
            o if o == IOTLB_OFFSET => self.iva.set(value),
            o if o == IOTLB_OFFSET + 8 => {
                if value >> 63 != 0 && !self.stuck.get() {
                    self.invalidate(value >> 60 & 3, (value >> 32) as u16, self.iva.get(), value >> 48 & 3 == 3);
                    self.iotlb.set(value & !(1 << 63));
                } else {
                    self.iotlb.set(value);
                }
            }
            o if (FAULT_OFFSET..FAULT_OFFSET + 16 * self.options.records).contains(&o) => {
                if (o - FAULT_OFFSET) / 8 % 2 == 1 && value >> 63 != 0 {
                    self.records.borrow_mut()[(o - FAULT_OFFSET) / 16] = [0; 2];
                    if self.records.borrow().iter().all(|r| r[1] >> 63 == 0) {
                        self.fault_status.set(self.fault_status.get() & !fault_status::PENDING);
                    }
                }
            }
            _ => {}
        }
    }
}

impl Memory for Model {
    fn read(&self, frame: u64, index: usize) -> u64 {
        // The processor sees its own writes at once.
        let pending = self.pending.borrow();
        match pending.iter().rev().find(|&&(f, i, _)| (f, i) == (frame, index)) {
            Some(&(_, _, value)) => value,
            None => self.word(frame, index),
        }
    }

    fn write(&self, frame: u64, index: usize, value: u64) {
        if self.options.buffered {
            self.pending.borrow_mut().push((frame, index, value));
        } else {
            self.frames.borrow_mut().entry(frame).or_insert_with(|| Box::new([0; 512]))[index] = value;
        }
    }
}
