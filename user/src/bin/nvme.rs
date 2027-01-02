//! One NVMe function (`docs/design-nvme.md`): scan, claim, bring up, serve the
//! first active namespace with the block protocol. The logic, and the command
//! gate every command goes through, are `nacre-nvme`; this program supplies
//! the registers, the queue memory and the waiting.
//!
//! The default build cannot write: `nacre-nvme` then has no Write command and
//! the kernel range of the disk is made read-only. The `nvme-write` build
//! writes only inside the window its gate names, and only after it has read the
//! drive's partition tables and found the window to be the one Nacre partition
//! (`nacre_nvme::guard`); otherwise it withdraws its gate and serves read-only.
//! Its kernel range of the disk is read-only too: writable ranges come from a
//! second root that covers the window alone. The `nvme-zero` build is another
//! stick, which zeroes the window once, after a person typed a line, makes an
//! empty volume in it and serves nothing.
#![no_std]
#![no_main]

use user::mapping::Spot;
use nacre_blk::{Info, Mark, ID_BYTES};
#[cfg(feature = "nvme-write")]
use nacre_nvme::gate::Drive;
use nacre_nvme::gate::Gate;
use core::sync::atomic::{AtomicU64, Ordering};
use nacre_nvme::report::{self, Budget, Capabilities, Sha256, Version};
use nacre_nvme::{disable, gate, Controller, Error, Extent, Hw, Namespace, Verdict, PAGE, QUEUE_PAGES};
use user::blockserve::{serve, Batch, Buffers, Device, Outcome, Part, Root, Roots};
use user::{
    allocate, clock, create_notification, device_memory, dma_attach, dma_create, dma_info, dma_map,
    dma_unmap, interrupt_ack, interrupt_bind, map, message, pci_claim, pci_info, println,
    range_create, range_info, slots, wait_until, BUDGET,
};

user::program!(main);

#[cfg(feature = "nvme-zero")]
#[path = "nvme/clear.rs"]
mod clear;

/// The device control, the slot root lends.
const CONTROL: u64 = 0;
/// The endpoint a client calls. Root lends it.
const CLIENTS: u64 = 1;
/// The function, when the supervisor claimed it and keeps it across a restart
/// of this driver (`nacre_blk::driver::FUNCTION_GIVEN`, `docs/restart-r5.md`).
const FUNCTION: u64 = 2;
/// Signalled once the driver serves, when the supervisor gave a signal.
const SERVING: u64 = 3;
/// The signal that says a traced request is in flight (`blockserve::set_inflight`).
const INFLIGHT: u64 = 4;
/// The notification that arms a `driver-stuck=N` end (given to the first instance only).
const STUCK_ARM: u64 = 5;
/// The console and the generator, which the clearing stick's root lends.
#[cfg(feature = "nvme-zero")]
const CONSOLE: u64 = user::link::CLEAR_CONSOLE;
#[cfg(feature = "nvme-zero")]
const ENTROPY: u64 = user::link::CLEAR_ENTROPY;
/// BAR0, at most 64 MiB.
const BAR_AT: Spot = user::spot!(0x5000_0000, BAR_MOST);
const BAR_MOST: usize = 64 << 20;
/// The queue memory, in this program and in the device's DMA space.
const QUEUE_AT: Spot = user::spot!(0x5800_0000, 16 << 20);
const QUEUE_IOVA: u64 = 0x1000_0000;
/// The client's buffer.
const CLIENT_AT: Spot = user::spot!(0xc000_0000, 128 << 20);
const CLIENT_IOVA: u64 = 0x2000_0000;
/// Base class 01, subclass 08, interface 02: NVM Express.
const CLASS: u32 = 0x01_0802;

/// The argument of the read-only report stick (`docs/laptop-measurements.md`):
/// not a server, only the report.
const REPORT: usize = 2;
/// The argument of the zeroing stick (`docs/design-nvme.md` section 15): not a
/// server either. Only the `nvme-zero` build acts on it.
#[cfg(feature = "nvme-zero")]
const ZERO: usize = 3;
/// Memory the driver reads the partition table and labels into before it
/// serves: in this program and in the device's DMA space, never the client's.
const SCRATCH_AT: Spot = user::spot!(0xc800_0000, 128 << 20);
const SCRATCH_IOVA: u64 = 0x3000_0000;
const SCRATCH_PAGES: usize = 12;
/// The zeroing stick's buffer of zeros.
#[cfg(feature = "nvme-zero")]
const ZEROS_AT: Spot = user::spot!(0xd000_0000, ZEROS_PAGES * PAGE);
#[cfg(feature = "nvme-zero")]
const ZEROS_IOVA: u64 = 0x4000_0000;
#[cfg(feature = "nvme-zero")]
const ZEROS_PAGES: usize = 128;

fn main(argument: usize) {
    // The mark bits copied below are `abi::dma::quality`.
    const _: () = assert!(abi::dma::quality::CONFINED == 1);
    slots::reserve(CONTROL);
    slots::reserve(CLIENTS);
    let asked = nacre_blk::driver::parse(argument as u64);
    if asked.function_given {
        slots::reserve(FUNCTION);
        slots::reserve(SERVING);
        if asked.trace {
            slots::reserve(INFLIGHT);
            user::blockserve::set_inflight(INFLIGHT);
        }
    }
    if asked.mode == REPORT as u64 {
        read_only_report();
        return;
    }
    #[cfg(feature = "nvme-zero")]
    if asked.mode == ZERO as u64 {
        slots::reserve(CONSOLE);
        slots::reserve(ENTROPY);
        zero_run();
        return;
    }
    user::blockserve::set_trace(asked.trace);
    user::blockserve::set_stuck_at(nacre_blk::driver::stuck_at(argument as u64));
    if nacre_blk::driver::stuck_at(argument as u64) != 0 && asked.function_given {
        // The supervisor gave a notification that arms the count (`driver-stuck=N`).
        slots::reserve(STUCK_ARM);
        user::blockserve::set_stuck_arm(STUCK_ARM);
    }
    if asked.instance != 0 {
        println!("nvme: instance {}", asked.instance);
    }
    let result = if asked.mode == nacre_blk::driver::SHUTDOWN_ONLY { shutdown_only(asked) } else { run(asked) };
    match result {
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

/// Looks for a completion again at once, `SPINS` times, before sleeping: the
/// depth probe only. Each look reads a register, about a microsecond.
static SPIN: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
const SPINS: u32 = 10_000;

impl Machine {
    fn register(&self, offset: usize) -> *mut u32 {
        assert!(offset % 4 == 0 && offset + 4 <= self.length);
        (self.registers + offset) as *mut u32
    }

    fn queue(at: usize, length: usize) -> *mut u8 {
        assert!(at.checked_add(length).is_some_and(|end| end <= QUEUE_PAGES * PAGE));
        (QUEUE_AT.here() + at) as *mut u8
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
        let turn = if SPIN.load(Ordering::Relaxed) {
            if turn < SPINS {
                core::hint::spin_loop();
                return;
            }
            turn - SPINS
        } else {
            turn
        };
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

/// A controller brought up, the drive named, nothing served yet.
struct Up {
    controller: Controller<Machine>,
    namespace: Namespace,
    space: u64,
    mark: Mark,
    window: Option<Gate>,
}

/// Find, claim, bring up. From here the drive is the one the build names, if
/// it names one: any other stopped the driver before a queue was made.
fn bring_up(given: bool) -> Result<Up, &'static str> {
    let (index, address, quality) = find()?;
    if quality & abi::dma::quality::TRUSTED != 0 || quality & abi::dma::quality::CONFINED == 0 {
        return Err("the function was refused before it was claimed: it would not be confined");
    }
    // A function the supervisor claimed is not claimed again: this program's
    // end must not spend it. Its mark is what `DMA_INFO` says of it.
    let (function, claimed) = if given {
        let (mark, _, _) = dma_info(FUNCTION).map_err(|_| "the driver was not given a function")?;
        // It must be the function this driver chose (`find`): held by someone,
        // and with the mark that `find` saw.
        let bits = abi::dma::quality::CONFINED | abi::dma::quality::WEAKER | abi::dma::quality::TRUSTED;
        if quality & abi::dma::quality::CLAIMED == 0 || (quality ^ mark) & bits != 0 {
            return Err("the function given is not the one this driver chose");
        }
        (FUNCTION, mark)
    } else {
        pci_claim(CONTROL, address).map_err(|_| "the function could not be claimed")?
    };
    if claimed & abi::dma::quality::CONFINED == 0 || claimed & abi::dma::quality::TRUSTED != 0 {
        return Err("the mark changed at the claim");
    }
    let weaker = claimed & abi::dma::quality::WEAKER != 0;
    let mark = if weaker { Mark::Weaker } else { Mark::Confined };
    if weaker {
        println!("nvme: DMA mark WEAKER: confined by the IOMMU, but its interrupts are not remapped");
    } else {
        println!("nvme: DMA mark: confined, interrupts remapped");
    }

    let (base, pages) = pci_info(CONTROL, index, 0)
        .map_err(|_| "no device control")?
        .ok_or("the function is gone")?
        .bar;
    let length = pages.checked_mul(PAGE).filter(|&n| n != 0 && n <= BAR_MOST).ok_or("BAR0 was not measured or is too large")?;
    let bar = device_memory(CONTROL, base, pages).map_err(|_| "BAR0 could not be taken")?;
    map(bar, BAR_AT.at(length)).map_err(|_| "BAR0 could not be mapped")?;
    // A doorbell stride that put a register past the BAR would fail the
    // assertion in `register`, which ends the program, having written nothing
    // there.
    let never = create_notification(BUDGET).map_err(|_| "no notification")?;
    let mut machine = Machine { registers: BAR_AT.here(), length, interrupt: None, never };

    // Before the device can master the bus: whatever queues firmware left are
    // at addresses this program is about to give a meaning.
    let cold = disable(&mut machine).map_err(describe)?;

    let memory = allocate(QUEUE_PAGES).map_err(|_| "no memory for the queues")?;
    map(memory, QUEUE_AT.at(QUEUE_PAGES * PAGE)).map_err(|_| "the queues could not be mapped")?;
    let space = dma_create(BUDGET).map_err(|_| "no DMA space")?;
    dma_attach(space, function).map_err(|_| "the DMA space could not be attached")?;
    SPACE.store(space + 1, Ordering::Relaxed);
    dma_map(space, memory, QUEUE_IOVA, true).map_err(|_| "the queues could not be mapped for the device")?;

    if let Ok(interrupt) = message(function)
        && let Ok(note) = create_notification(BUDGET)
        && interrupt_bind(interrupt, note, 1).is_ok()
    {
        machine.interrupt = Some((interrupt, note));
        println!("nvme: the completion interrupt is the device's message");
    }

    let window = gate::compiled();
    let (controller, namespace) = Controller::start_pinned(machine, cold, QUEUE_IOVA, window, gate::expected_serial()).map_err(describe)?;
    Ok(Up { controller, namespace, space, mark, window })
}

fn identity_line(namespace: &Namespace) {
    let drive = &namespace.drive;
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
}

/// The start after the supervisor gave up on the driver: bring the controller
/// up (the serial pin and the window checks run as in any start), flush, shut
/// the drive down so that power may be removed, and end. It serves nobody and
/// writes nothing (`docs/design-restart.md` decision 6).
fn shutdown_only(asked: nacre_blk::driver::Parsed) -> Result<(), &'static str> {
    let mut up = bring_up(asked.function_given)?;
    // An argument lowers authority in every mode (this one writes nothing, but
    // the gate stays withdrawn for the boot all the same).
    #[cfg(feature = "nvme-write")]
    if asked.read_only && up.controller.has_gate() {
        up.controller.withdraw_gate();
        println!("nvme: WRITE GATE WITHDRAWN: an earlier instance withdrew it, and it stays withdrawn for this boot");
    }
    identity_line(&up.namespace);
    match up.controller.shutdown() {
        Ok(()) => {
            println!("nvme: shutdown-only start: flushed, and the drive reports shutdown complete; of writes before this start it knows nothing");
            Ok(())
        }
        Err(why) => {
            println!("nvme: shutdown-only start: the drive did not report a clean shutdown: {}", describe(why));
            Err("the drive was not shut down")
        }
    }
}

fn run(asked: nacre_blk::driver::Parsed) -> Result<(), &'static str> {
    let Up { mut controller, namespace, space, mark, window } = bring_up(asked.function_given)?;
    let drive = namespace.drive;
    println!("nvme: {BUILD}");
    println!("nvme: {}", gate::COMPILED_TEXT.as_str());
    identity_line(&namespace);
    // Before the driver lets itself write: the drive's own partition table
    // must say the window is the one Nacre partition. If it does not, there is
    // no write gate from here on.
    #[cfg(feature = "nvme-write")]
    if let Some(window) = window {
        match table_check(&mut controller, space, &window, &drive) {
            Ok(()) => println!("nvme: partition table: both GPTs agree, and the one Nacre partition is the window"),
            Err(why) => {
                controller.withdraw_gate();
                println!("nvme: WRITE GATE WITHDRAWN: {why}");
            }
        }
    }
    // Sticky for the boot: an instance that withdrew its gate leaves the
    // supervisor told, and every later instance is started read-only even if
    // the table now agrees. An argument lowers authority and never raises it.
    #[cfg(feature = "nvme-write")]
    if asked.read_only && controller.has_gate() {
        controller.withdraw_gate();
        println!("nvme: WRITE GATE WITHDRAWN: an earlier instance withdrew it, and it stays withdrawn for this boot");
    }
    let writable = controller.has_gate();
    match window {
        None => println!("nvme: READ-ONLY: this build has no write gate"),
        Some(window) if writable => {
            println!(
                "nvme: write gate: serial {}, namespace {}, {} blocks of {} bytes from LBA {}",
                text(&window.serial),
                window.nsid,
                window.count,
                window.block_bytes,
                window.first,
            );
        }
        Some(_) => println!("nvme: READ-ONLY: the write gate was withdrawn"),
    }

    let mut identity = [0u8; ID_BYTES];
    identity.copy_from_slice(&drive.serial);
    let info = Info {
        logical: drive.block_bytes,
        physical: drive.block_bytes,
        blocks: drive.blocks,
        max_transfer: namespace.max_transfer,
        depth: controller.depth() as u16,
        volatile_cache: namespace.controller.volatile_cache,
        flush: true,
        fua: false,
        read_only: !writable,
        writes_refused: !writable,
        mark,
        identity,
    };
    // The disk's range is read-only whatever the build: no range derived from
    // it can take writes (`RANGE_DERIVE` does not widen). Where there is a
    // window, a second root covers it alone, and every writable range is
    // derived from that one.
    let whole = range_create(BUDGET, 0, info.blocks, 0).map_err(|_| "the disk's range could not be named")?;
    let origin = range_info(whole).map_err(|_| "the disk's range could not be read")?.origin;
    let mut roots = Roots { read: Root { slot: whole, origin, start: 0, blocks: info.blocks }, write: None };
    if let Some(window) = window.filter(|_| writable) {
        let root = range_create(BUDGET, window.first, window.count, 1).map_err(|_| "the window's range could not be named")?;
        let origin = range_info(root).map_err(|_| "the window's range could not be read")?.origin;
        roots.write = Some(Root { slot: root, origin, start: window.first, blocks: window.count });
    }
    println!("nvme: serving");
    if asked.function_given {
        let _ = user::signal(SERVING);
    }
    let mut disk = Disk { controller, block: u64::from(drive.block_bytes), first: asked.instance == 0 };
    let buffers = Buffers { space, at: CLIENT_AT, iova: CLIENT_IOVA };
    serve(&mut disk, CLIENTS, buffers, info, roots)
}

/// The memory partition tables and labels are read into, mapped for the
/// device. It is given to the device once, and taken back by [`scratch_end`].
fn scratch_begin(space: u64) -> Result<(), &'static str> {
    // Allocated and mapped into this program once; given to the device each time.
    let mut memory = SCRATCH_MEMORY.load(Ordering::Relaxed);
    if memory == 0 {
        memory = allocate(SCRATCH_PAGES).map_err(|_| "no memory to read the partition table into")?;
        map(memory, SCRATCH_AT.at(SCRATCH_PAGES * PAGE)).map_err(|_| "the table's memory could not be mapped")?;
        SCRATCH_MEMORY.store(memory, Ordering::Relaxed);
    }
    dma_map(space, memory, SCRATCH_IOVA, true).map_err(|_| "the table's memory could not be mapped for the device")
}

/// The scratch memory's slot, 0 until it is made (slot 0 is the device control).
static SCRATCH_MEMORY: AtomicU64 = AtomicU64::new(0);

fn scratch_end(space: u64) {
    let _ = dma_unmap(space, SCRATCH_IOVA);
}

/// `length` bytes of the scratch memory from `offset`, as the device left them.
fn scratch(offset: usize, length: usize) -> &'static [u8] {
    assert!(offset.checked_add(length).is_some_and(|end| end <= SCRATCH_PAGES * PAGE));
    core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
    // SAFETY: `SCRATCH_PAGES` pages are mapped at `SCRATCH_AT` for as long as
    // the program runs, and the range is inside them. The read that filled
    // them has completed, and the device is sent nothing that writes them
    // until the next read, after this slice is no longer used.
    unsafe { core::slice::from_raw_parts((SCRATCH_AT.here() + offset) as *const u8, length) }
}

/// Where the second table is read to, in the scratch memory: past the first.
const SCRATCH_HALF: usize = SCRATCH_PAGES / 2 * PAGE;

/// Reads both partition tables and judges the window by them
/// (`nacre_nvme::guard`). Reads only.
#[cfg(feature = "nvme-write")]
fn table_check(controller: &mut Controller<Machine>, space: u64, window: &Gate, drive: &Drive) -> Result<(), &'static str> {
    use nacre_nvme::guard;
    let each = guard::blocks_read(drive.block_bytes).ok_or("the block size is not 512 or 4096")?;
    let back = guard::backup_first(drive.blocks, drive.block_bytes).ok_or("the drive is too small to hold a backup GPT")?;
    let bytes = (each * u64::from(drive.block_bytes)) as usize;
    assert!(bytes <= SCRATCH_HALF);
    scratch_begin(space)?;
    let read = |controller: &mut Controller<Machine>, lba: u64, at: usize| {
        controller
            .read(lba, bytes as u64, SCRATCH_IOVA + at as u64)
            .map_err(|why| why.reason("a partition table could not be read").unwrap_or_else(|| end_stuck()))
    };
    let result = read(controller, 1, 0)
        .and_then(|()| read(controller, back, SCRATCH_HALF))
        .and_then(|()| guard::check(window, drive, scratch(0, bytes), scratch(SCRATCH_HALF, bytes)).map_err(guard::Refusal::why));
    scratch_end(space);
    result
}

/// The zeroing stick's whole run (`docs/design-nvme.md` section 15). Every
/// line starts with `nvz:`. It serves nobody. It reads the partition tables
/// and refuses unless the window is the one Nacre partition; refuses a window
/// that holds a Pearl label (that of format version 3, and of no volume from
/// before it); says what it is about to erase and waits for the line that
/// allows it ([`clear::ask`]), before which nothing is written; zeroes the
/// window through the gate, flushes, reads it back; makes an empty volume in
/// it; and ends with a clean shutdown of the drive.
#[cfg(feature = "nvme-zero")]
fn zero_run() {
    if !clear::speak_to_the_person() {
        println!("nvz: nothing was written: there is no console to ask at");
        println!("nvz: end");
        return;
    }
    println!("nvz: nacre NVMe zeroing stick");
    println!("nvz: {BUILD}");
    println!("nvz: {}", gate::COMPILED_TEXT.as_str());
    let mut up = match bring_up(false) {
        Ok(up) => up,
        Err(why) => {
            println!("nvz: nothing was written: {why}");
            println!("nvz: end");
            return;
        }
    };
    match zero_steps(&mut up) {
        Ok(()) => println!("nvz: complete"),
        Err(why) => println!("nvz: STOPPED: {why}"),
    }
    match up.controller.shutdown() {
        Ok(()) => println!("nvz: the drive reports shutdown complete: safe to power off"),
        Err(why) => println!("nvz: the drive did not report a clean shutdown: {}", describe(why)),
    }
    println!("nvz: end");
}

#[cfg(feature = "nvme-zero")]
fn zero_steps(up: &mut Up) -> Result<(), &'static str> {
    use nacre_nvme::zero::{zero_window, Buffer, Error as ZeroError};

    let window = up.window.ok_or("this build names no window")?;
    let drive = up.namespace.drive;
    identity_line(&up.namespace);
    println!(
        "nvz: window: {} blocks of {} bytes from LBA {} ({} MiB)",
        window.count,
        window.block_bytes,
        window.first,
        (u128::from(window.count) * u128::from(window.block_bytes)) >> 20
    );
    table_check(&mut up.controller, up.space, &window, &drive)
        .inspect_err(|why| println!("nvz: the partition table does not say this is the window: {why}"))?;
    println!("nvz: partition table: both GPTs agree, and the one Nacre partition is the window");

    let memory = allocate(ZEROS_PAGES).map_err(|_| "no memory for the zeros")?;
    map(memory, ZEROS_AT.at(ZEROS_PAGES * PAGE)).map_err(|_| "the zeros could not be mapped")?;
    dma_map(up.space, memory, ZEROS_IOVA, true).map_err(|_| "the zeros could not be mapped for the device")?;

    // A formatted pool is not wiped, and nothing is without the typed line.
    let held = clear::look(&mut clear::Window { controller: &mut up.controller, gate: window })?;
    let pool = clear::identifier()?;
    clear::ask(&window, &up.namespace, held)?;

    struct Zeros;
    impl Buffer for Zeros {
        fn iova(&self) -> u64 {
            ZEROS_IOVA
        }
        fn bytes(&self) -> u64 {
            (ZEROS_PAGES * PAGE) as u64
        }
        fn zero(&mut self, bytes: u64) {
            assert!(bytes <= self.bytes());
            // SAFETY: `ZEROS_PAGES` pages are mapped at `ZEROS_AT` for as long
            // as the program runs, and `bytes` is inside them.
            unsafe { core::ptr::write_bytes(ZEROS_AT.here() as *mut u8, 0, bytes as usize) };
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        }
        fn fill(&mut self, bytes: u64) {
            assert!(bytes <= self.bytes());
            // SAFETY: as in `zero`.
            unsafe { core::ptr::write_bytes(ZEROS_AT.here() as *mut u8, nacre_nvme::zero::PATTERN, bytes as usize) };
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        }
        fn is_zero(&mut self, bytes: u64) -> bool {
            assert!(bytes <= self.bytes());
            core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
            // SAFETY: as in `zero`; the read that filled them has completed.
            let seen = unsafe { core::slice::from_raw_parts(ZEROS_AT.here() as *const u8, bytes as usize) };
            // A page at a time without a way out in the middle, which is what makes this fast.
            seen.chunks(PAGE).all(|page| page.iter().fold(0, |all, &b| all | b) == 0)
        }
    }

    let mut last = 0;
    let max = up.namespace.max_transfer;
    zero_window(&mut up.controller, &window, &mut Zeros, max, &mut |phase, done, total| {
        let tenth = done * 10 / total;
        if tenth != last || done == total {
            last = tenth;
            println!("nvz: {phase} {done} of {total} blocks");
        }
        if done == total {
            last = 0;
        }
    })
    .map_err(|why| match why {
        ZeroError::Drive(Error::Refused) => "the command gate refused a command of the driver's own",
        ZeroError::Drive(why) => why.reason("the drive failed or did not answer a command").unwrap_or_else(|| end_stuck()),
        ZeroError::NotZero(_) => "a block of the window did not read back as zero",
        ZeroError::Chunk => "the transfer size is smaller than a block",
        ZeroError::NoGate => "the build has no gate",
    })?;
    println!("nvz: flushed, and every block of the window read back as zero");
    clear::make_volume(&mut clear::Window { controller: &mut up.controller, gate: window }, pool)
}

struct Disk {
    controller: Controller<Machine>,
    block: u64,
    /// The boot's first driver: a later one knows nothing of writes that failed before it.
    first: bool,
}

/// `changes`: the command was a Write or a Flush ([`Error::verdict`]).
fn outcome(result: Result<(), Error>, changes: bool) -> Outcome {
    let Err(why) = result else {
        return Outcome::Ok;
    };
    match why.verdict(changes) {
        Verdict::ReadOnly => Outcome::ReadOnly,
        Verdict::Invalid => Outcome::Invalid,
        Verdict::Medium => Outcome::Medium,
        Verdict::Retired => {
            println!("nvme: retired: {}", describe(why));
            Outcome::Dead
        }
    }
}

impl Disk {
    /// The extents of a call at once, answered when none is in flight.
    fn post(&mut self, write: bool, parts: &[Part]) -> Batch {
        let depth = self.controller.depth();
        let mut extents = [Extent { lba: 0, bytes: 0, buffer: 0 }; nacre_blk::MAX_EXTENTS];
        let Some(extents) = extents.get_mut(..parts.len()) else {
            return Batch::Failed(0, Outcome::Invalid);
        };
        for (extent, part) in extents.iter_mut().zip(parts) {
            *extent = Extent { lba: part.block, bytes: u64::from(part.bytes), buffer: part.iova };
        }
        let done = if !write {
            self.controller.read_many(extents, depth)
        } else {
            #[cfg(feature = "nvme-write")]
            {
                #[cfg(feature = "usb-crash-test")]
                end_if_asked(parts);
                self.controller.write_many(extents, depth)
            }
            #[cfg(not(feature = "nvme-write"))]
            return Batch::Failed(0, Outcome::ReadOnly);
        };
        match done {
            Ok(done) if done < parts.len() => Batch::Stopped(done),
            Ok(_) => Batch::Done,
            Err(failed) => Batch::Failed(failed.extent, outcome(Err(failed.why), write)),
        }
    }
}

impl Device for Disk {
    fn read(&mut self, iova: u64, block: u64, bytes: u32) -> Outcome {
        debug_assert!(u64::from(bytes) % self.block == 0);
        outcome(self.controller.read(block, u64::from(bytes), iova), false)
    }

    #[cfg(feature = "nvme-write")]
    fn write(&mut self, iova: u64, block: u64, bytes: u32) -> Outcome {
        if user::blockserve::stuck_now() {
            end_stuck();
        }
        #[cfg(feature = "usb-crash-test")]
        end_if_asked(&[Part { iova, block, bytes }]);
        outcome(self.controller.write(block, u64::from(bytes), iova), true)
    }

    #[cfg(not(feature = "nvme-write"))]
    fn write(&mut self, _iova: u64, _block: u64, _bytes: u32) -> Outcome {
        Outcome::ReadOnly
    }

    /// As many at once as the drive's queue takes, up to 16. The answer
    /// is given with no command in flight, so a Flush, which is a call of its own
    /// and covers only writes completed before it, never runs beside one.
    fn many(&mut self, write: bool, parts: &[Part]) -> Batch {
        if !write {
            return self.post(false, parts);
        }
        // One count for each extent, as when they went one by one: those before
        // the one asked for are written.
        if let Some(at) = parts.iter().position(|_| user::blockserve::stuck_now()) {
            let _ = self.post(true, &parts[..at]);
            end_stuck();
        }
        user::blockserve::traced_batch(parts, |parts| self.post(true, parts))
    }

    fn flush(&mut self) -> Outcome {
        if user::blockserve::stuck_now() {
            end_stuck();
        }
        outcome(self.controller.flush(), true)
    }

    fn doubts(&self) -> u64 {
        self.controller.doubts()
    }

    fn shutdown(&mut self) -> Outcome {
        #[cfg(all(feature = "usb-crash-test", feature = "nvme-write"))]
        if END_AT_SHUTDOWN.load(core::sync::atomic::Ordering::Relaxed) {
            println!("nvme: ending in the shutdown, as the test asks");
            user::exit();
        }
        // Only a build that can write has anything to make safe.
        if !gate::WRITE_BUILD {
            return Outcome::Unsupported;
        }
        match self.controller.shutdown() {
            Ok(()) => {
                let end = if self.controller.in_doubt() {
                    ", but a write or a flush before it failed"
                } else if !self.first {
                    "; of writes before this start it knows nothing"
                } else {
                    ": safe to power off"
                };
                println!("nvme: shut down: flushed, and the drive reports shutdown complete{end}");
                Outcome::Ok
            }
            Err(why) => {
                println!("nvme: the drive did not report a clean shutdown: {}", describe(why));
                Outcome::Dead
            }
        }
    }
}

/// Test only: a block that begins with `END.OFF!` was written, and this driver ends
/// when it is asked to shut down, with the call in hand.
#[cfg(all(feature = "usb-crash-test", feature = "nvme-write"))]
static END_AT_SHUTDOWN: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Test only, in `full-nvme-crash`: as `block`'s, this driver ends before a
/// write of a block that begins with `END.BLK!`, so that a test loses what the
/// file service has not checkpointed at a place in a file that it chooses.
#[cfg(all(feature = "usb-crash-test", feature = "nvme-write"))]
fn end_if_asked(parts: &[Part]) {
    for part in parts {
        for block in (0..u64::from(part.bytes)).step_by(4096) {
            let at = CLIENT_AT.here() + (part.iova - CLIENT_IOVA + block) as usize;
            // SAFETY: an admitted write lies in its client's buffer, mapped at
            // the same offset from `CLIENT_AT` as its address for the device
            // is from `CLIENT_IOVA`, and holds whole blocks. Read once, as
            // memory the client shares.
            let first = unsafe { core::ptr::read_volatile(at as *const [u8; 8]) };
            if first == *b"END.BLK!" {
                println!("nvme: ending, as the test asks");
                user::exit();
            }
            if first == *b"END.OFF!" {
                END_AT_SHUTDOWN.store(true, core::sync::atomic::Ordering::Relaxed);
            }
        }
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
        Error::Stuck => end_stuck(),
    }
}

/// The controller was told to stop and did not report `CSTS.RDY` = 0: it may
/// still master memory the session's window maps. Nothing is answered and
/// nothing more is served. The program ends, so the kernel destroys its
/// budget and turns bus mastering off; root's supervision sees a driver end
/// (a rewire, or the cascade) as for any other.
fn end_stuck() -> ! {
    if REPORTING.load(Ordering::Relaxed) {
        // The report ends here: it must say that the drive was touched, or the
        // kernel does not save it.
        println!("nvr: controller reset: FAILED: it did not stop when told to");
        println!("nvr: status: STOPPED: the controller did not stop when told to");
        println!("nvr: end");
    }
    println!("nvme: the controller did not stop when told to; ending so that bus mastering is turned off");
    // The device's DMA space goes first: its last capability's end unmaps the
    // windows and detaches the function with bus mastering cleared
    // (`docs/restart-r5.md`). `exit` ends the endpoint and reply capabilities
    // at once, so a client that is waiting is told of the failure before the
    // kernel gets to the space (it tears the budget down afterwards).
    let space = SPACE.load(Ordering::Relaxed);
    if space != 0 {
        let _ = user::delete(space - 1);
    }
    user::exit()
}

/// This run is the report stick's.
static REPORTING: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// The device's DMA space, plus one (zero: none yet).
static SPACE: AtomicU64 = AtomicU64::new(0);

/// A space-padded ASCII field of Identify.
fn text(bytes: &[u8]) -> &str {
    let text = core::str::from_utf8(bytes).unwrap_or("?");
    if text.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        text.trim()
    } else {
        "?"
    }
}

/// What this binary can do to the drive, said in the report and found in the
/// binary by `scripts/laptop-stick.py`, which refuses a report stick without
/// the first or with another, and a write stick without the second or with the
/// third.
const BUILD: &str = if cfg!(feature = "nvme-zero") {
    "driver build: zero (a Write command exists in this build; it zeroes the window once, when a line is typed, and serves nothing)"
} else if gate::WRITE_BUILD {
    "driver build: write (a Write command exists in this build)"
} else {
    "driver build: read-only (no Write command exists in this build)"
};

/// The DMA buffer of the report: at most this much is read at once.
const REPORT_PAGES: usize = 64;

/// The buffer of the depth probe: a whole batch of its largest reads.
const PROBE_PAGES: usize = report::PROBE_BATCH * (64 << 10) / PAGE;

/// The report stick's whole run (`docs/design-nvme.md` N5). Every line starts
/// with `nvr:`, which the kernel keeps for the file. The drive is only
/// identified and read: LBA 0 to 33, in the budget `report::BLOCK_CAP` names,
/// and the controller is disabled again at the end, whatever happened.
fn read_only_report() {
    println!("nvr: nacre NVMe read-only report");
    println!("nvr: {BUILD}");
    // Tells two runs of one build apart (`laptop-stick.py --compare`): the
    // nanoseconds since this start, which no clock setting changes.
    println!("nvr: run: {:016x}", clock());
    println!(
        "nvr: reads: Identify, queue creation and Read of LBA 0 to {}, then only the ranges the partition table names: \
         the backup GPT, {} blocks on each side of a Nacre partition,",
        report::BLOCK_CAP - 1,
        report::NEIGHBOUR,
    );
    // The kernel keeps 240 bytes of a line.
    println!(
        "nvr: reads: the first and last {} KiB of it, the recovery, EFI system and reserved partitions whole, and the first {} MiB of the Nacre partition \
         again and again to time reads; no Flush, no Write, no other LBA",
        report::SAMPLE_BYTES >> 10,
        report::PROBE_SHAPES[0].most >> 20,
    );
    let mut touched = false;
    REPORTING.store(true, Ordering::Relaxed);
    match report_steps(&mut touched) {
        Ok(()) => println!("nvr: status: complete"),
        Err(why) if !touched => println!("nvr: status: nothing written: {why}; the drive was not touched"),
        Err(why) => println!("nvr: status: STOPPED: {why}"),
    }
    println!("nvr: end");
}

fn report_steps(touched: &mut bool) -> Result<(), &'static str> {
    let (index, address, quality) = find().map_err(|_| "no NVMe function was handed to this program")?;
    println!(
        "nvr: function: pci {:04x}:{:02x}:{:02x}.{}, mark {quality:#x}",
        address >> 16,
        address >> 8 & 0xff,
        address >> 3 & 0x1f,
        address & 7
    );
    if quality & abi::dma::quality::TRUSTED != 0 || quality & abi::dma::quality::CONFINED == 0 {
        return Err("the function would not be confined");
    }
    let (function, claimed) = pci_claim(CONTROL, address).map_err(|_| "the function could not be claimed")?;
    if claimed & abi::dma::quality::CONFINED == 0 || claimed & abi::dma::quality::TRUSTED != 0 {
        return Err("the mark changed at the claim");
    }
    let (base, pages) = pci_info(CONTROL, index, 0)
        .map_err(|_| "no device control")?
        .ok_or("the function is gone")?
        .bar;
    let length = pages.checked_mul(PAGE).filter(|&n| n != 0 && n <= BAR_MOST).ok_or("BAR0 was not measured or is too large")?;
    let bar = device_memory(CONTROL, base, pages).map_err(|_| "BAR0 could not be taken")?;
    map(bar, BAR_AT.at(length)).map_err(|_| "BAR0 could not be mapped")?;
    let never = create_notification(BUDGET).map_err(|_| "no notification")?;
    let mut machine = Machine { registers: BAR_AT.here(), length, interrupt: None, never };
    // From the first register access on, whatever happens ends with the
    // controller disabled.
    *touched = true;
    let result = steps_on(&mut machine, function);
    let say = |text: &str| println!("nvr: controller reset: {text}");
    match disable(&mut machine) {
        Ok(_) => say("done: CC.EN cleared and CSTS.RDY dropped"),
        Err(why) => {
            say("FAILED");
            println!("nvr: the reset did not finish: {}", describe(why));
        }
    }
    result
}

fn steps_on(machine: &mut Machine, function: u64) -> Result<(), &'static str> {
    let version = machine.read32(0x08);
    let cap = u64::from(machine.read32(0x00)) | u64::from(machine.read32(0x04)) << 32;
    println!("nvr: controller version {} (VS {version:#010x})", Version(version));
    println!("nvr: {}", Capabilities(cap));
    let cold = disable(machine).map_err(describe)?;
    let memory = allocate(QUEUE_PAGES).map_err(|_| "no memory for the queues")?;
    map(memory, QUEUE_AT.at(QUEUE_PAGES * PAGE)).map_err(|_| "the queues could not be mapped")?;
    let buffer = allocate(REPORT_PAGES).map_err(|_| "no memory for the blocks")?;
    map(buffer, CLIENT_AT.at(REPORT_PAGES * PAGE)).map_err(|_| "the buffer could not be mapped")?;
    let space = dma_create(BUDGET).map_err(|_| "no DMA space")?;
    dma_attach(space, function).map_err(|_| "the DMA space could not be attached")?;
    SPACE.store(space + 1, Ordering::Relaxed);
    dma_map(space, memory, QUEUE_IOVA, true).map_err(|_| "the queues could not be mapped for the device")?;
    dma_map(space, buffer, CLIENT_IOVA, true).map_err(|_| "the buffer could not be mapped for the device")?;
    // The gate is the read-only one whatever this binary was built as.
    let (mut controller, namespace) = Controller::start(machine, cold, QUEUE_IOVA, None).map_err(describe)?;
    let (data, drive) = (namespace.controller, namespace.drive);
    let mut line = String16::new();
    let _ = report::field(&data.model, &mut line);
    println!("nvr: model: {}", line.as_str());
    line.clear();
    let _ = report::field(&drive.serial, &mut line);
    println!("nvr: serial number: {}", line.as_str());
    line.clear();
    let _ = report::field(&data.firmware, &mut line);
    println!("nvr: firmware: {}", line.as_str());
    println!(
        "nvr: controller: {} namespaces, volatile write cache {}, largest transfer {} KiB",
        data.namespaces,
        if data.volatile_cache { "yes" } else { "no" },
        namespace.max_transfer / 1024
    );
    println!(
        "nvr: namespace {}: {} blocks of {} bytes, {} MiB",
        drive.nsid,
        drive.blocks,
        drive.block_bytes,
        u128::from(drive.blocks) * u128::from(drive.block_bytes) >> 20
    );

    let block = u64::from(drive.block_bytes);
    let room = (REPORT_PAGES * PAGE) as u64;
    let (mut budget, mut hash, mut lba, mut described) = (Budget::new(), Sha256::new(), 0u64, false);
    let mut plan = None;
    while lba < report::BLOCK_CAP.min(drive.blocks) {
        let count = report::chunk_blocks(lba, drive.block_bytes, room, room).min(drive.blocks - lba);
        if count == 0 || !budget.take(count) {
            return Err("the read cap was reached before the blocks were");
        }
        controller
            .read(lba, count * block, CLIENT_IOVA)
            .map_err(|why| match why {
                Error::Status(_) => "the drive failed a read",
                other => describe(other),
            })?;
        let bytes = in_buffer((count * block) as usize);
        hash.update(bytes);
        if !described {
            // The first read holds the MBR, the header and the entries.
            described = true;
            let found = report::describe(bytes, drive.block_bytes, drive.blocks, &mut |a| println!("nvr: {a}"));
            println!("nvr: found: mbr {}, gpt {}, {} partitions", found.mbr, found.gpt, found.partitions);
            plan = Some(report::plan(bytes, drive.block_bytes, drive.blocks));
        }
        lba += count;
    }
    println!(
        "nvr: sha256 of LBA 0 to {} ({} blocks, {} bytes): {}",
        lba.saturating_sub(1),
        lba,
        lba * block,
        report::Hex(&hash.finish())
    );
    // What else is read, named by what those blocks said: the backup GPT, the
    // blocks on both sides of a Nacre partition, and whole the recovery, EFI
    // system and reserved partitions.
    // Reads only, each counted against the cap the plan raises.
    let plan = plan.unwrap_or_else(|| report::plan(&[], drive.block_bytes, drive.blocks));
    budget = budget.allowing(plan.blocks() + plan.pool.map_or(0, |p| p.blocks(drive.block_bytes) + report::probe_blocks(&p, drive.block_bytes)));
    for range in plan.ranges() {
        let end = range.first + range.count;
        let (kind, whose) = (range.kind.name(), range.partition);
        let place = |f: &mut dyn FnMut(core::fmt::Arguments)| {
            if whose == 0 {
                f(format_args!("{kind}, LBA {} to {} ({} blocks, {} bytes)", range.first, end.saturating_sub(1), range.count, range.count * block))
            } else {
                f(format_args!("{kind} (partition {whose}), LBA {} to {} ({} blocks, {} bytes)", range.first, end.saturating_sub(1), range.count, range.count * block))
            }
        };
        if !range.read {
            place(&mut |a| println!("nvr: not read, larger than {} GiB: {a}", report::WHOLE_MOST >> 30));
            continue;
        }
        let (mut at, mut hash) = (range.first, Sha256::new());
        while at < end {
            let count = report::chunk_range(at, end, drive.block_bytes, room, namespace.max_transfer);
            if count == 0 || !budget.take(count) {
                return Err("the read cap was reached before the blocks were");
            }
            controller
                .read(at, count * block, CLIENT_IOVA)
                .map_err(|why| match why {
                    Error::Status(_) => "the drive failed a read",
                    other => describe(other),
                })?;
            hash.update(in_buffer((count * block) as usize));
            at += count;
        }
        let digest = hash.finish();
        place(&mut |a| println!("nvr: sha256 of {a}: {}", report::Hex(&digest)));
    }
    // Whether the Nacre partition holds a formatted Pearl pool: a label at
    // each end of it, and the first and last 64 KiB. Reads only.
    let probe = match plan.pool {
        Some(pool) => {
            let mut read = |at: u64, count: u64| -> Result<&'static [u8], &'static str> {
                controller
                    .read(at, count * block, CLIENT_IOVA)
                    .map_err(|why| match why {
                        Error::Status(_) => "the drive failed a read",
                        other => describe(other),
                    })?;
                Ok(in_buffer((count * block) as usize))
            };
            let is_label = |block: &[u8]| {
                matches!(
                    nacre_fs::format::Label::decode(block),
                    Ok(_) | Err(nacre_fs::Error::Version(_))
                )
            };
            report::probe_window(
                &pool,
                drive.block_bytes,
                room,
                namespace.max_transfer,
                &mut budget,
                &nacre_fs::format::LABEL_MAGIC,
                &is_label,
                &mut read,
            )?
        }
        None => None,
    };
    report::pearl_lines(&plan, drive.block_bytes, probe.as_ref(), &mut |a| println!("nvr: {a}"));
    if let Some(pool) = &plan.pool {
        // The rest of the report is worth as much without it.
        if let Err(why) = depth_probe(&mut controller, pool, block, space, &mut budget) {
            println!("nvr: depth probe: NOT DONE: {why}");
        }
        SPIN.store(false, Ordering::Relaxed);
    }
    println!("nvr: blocks read: {} of at most {}", budget.used(), budget.cap());
    Ok(())
}

/// Times reads of the start of the Pearl window at each depth
/// (`docs/design-s4-queue-depth.md` section 11, E1). Reads only. The driver
/// spins for completions here, so that the length of a sleep is not measured;
/// hashing is outside the time. Every pass of a shape must read the same.
fn depth_probe(
    controller: &mut Controller<&mut Machine>,
    pool: &report::Pool,
    block: u64,
    space: u64,
    budget: &mut Budget,
) -> Result<(), &'static str> {
    // One window holds only so much: as many as it takes, side by side.
    const PART: usize = abi::dma::WINDOW_PAGES;
    const { assert!(PROBE_PAGES % PART == 0) };
    for at in (0..PROBE_PAGES).step_by(PART).map(|page| page * PAGE) {
        let memory = allocate(PART).map_err(|_| "no memory for the depth probe")?;
        map(memory, SCRATCH_AT.part(at, PART * PAGE)).map_err(|_| "the probe's buffer could not be mapped")?;
        dma_map(space, memory, SCRATCH_IOVA + at as u64, true)
            .map_err(|_| "the probe's buffer could not be mapped for the device")?;
    }
    SPIN.store(true, Ordering::Relaxed);
    println!("nvr: depth probe: MiB/s (reads/s) with 1, 2, 4, 8, 16 and again 1 reads in flight, after a pass not timed; spinning for completions");
    for shape in &report::PROBE_SHAPES {
        let reads = shape.reads(pool, block as u32);
        if reads == 0 {
            continue;
        }
        let mut line = Rates { rates: [(0, 0); report::PROBE_PASSES] };
        let (mut first, mut empty) = (None, 0u64);
        let depths = [16].iter().chain(&report::PROBE_DEPTHS).chain(&[1]);
        for (rate, &depth) in line.rates.iter_mut().zip(depths) {
            let (mut n, mut spent, mut sum) = (0, 0u64, 0u64);
            empty = 0;
            while n < reads {
                let count = (reads - n).min(report::PROBE_BATCH as u64) as usize;
                let mut extents = [Extent { lba: 0, bytes: shape.bytes, buffer: 0 }; report::PROBE_BATCH];
                for (i, extent) in extents[..count].iter_mut().enumerate() {
                    extent.lba = pool.first + shape.place(n + i as u64, reads) * (shape.bytes / block);
                    extent.buffer = SCRATCH_IOVA + i as u64 * shape.bytes;
                }
                if !budget.take(count as u64 * (shape.bytes / block)) {
                    return Err("the read cap was reached before the blocks were");
                }
                let from = clock();
                let done = controller.read_many(&extents[..count], depth).map_err(|failed| match failed.why {
                    Error::Status(_) => "the drive failed a read of the depth probe",
                    other => describe(other),
                })?;
                if done != count {
                    return Err("the drive took too long over the depth probe");
                }
                spent += clock().saturating_sub(from);
                core::sync::atomic::fence(Ordering::Acquire);
                for (i, extent) in extents[..count].iter().enumerate() {
                    // SAFETY: inside the `PROBE_PAGES` pages mapped above for
                    // as long as the program runs; every read into them has
                    // completed, and the device writes nothing until another
                    // command is sent, after this slice is gone.
                    let bytes = unsafe {
                        core::slice::from_raw_parts((SCRATCH_AT.here() + i * shape.bytes as usize) as *const u8, shape.bytes as usize)
                    };
                    let mut hash = Sha256::new();
                    hash.update(&extent.lba.to_le_bytes());
                    hash.update(bytes);
                    let digest = hash.finish();
                    // A sum, so that the order of the reads does not matter.
                    sum = sum.wrapping_add(u64::from_le_bytes(core::array::from_fn(|k| digest[k])));
                    empty += u64::from(bytes.iter().all(|&b| b == 0));
                }
                n += count as u64;
            }
            if *first.get_or_insert(sum) != sum {
                return Err("the depth probe read the same blocks twice and got different data");
            }
            let each = |amount: u64| (u128::from(amount) * 1_000_000_000 / u128::from(spent.max(1))) as u64;
            *rate = (each(reads * shape.bytes) >> 20, each(reads));
        }
        // A drive may answer for blocks never written without looking at its
        // flash: how many were zero says how much the figures are worth.
        println!(
            "nvr: depth probe: {} KiB {}: {line}; {reads} reads a pass, {empty} all zero, passes agree",
            shape.bytes >> 10,
            if shape.scattered { "scattered" } else { "in order" },
        );
    }
    Ok(())
}

/// MiB/s and reads/s of each pass.
struct Rates {
    /// The first is of the pass that is not timed, and is not shown.
    rates: [(u64, u64); report::PROBE_PASSES],
}

impl core::fmt::Display for Rates {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        for (i, (mib, reads)) in self.rates[1..].iter().enumerate() {
            write!(f, "{}{mib} ({reads})", if i == 0 { "" } else { ", " })?;
        }
        Ok(())
    }
}

/// What the device wrote at the start of the report buffer.
fn in_buffer(length: usize) -> &'static [u8] {
    assert!(length <= REPORT_PAGES * PAGE);
    core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
    // SAFETY: `CLIENT_AT` holds `REPORT_PAGES` pages mapped for this program
    // for as long as it runs, and the read that filled them has completed:
    // the device writes nothing until another command is sent.
    unsafe { core::slice::from_raw_parts(CLIENT_AT.here() as *const u8, length) }
}

/// A line of Identify text, which is at most 40 bytes.
struct String16 {
    bytes: [u8; 48],
    length: usize,
}

impl String16 {
    fn new() -> Self {
        String16 { bytes: [0; 48], length: 0 }
    }

    fn clear(&mut self) {
        self.length = 0;
    }

    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.length]).unwrap_or("?")
    }
}

impl core::fmt::Write for String16 {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let end = self.length + s.len();
        self.bytes.get_mut(self.length..end).ok_or(core::fmt::Error)?.copy_from_slice(s.as_bytes());
        self.length = end;
        Ok(())
    }
}

const _: () = assert!(user::mapping::apart(&[
    &[BAR_AT, QUEUE_AT, CLIENT_AT, SCRATCH_AT],
    #[cfg(feature = "nvme-zero")]
    &[ZEROS_AT],
]));
