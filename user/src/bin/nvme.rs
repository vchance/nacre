//! One NVMe function (`docs/design-nvme.md`): scan, claim, bring up, serve the
//! first active namespace with the block protocol. The logic, and the command
//! gate every command goes through, are `nacre-nvme`; this program supplies
//! the registers, the queue memory and the waiting.
//!
//! The default build cannot write: `nacre-nvme` then has no Write command and
//! the kernel range of the disk is made read-only. The `nvme-write` build
//! writes only inside the window its gate names.
#![no_std]
#![no_main]

use nacre_blk::{Info, Mark, ID_BYTES};
use nacre_nvme::{disable, gate, Controller, Error, Hw, PAGE, QUEUE_PAGES};
use user::blockserve::{serve, Buffers, Device, Outcome};
use user::{
    allocate, clock, create_notification, device_memory, dma_attach, dma_create, dma_map,
    interrupt_ack, interrupt_bind, map, message, pci_claim, pci_info, println, range_create,
    range_info, slots, wait_until, BUDGET,
};

user::program!(main);

/// The device control, the slot root lends.
const CONTROL: u64 = 0;
/// The endpoint a client calls. Root lends it.
const CLIENTS: u64 = 1;
/// BAR0, at most 64 MiB.
const BAR_AT: usize = 0x4000_5000_0000;
const BAR_MOST: usize = 64 << 20;
/// The queue memory, in this program and in the device's DMA space.
const QUEUE_AT: usize = 0x4000_5800_0000;
const QUEUE_IOVA: u64 = 0x1000_0000;
/// The client's buffer.
const CLIENT_AT: usize = 0x4000_c000_0000;
const CLIENT_IOVA: u64 = 0x2000_0000;
/// Base class 01, subclass 08, interface 02: NVM Express.
const CLASS: u32 = 0x01_0802;

fn main(_argument: usize) {
    // The mark bits copied below are `abi::dma::quality`.
    const _: () = assert!(abi::dma::quality::CONFINED == 1);
    slots::reserve(CONTROL);
    slots::reserve(CLIENTS);
    match run() {
        Ok(()) => println!("nvme: stopped"),
        Err(what) => println!("nvme: {what}"),
    }
}

/// The registers and the queue memory, mapped.
struct Machine {
    registers: usize,
    /// How much of BAR0 is mapped.
    length: usize,
    /// The device's message and the notification it signals.
    interrupt: Option<(u64, u64)>,
    /// Never signalled: waiting on it is a sleep.
    never: u64,
}

impl Machine {
    fn register(&self, offset: usize) -> *mut u32 {
        assert!(offset % 4 == 0 && offset + 4 <= self.length);
        (self.registers + offset) as *mut u32
    }

    fn queue(at: usize, length: usize) -> *mut u8 {
        assert!(at.checked_add(length).is_some_and(|end| end <= QUEUE_PAGES * PAGE));
        (QUEUE_AT + at) as *mut u8
    }
}

impl Hw for Machine {
    fn read32(&mut self, offset: usize) -> u32 {
        // SAFETY: inside BAR0, which is mapped uncached, and 4-byte aligned.
        unsafe { self.register(offset).read_volatile() }
    }

    fn write32(&mut self, offset: usize, value: u32) {
        // SAFETY: as in `read32`.
        unsafe { self.register(offset).write_volatile(value) }
    }

    fn load(&mut self, at: usize, out: &mut [u8]) {
        let from = Self::queue(at, out.len());
        for (i, byte) in out.iter_mut().enumerate() {
            // SAFETY: inside the queue memory, mapped for as long as the
            // program runs. The device writes it, hence volatile.
            *byte = unsafe { from.add(i).read_volatile() };
        }
    }

    fn store(&mut self, at: usize, bytes: &[u8]) {
        let to = Self::queue(at, bytes.len());
        for (i, byte) in bytes.iter().enumerate() {
            // SAFETY: as in `load`.
            unsafe { to.add(i).write_volatile(*byte) };
        }
    }

    fn now(&mut self) -> u64 {
        clock()
    }

    fn idle(&mut self, deadline: u64, turn: u32) {
        // Never a fixed short period: a slow machine woken that often does
        // nothing else. With an interrupt the clock is only a safeguard.
        let (first, longest) = match self.interrupt {
            Some(_) => (5_000_000u64, 200_000_000),
            None => (20_000, 20_000_000),
        };
        let pause = (first << turn.min(16)).min(longest);
        let until = deadline.min(clock().saturating_add(pause));
        match self.interrupt {
            Some((interrupt, note)) => {
                if wait_until(note, 0, until).is_ok() {
                    let _ = interrupt_ack(interrupt);
                }
            }
            None => {
                let _ = wait_until(self.never, u64::MAX, until);
            }
        }
    }
}

/// The first NVMe function, its index and mark.
fn find() -> Result<(usize, u32, u64), &'static str> {
    let mut index = 0;
    loop {
        let Some(function) = pci_info(CONTROL, index, 0).map_err(|_| "no device control")? else {
            return Err("no NVMe function");
        };
        if function.class == CLASS {
            return Ok((index, function.address, function.quality));
        }
        index += 1;
    }
}

fn run() -> Result<(), &'static str> {
    let (index, address, quality) = find()?;
    if quality & abi::dma::quality::TRUSTED != 0 || quality & abi::dma::quality::CONFINED == 0 {
        return Err("the function was refused before it was claimed: it would not be confined");
    }
    let (function, claimed) = pci_claim(CONTROL, address).map_err(|_| "the function could not be claimed")?;
    if claimed & abi::dma::quality::CONFINED == 0 || claimed & abi::dma::quality::TRUSTED != 0 {
        return Err("the mark changed at the claim");
    }
    let mark = if claimed & abi::dma::quality::WEAKER != 0 { Mark::Weaker } else { Mark::Confined };

    let (base, pages) = pci_info(CONTROL, index, 0)
        .map_err(|_| "no device control")?
        .ok_or("the function is gone")?
        .bar;
    let length = pages.checked_mul(PAGE).filter(|&n| n != 0 && n <= BAR_MOST).ok_or("BAR0 was not measured or is too large")?;
    let bar = device_memory(CONTROL, base, pages).map_err(|_| "BAR0 could not be taken")?;
    map(bar, BAR_AT).map_err(|_| "BAR0 could not be mapped")?;
    // A doorbell stride that put a register past the BAR would fail the
    // assertion in `register`, which ends the program, having written nothing
    // there.
    let never = create_notification(BUDGET).map_err(|_| "no notification")?;
    let mut machine = Machine { registers: BAR_AT, length, interrupt: None, never };

    // Before the device can master the bus: whatever queues firmware left are
    // at addresses this program is about to give a meaning.
    let cold = disable(&mut machine).map_err(describe)?;

    let memory = allocate(QUEUE_PAGES).map_err(|_| "no memory for the queues")?;
    map(memory, QUEUE_AT).map_err(|_| "the queues could not be mapped")?;
    let space = dma_create(BUDGET).map_err(|_| "no DMA space")?;
    dma_attach(space, function).map_err(|_| "the DMA space could not be attached")?;
    dma_map(space, memory, QUEUE_IOVA, true).map_err(|_| "the queues could not be mapped for the device")?;

    if let Ok(interrupt) = message(function)
        && let Ok(note) = create_notification(BUDGET)
        && interrupt_bind(interrupt, note, 1).is_ok()
    {
        machine.interrupt = Some((interrupt, note));
        println!("nvme: the completion interrupt is the device's message");
    }

    let window = gate::compiled();
    let (controller, namespace) = Controller::start(machine, cold, QUEUE_IOVA, window).map_err(describe)?;
    let drive = namespace.drive;
    let writable = window.is_some_and(|window| window.matches(&drive));
    println!(
        "nvme: serial {}, model {}, namespace {}: {} blocks of {} bytes, largest transfer {} KiB, volatile cache {}",
        text(&drive.serial),
        text(&namespace.controller.model),
        drive.nsid,
        drive.blocks,
        drive.block_bytes,
        namespace.max_transfer / 1024,
        if namespace.controller.volatile_cache { "yes" } else { "no" },
    );
    match window {
        None => println!("nvme: READ-ONLY: this build has no write gate"),
        Some(window) => {
            println!(
                "nvme: write gate: serial {}, namespace {}, {} blocks of {} bytes from LBA {}",
                text(&window.serial),
                window.nsid,
                window.count,
                window.block_bytes,
                window.first,
            );
            if !writable {
                println!("nvme: the gate does not name this drive: READ-ONLY");
            }
        }
    }

    let mut identity = [0u8; ID_BYTES];
    identity.copy_from_slice(&drive.serial);
    let info = Info {
        logical: drive.block_bytes,
        physical: drive.block_bytes,
        blocks: drive.blocks,
        max_transfer: namespace.max_transfer,
        depth: 1,
        volatile_cache: namespace.controller.volatile_cache,
        flush: true,
        fua: false,
        read_only: !writable,
        writes_refused: !writable,
        mark,
        identity,
    };
    // Read-only as a capability too, where nothing may be written: no range
    // derived from this one can take writes (`RANGE_DERIVE` does not widen).
    let root = range_create(BUDGET, 0, info.blocks, u64::from(writable))
        .map_err(|_| "the disk's range could not be named")?;
    let origin = range_info(root).map_err(|_| "the disk's range could not be read")?.origin;
    println!("nvme: serving");
    let mut disk = Disk { controller, block: u64::from(drive.block_bytes) };
    let buffers = Buffers { space, at: CLIENT_AT, iova: CLIENT_IOVA };
    serve(&mut disk, CLIENTS, buffers, info, root, origin)
}

struct Disk {
    controller: Controller<Machine>,
    block: u64,
}

fn outcome(result: Result<(), Error>) -> Outcome {
    match result {
        Ok(()) => Outcome::Ok,
        Err(Error::Refused) => Outcome::ReadOnly,
        Err(Error::Invalid) => Outcome::Invalid,
        // Status code type 2: media and data integrity.
        Err(Error::Status(status)) if status >> 8 & 7 == 2 => Outcome::Medium,
        Err(Error::Status(_)) => Outcome::Invalid,
        Err(why) => {
            println!("nvme: retired: {}", describe(why));
            Outcome::Dead
        }
    }
}

impl Device for Disk {
    fn read(&mut self, block: u64, bytes: u32) -> Outcome {
        debug_assert!(u64::from(bytes) % self.block == 0);
        outcome(self.controller.read(block, u64::from(bytes), CLIENT_IOVA))
    }

    #[cfg(feature = "nvme-write")]
    fn write(&mut self, block: u64, bytes: u32) -> Outcome {
        outcome(self.controller.write(block, u64::from(bytes), CLIENT_IOVA))
    }

    #[cfg(not(feature = "nvme-write"))]
    fn write(&mut self, _block: u64, _bytes: u32) -> Outcome {
        Outcome::ReadOnly
    }

    fn flush(&mut self) -> Outcome {
        outcome(self.controller.flush())
    }
}

fn describe(why: Error) -> &'static str {
    match why {
        Error::Unusable(what) => what,
        Error::Timeout => "the controller did not answer in time",
        Error::Fatal => "the controller reports a fatal status",
        Error::Refused => "the command gate refused a command of the driver's own",
        Error::Status(_) => "the controller failed a command",
        Error::Invalid => "a request does not fit",
        Error::Gone => "it is retired",
    }
}

/// A space-padded ASCII field of Identify.
fn text(bytes: &[u8]) -> &str {
    let text = core::str::from_utf8(bytes).unwrap_or("?");
    if text.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        text.trim()
    } else {
        "?"
    }
}
