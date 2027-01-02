//! One virtio-blk function (`docs/virtio-blk.md`). The test kernel's image
//! table holds 17 of the `boot::MAX_IMAGES`, 24. The kernel built with the
//! `block` feature carries this program and `store`, and the root task starts them.
//!
//! Regions `PCI_INFO` can name are checked before `PCI_CLAIM`. A missing
//! common, notify or device region is refused without spending the function.
//! The claim then maps the common and device BARs, reads the device
//! configuration, and brings up queue 0. It serves one session on the
//! endpoint in slot 1: `INFO`, `READ`, `WRITE` and `FLUSH`, one call each, and
//! the vectored calls, whose extents are in flight together (`nacre_blk::Requests`).
//! Where the machine remaps interrupts, queue 0 raises one message and the
//! driver waits for it. A device that completes nothing for two seconds is
//! retired.
#![no_std]
#![no_main]

use user::mapping::Spot;
use core::sync::atomic::Ordering::{Acquire, Relaxed, Release, SeqCst};
use core::sync::atomic::{fence, AtomicU64};

use nacre_blk::{
    blocks_of, bring_up, decide, device_config, fail, features_of, max_queue, notify_at, notify_off,
    offered_features, queue_parts, queue_size, queue_vector, reset_first, sector_of, virtqueue, Failed,
    Info, Lane, Mark, Offer, Queue, Refuse, Regs, Request, Requests, Why, BAR_BYTES, BLK_SIZE, BLK_SIZE_AT,
    CONFIG_WCE, ID_BYTES, MAX_EXTENTS, MAX_TRANSFER, Status, T_FLUSH, T_GET_ID, T_IN, T_OUT,
    WRITEBACK_AT, BeforeClaim,
};
use user::blockserve::{serve, stuck_now, traced_batch, Batch, Buffers, Device, Outcome, Part, Root, Roots};
use user::{
    allocate, clock, create_notification, device_memory, dma_attach, dma_create, dma_info, dma_map,
    interrupt_ack, interrupt_bind, map, message, pci_claim, pci_info, pci_virtio, println,
    range_create, range_info, slots, wait_until, BUDGET, Error,
};

user::program!(main);

/// Test only: this program as a RAM disk instead (`block/ramdisk.rs`).
#[cfg(feature = "ramdisk-test")]
#[path = "block/ramdisk.rs"]
mod ramdisk;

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
/// One BAR is mapped here. The next BAR is 256 MiB on, so two do not meet.
const BARS: Spot = user::spot!(0x1_0000_0000, 6 * BAR_STRIDE);
const BAR_STRIDE: usize = 256 << 20;
/// The queue, in this program and in the device's DMA space.
const QUEUE_AT: Spot = user::spot!(0x5800_0000, 16 << 20);
const QUEUE_IOVA: u64 = 0x1000_0000;
/// The client's buffer.
const CLIENT_AT: Spot = user::spot!(0xc000_0000, nacre_blk::MAX_SESSIONS * nacre_blk::STRIDE);
const CLIENT_IOVA: u64 = 0x2000_0000;
const PAGE: usize = 4096;
/// How long a reset may take before the device is not used.
const RESET_PATIENCE_NS: u64 = 100_000_000;
/// How long the reset that retires a device with a request in doubt may take.
const RETIRE_PATIENCE_NS: u64 = nacre_blk::VIRTIO_RETIRE_PATIENCE_NS;
// A device may sample the old vector before publishing the used entry.
// Bound the delay of a missing notification independently of device failure.
const RECHECK_NS: u64 = 1_000_000;

/// What the supervisor asked (`nacre_blk::driver`).
static GIVEN: AtomicU64 = AtomicU64::new(0);

fn main(argument: usize) {
    // The mark bits `decide` uses are `abi::dma::quality`.
    const _: () = assert!(abi::dma::quality::CONFINED == 1);
    const _: () = assert!(abi::dma::quality::WEAKER == 2);
    const _: () = assert!(abi::dma::quality::TRUSTED == 4);
    #[cfg(feature = "ramdisk-test")]
    if argument & ramdisk::RAM != 0 {
        return ramdisk::run(argument, CLIENTS);
    }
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
        GIVEN.store(1, Relaxed);
    }
    user::blockserve::set_trace(asked.trace);
    user::blockserve::set_stuck_at(nacre_blk::driver::stuck_at(argument as u64));
    if nacre_blk::driver::stuck_at(argument as u64) != 0 && asked.function_given {
        // The supervisor gave a notification that arms the count (`driver-stuck=N`).
        slots::reserve(STUCK_ARM);
        user::blockserve::set_stuck_arm(STUCK_ARM);
    }
    if asked.instance != 0 {
        println!("block: instance {}", asked.instance);
    }
    match scan() {
        Ok(()) => println!("block: stopped"),
        Err(what) => println!("block: {what}"),
    }
}

fn scan() -> Result<(), &'static str> {
    let mut index = 0;
    loop {
        let Some(function) = pci_info(CONTROL, index, 0).map_err(|_| "no device control")? else {
            return Err("no virtio-blk function");
        };
        match decide(function.vendor, function.device, function.quality) {
            BeforeClaim::Refuse(Refuse::NotBlock) => index += 1,
            BeforeClaim::Refuse(_) => return Err("virtio-blk was refused before it was claimed"),
            BeforeClaim::Proceed(mark) => {
                // The function the supervisor claimed must be the one this
                // scan chose: it is held by someone, with the mark it shows.
                if GIVEN.load(Relaxed) != 0 && function.quality & abi::dma::quality::CLAIMED == 0 {
                    return Err("the function given is not the one this driver chose");
                }
                return bring(index, function.address, mark);
            }
        }
    }
}

fn bring(index: usize, address: u32, mark: Mark) -> Result<(), &'static str> {
    let common = region(index, 1)?;
    let notify = region(index, 2)?;
    let device = region(index, 4)?;
    if common.length < BAR_BYTES as u64 || common.offset % 4 != 0 {
        return Err("virtio-blk has no common configuration in a BAR");
    }
    if notify.length < 2 || notify.offset % 2 != 0 {
        return Err("virtio-blk has no notify region in a BAR");
    }
    if device.length == 0 || device.offset % 4 != 0 {
        return Err("virtio-blk has no device configuration in a BAR");
    }

    // A function the supervisor claimed is not claimed again: this program's
    // end must not spend it. Its mark is what `DMA_INFO` says of it.
    let (function, claimed) = if GIVEN.load(Relaxed) != 0 {
        let (mark, _, _) = dma_info(FUNCTION).map_err(|_| "virtio-blk was not given a function")?;
        (FUNCTION, mark)
    } else {
        pci_claim(CONTROL, address).map_err(|_| "virtio-blk could not be claimed")?
    };
    let common_at = map_bar(index, common.bar)?;
    let common_regs = add(common_at, common.offset).ok_or("virtio-blk common configuration is out of its BAR")?;
    let mut regs = Mmio { base: common_regs };
    if !mark_matches(mark, claimed) {
        fail(&mut regs);
        return Err("virtio-blk mark changed at the claim");
    }
    // Before the DMA space is attached and before any ring address is
    // written: a device left by a previous instance may still hold its ring
    // addresses, and must not reach memory this instance maps (restart).
    let give_up = clock().saturating_add(RESET_PATIENCE_NS);
    if reset_first(&mut regs, || clock() > give_up).is_err() {
        fail(&mut regs);
        return Err("virtio-blk did not finish its reset; not used");
    }
    let device_at = if device.bar == common.bar {
        common_at
    } else {
        match map_bar(index, device.bar) {
            Ok(at) => at,
            Err(what) => {
                fail(&mut regs);
                return Err(what);
            }
        }
    };
    let Some(device_regs) = add(device_at, device.offset) else {
        fail(&mut regs);
        return Err("virtio-blk device configuration is out of its BAR");
    };

    let features = offered_features(&mut regs);
    let need = config_bytes(features);
    if device.length < need as u64 {
        fail(&mut regs);
        return Err("virtio-blk device configuration does not cover the fields it offers");
    }
    let mut bytes = [0u8; WRITEBACK_AT + 1];
    if features & BLK_SIZE != 0 {
        let Some(at) = device_regs.checked_add(BLK_SIZE_AT) else {
            fail(&mut regs);
            return Err("virtio-blk device configuration is out of its BAR");
        };
        bytes[BLK_SIZE_AT..BLK_SIZE_AT + 4].copy_from_slice(&read32(at).to_le_bytes());
    }
    if features & CONFIG_WCE != 0 {
        let Some(at) = device_regs.checked_add(WRITEBACK_AT) else {
            fail(&mut regs);
            return Err("virtio-blk device configuration is out of its BAR");
        };
        bytes[WRITEBACK_AT] = read8(at);
    }
    let Some((logical, writeback)) = device_config(features, &bytes[..need]) else {
        fail(&mut regs);
        return Err("virtio-blk device configuration does not cover the fields it offers");
    };

    let Some(size) = queue_size(max_queue(&mut regs)) else {
        fail(&mut regs);
        return Err("virtio-blk queue is not a size this driver can use");
    };
    let Some(layout) = virtqueue(size) else {
        fail(&mut regs);
        return Err("virtio-blk queue is not a size this driver can use");
    };
    let Some(mut requests) = Requests::new(layout, size, QUEUE_IOVA) else {
        fail(&mut regs);
        return Err("virtio-blk queue is not a size this driver can use");
    };
    let Some(parts) = queue_parts(layout, requests.depth()) else {
        fail(&mut regs);
        return Err("virtio-blk queue is not a size this driver can use");
    };
    // The identity sits after the status bytes, in the same one page.
    let id_at = parts.end;
    if device.length < 8 {
        fail(&mut regs);
        return Err("virtio-blk device configuration does not cover its capacity");
    }
    if id_at + ID_BYTES > PAGE {
        fail(&mut regs);
        return Err("virtio-blk queue is not a size this driver can use");
    }
    let memory = allocate(1).map_err(|_| "virtio-blk could not allocate its queue")?;
    map(memory, QUEUE_AT.at(PAGE)).map_err(|_| "virtio-blk could not map its queue")?;
    zero(QUEUE_AT.here(), PAGE);
    let space = dma_create(BUDGET).map_err(|_| "virtio-blk could not make a DMA space")?;
    dma_attach(space, function).map_err(|_| "virtio-blk could not attach its DMA space")?;
    SPACE.store(space + 1, Relaxed);
    dma_map(space, memory, QUEUE_IOVA, true).map_err(|_| "virtio-blk could not map its queue for the device")?;
    let queue = Queue {
        desc: QUEUE_IOVA + layout.desc,
        driver: QUEUE_IOVA + layout.driver,
        device: QUEUE_IOVA + layout.device,
        size,
    };
    bring_up(
        &mut regs,
        mark,
        Offer { features, logical, writeback },
        queue,
    )
    .map_err(|_| "virtio-blk was refused after it was claimed")?;
    let Some(slot) = notify_at(notify_off(&mut regs), notify.multiplier, notify.length) else {
        fail(&mut regs);
        return Err("virtio-blk notify region does not cover queue 0");
    };
    let notify_at_bar = if notify.bar == common.bar {
        common_at
    } else if notify.bar == device.bar {
        device_at
    } else {
        match map_bar(index, notify.bar) {
            Ok(at) => at,
            Err(what) => {
                fail(&mut regs);
                return Err(what);
            }
        }
    };
    let Some(notify_regs) = add(notify_at_bar, notify.offset).and_then(|base| base.checked_add(slot as usize))
    else {
        fail(&mut regs);
        return Err("virtio-blk notify region does not cover queue 0");
    };
    let Some(high) = device_regs.checked_add(4) else {
        fail(&mut regs);
        return Err("virtio-blk device configuration does not cover its capacity");
    };
    let sectors = u64::from(read32(device_regs)) | u64::from(read32(high)) << 32;
    let negotiated = match features_of(
        mark,
        Offer { features: offered_features(&mut regs), logical, writeback },
    ) {
        Ok(negotiated) => negotiated,
        Err(_) => {
            fail(&mut regs);
            return Err("virtio-blk was refused after it was claimed");
        }
    };
    let Some(blocks) = blocks_of(sectors, negotiated.logical) else {
        fail(&mut regs);
        return Err("virtio-blk logical block is not one this driver can use");
    };
    if let Ok(isr) = region(index, 3)
        && let Ok(bar) = map_bar(index, isr.bar)
        && let Some(at) = add(bar, isr.offset)
    {
        ISR.store(at as u64 + 1, Relaxed);
    }
    arm_queue(&mut regs, function);
    let mut lane = Bar { regs, notify: notify_regs };
    let mut identity = [0u8; ID_BYTES];
    let id_addr = QUEUE_IOVA + id_at as u64;
    let ask = Request { kind: T_GET_ID, sector: 0, data: Some((id_addr, ID_BYTES as u32)), device_writes: true };
    match requests.run(&mut lane, &[ask]).map_err(|failed| failed.why) {
        // A device may write only as much as its name is long.
        Ok(_) | Err(Why::Short) => {
            for (i, byte) in identity.iter_mut().enumerate() {
                *byte = read8(QUEUE_AT.here() + id_at + i);
            }
        }
        Err(Why::Gone) => return Err("virtio-blk request timed out"),
        Err(_) => {}
    }
    let info = Info {
        logical: negotiated.logical,
        physical: negotiated.physical,
        blocks,
        max_transfer: MAX_TRANSFER,
        depth: requests.depth() as u16,
        volatile_cache: negotiated.volatile_cache,
        flush: negotiated.flush,
        fua: negotiated.fua,
        read_only: negotiated.read_only,
        writes_refused: negotiated.writes_refused(),
        mark: negotiated.mark,
        identity,
    };
    let root = range_create(BUDGET, 0, info.blocks, u64::from(!info.writes_refused))
        .map_err(|_| "virtio-blk could not name its range")?;
    let origin = range_info(root).map_err(|_| "virtio-blk could not read its range")?.origin;
    println!("block: serving");
    if GIVEN.load(Relaxed) != 0 {
        let _ = user::signal(SERVING);
    }
    let logical = info.logical;
    let mut device = Virtio { lane, requests, logical, flushes: info.flush };
    let buffers = Buffers { space, at: CLIENT_AT, iova: CLIENT_IOVA };
    serve(&mut device, CLIENTS, buffers, info, Roots { read: Root { slot: root, origin, start: 0, blocks: info.blocks }, write: None })
}

/// The one queue of the function, as the session loop drives it.
struct Virtio {
    lane: Bar,
    requests: Requests,
    logical: u32,
    /// The disk takes a flush.
    flushes: bool,
}

impl Virtio {
    fn request(&self, kind: u32, part: &Part) -> Option<Request> {
        let sector = sector_of(part.block, self.logical)?;
        Some(Request { kind, sector, data: Some((part.iova, part.bytes)), device_writes: kind == T_IN })
    }

    /// The extents of a call at once, answered when none is in flight.
    fn post(&mut self, write: bool, parts: &[Part]) -> Batch {
        let mut requests = [FLUSH; MAX_EXTENTS];
        let Some(requests) = requests.get_mut(..parts.len()) else {
            return Batch::Failed(0, Outcome::Invalid);
        };
        for (index, (request, part)) in requests.iter_mut().zip(parts).enumerate() {
            match self.request(if write { T_OUT } else { T_IN }, part) {
                Some(asked) => *request = asked,
                None => return Batch::Failed(index, Outcome::Invalid),
            }
        }
        match self.requests.run(&mut self.lane, requests) {
            Ok(done) if done < parts.len() => Batch::Stopped(done),
            Ok(_) => Batch::Done,
            Err(failed) => Batch::Failed(failed.index, outcome(failed, write)),
        }
    }

    fn one(&mut self, request: Option<Request>) -> Outcome {
        match request {
            Some(request) => {
                let changes = !request.device_writes;
                self.requests.run(&mut self.lane, &[request]).map_or_else(|f| outcome(f, changes), |_| Outcome::Ok)
            }
            None => Outcome::Invalid,
        }
    }
}

const FLUSH: Request = Request { kind: T_FLUSH, sector: 0, data: None, device_writes: false };

/// `changes`: the request was a write or a flush ([`Why::status`]).
fn outcome(failed: Failed, changes: bool) -> Outcome {
    match failed.why.status(changes) {
        Status::Gone => Outcome::Dead,
        Status::Medium(_) => Outcome::Medium,
        Status::Failed => Outcome::Failed,
        Status::Unsupported => Outcome::Unsupported,
        _ => Outcome::Invalid,
    }
}

impl Device for Virtio {
    fn read(&mut self, iova: u64, block: u64, bytes: u32) -> Outcome {
        self.one(self.request(T_IN, &Part { iova, block, bytes }))
    }

    fn write(&mut self, iova: u64, block: u64, bytes: u32) -> Outcome {
        #[cfg(feature = "usb-crash-test")]
        end_if_asked(&[Part { iova, block, bytes }]);
        if stuck_now() {
            end_stuck();
        }
        self.one(self.request(T_OUT, &Part { iova, block, bytes }))
    }

    fn many(&mut self, write: bool, parts: &[Part]) -> Batch {
        if !write {
            return self.post(false, parts);
        }
        #[cfg(feature = "usb-crash-test")]
        end_if_asked(parts);
        // One count for each extent; those before the one asked for are written.
        if let Some(at) = parts.iter().position(|_| stuck_now()) {
            let _ = self.post(true, &parts[..at]);
            end_stuck();
        }
        traced_batch(parts, |parts| self.post(true, parts))
    }

    fn flush(&mut self) -> Outcome {
        if stuck_now() {
            end_stuck();
        }
        self.one(Some(FLUSH))
    }

    fn doubts(&self) -> u64 {
        self.requests.doubts()
    }

    /// There is no shutdown to tell the disk of: it is flushed, and says that
    /// there is no more to do. A disk with no cache to flush has nothing even of that.
    fn shutdown(&mut self) -> Outcome {
        #[cfg(feature = "usb-crash-test")]
        if END_AT_SHUTDOWN.load(core::sync::atomic::Ordering::Relaxed) {
            println!("block: ending in the shutdown, as the test asks");
            user::exit();
        }
        if !self.flushes {
            return Outcome::Unsupported;
        }
        match self.flush() {
            Outcome::Ok => Outcome::Unsupported,
            // It said that it has a flush: this is a failure, not "no more to do".
            Outcome::Unsupported => Outcome::Medium,
            failed => failed,
        }
    }
}

/// Test only: a block that begins with `END.OFF!` was written, and this driver ends
/// when it is asked to shut down, with the call in hand.
#[cfg(feature = "usb-crash-test")]
static END_AT_SHUTDOWN: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Test only, in `full-crash`: this driver ends before a write of a block that
/// begins with `END.BLK!`, so that a test loses what the file service has not
/// checkpointed at a place in a file that it chooses.
#[cfg(feature = "usb-crash-test")]
fn end_if_asked(parts: &[Part]) {
    for part in parts {
        for block in (0..u64::from(part.bytes)).step_by(PAGE) {
            let at = CLIENT_AT.here() + (part.iova - CLIENT_IOVA + block) as usize;
            // SAFETY: an admitted write lies in its client's buffer, mapped at
            // the same offset from `CLIENT_AT` as its address for the device
            // is from `CLIENT_IOVA`, and holds whole blocks. Read once, as
            // memory the client shares.
            let first = unsafe { core::ptr::read_volatile(at as *const [u8; 8]) };
            if first == *b"END.BLK!" {
                println!("block: ending, as the test asks");
                user::exit();
            }
            if first == *b"END.OFF!" {
                END_AT_SHUTDOWN.store(true, core::sync::atomic::Ordering::Relaxed);
            }
            // The label of a partition that joins, where the test has the
            // driver end at it: the part's number lies there.
            const PART: usize = 32;
            // SAFETY: as above, and within the same block.
            let part = unsafe { core::ptr::read_volatile((at + PART) as *const [u8; 8]) };
            if part == nacre_supervise::off::JOIN_MARK {
                println!("block: ending in a join, as the test asks");
                user::exit();
            }
        }
    }
}

/// The queue's memory at `QUEUE_AT`, and the function's registers.
struct Bar {
    regs: Mmio,
    notify: usize,
}

impl Lane for Bar {
    fn write(&mut self, at: usize, bytes: &[u8]) {
        write_at(QUEUE_AT.here() + at, bytes);
    }

    fn read8(&mut self, at: usize) -> u8 {
        read8(QUEUE_AT.here() + at)
    }

    fn read16(&mut self, at: usize) -> u16 {
        let value = read16_ram(QUEUE_AT.here() + at);
        // An index is read before the elements it covers.
        fence(Acquire);
        value
    }

    fn read32(&mut self, at: usize) -> u32 {
        read32(QUEUE_AT.here() + at)
    }

    fn publish(&mut self, at: usize, index: u16) {
        fence(Release);
        write16_ram(QUEUE_AT.here() + at, index);
        // The index before the notify, which is a store to device memory.
        fence(SeqCst);
        write16(self.notify, 0);
    }

    fn wait(&mut self, at: usize, seen: u16, deadline: u64) -> bool {
        wait_used(&mut self.regs, QUEUE_AT.here() + at, seen, deadline)
    }

    fn now(&mut self) -> u64 {
        clock()
    }

    fn retire(&mut self) {
        retire(&mut self.regs);
    }
}

/// Retires the device after a request that did not finish: resets it and
/// waits until it reads status 0 (virtio 1.2, section 2.4.2), so that the
/// chain it still holds cannot be worked on, and its data cannot be written,
/// after the call is answered and the client's window reused. `FAILED` alone
/// stops nothing. If the device does not reset, it may still master memory:
/// the program ends, the kernel destroys its budget and turns bus mastering
/// off, and nothing is answered.
fn retire(regs: &mut Mmio) {
    let give_up = clock().saturating_add(RETIRE_PATIENCE_NS);
    if reset_first(regs, || clock() > give_up).is_err() {
        end_stuck();
    }
    fail(regs);
    println!("block: a request did not finish in time, or its completion was wrong: the device was reset, and is not used again");
}

/// The device's DMA space, plus one (zero: none yet).
static SPACE: AtomicU64 = AtomicU64::new(0);

/// The device did not stop: the program ends, nothing is answered. The
/// device's DMA space goes first, so bus mastering is off (the last
/// capability's end detaches the function with it cleared) before `exit`
/// ends the endpoint and reply capabilities, which is when a waiting client
/// is told of the failure (`docs/restart-r5.md`).
fn end_stuck() -> ! {
    println!("block: the device did not stop when told to; ending so that bus mastering is turned off");
    let space = SPACE.load(Relaxed);
    if space != 0 {
        let _ = user::delete(space - 1);
    }
    user::exit()
}

/// The message interrupt and the notification it signals, plus one. Zero
/// when the driver is polling.
static INTERRUPT: AtomicU64 = AtomicU64::new(0);
static NOTIFY: AtomicU64 = AtomicU64::new(0);
/// The ISR byte plus one, so zero means there is none.
static ISR: AtomicU64 = AtomicU64::new(0);

/// Reads the ISR, which drops the device's pending status, and unmasks the
/// message. A message that arrived after the previous read stays masked
/// until this runs.
fn quiet() {
    let isr = ISR.load(Relaxed);
    if isr != 0 {
        let _ = read8((isr - 1) as usize);
    }
    let interrupt = INTERRUPT.load(Relaxed);
    if interrupt != 0 {
        let _ = interrupt_ack(interrupt - 1);
    }
}

/// Binds queue 0's message when the kernel can program one.
fn arm_queue(regs: &mut Mmio, function: u64) {
    let Ok(interrupt) = message(function) else {
        return;
    };
    let Ok(note) = create_notification(BUDGET) else {
        return;
    };
    if interrupt_bind(interrupt, note, 1).is_err() {
        return;
    }
    // A device with MSI-X sends nothing until the queue names a vector.
    // One that kept `0xffff` is left to the poll.
    // No vector until a request is actually waiting. Otherwise every completion
    // interrupts the copy that follows it.
    if queue_vector(regs, 0xffff) != 0xffff {
        return;
    }
    INTERRUPT.store(interrupt + 1, Relaxed);
    NOTIFY.store(note + 1, Relaxed);
    println!("block: the queue interrupt is the device's message");
}

fn wait_used(regs: &mut Mmio, at: usize, seen: u16, deadline: u64) -> bool {
    let start = clock();
    let note = NOTIFY.load(Relaxed);
    if read16_ram(at) != seen {
        fence(Acquire);
        return true;
    }
    // Recheck the index after the vector write has been read back. The
    // device may have completed between the fast path and that write.
    let armed = note != 0 && queue_vector(regs, 0) == 0;
    let done = nacre_blk::wait_for_used(
        || read16_ram(at) != seen,
        || {
            let now = clock();
            now >= deadline || now < start
        },
        || {
            if !armed {
                return false;
            }
            let check = deadline.min(clock().saturating_add(RECHECK_NS));
            let wake = wait_until(note - 1, 0, check);
            if wake.is_ok() {
                quiet();
            }
            matches!(wake, Ok(_) | Err(Error::TimedOut))
        },
    );
    if armed {
        let _ = queue_vector(regs, 0xffff);
        quiet();
    }
    if done {
        fence(Acquire);
    }
    done
}

fn region(index: usize, which: u64) -> Result<user::VirtioRegion, &'static str> {
    match pci_virtio(CONTROL, index, which) {
        Ok(Some(region)) => Ok(region),
        Ok(None) => Err("virtio-blk was refused before it was claimed"),
        Err(_) => Err("no device control"),
    }
}

fn mark_matches(mark: Mark, quality: u64) -> bool {
    let bits = quality
        & (abi::dma::quality::CONFINED | abi::dma::quality::WEAKER | abi::dma::quality::TRUSTED);
    match mark {
        Mark::Confined => bits == abi::dma::quality::CONFINED,
        Mark::Weaker => bits == abi::dma::quality::CONFINED | abi::dma::quality::WEAKER,
        Mark::Trusted => bits == abi::dma::quality::TRUSTED,
    }
}

/// How many device-configuration bytes an offered feature makes this driver read.
fn config_bytes(features: u64) -> usize {
    if features & CONFIG_WCE != 0 {
        WRITEBACK_AT + 1
    } else if features & BLK_SIZE != 0 {
        BLK_SIZE_AT + 4
    } else {
        0
    }
}

fn add(base: usize, offset: u64) -> Option<usize> {
    base.checked_add(usize::try_from(offset).ok()?)
}

fn map_bar(index: usize, bar: u8) -> Result<usize, &'static str> {
    let function = match pci_info(CONTROL, index, bar as usize) {
        Ok(Some(function)) => function,
        Ok(None) => return Err("virtio-blk lost its function"),
        Err(_) => return Err("no device control"),
    };
    let (base, pages) = function.bar;
    if base == 0 || pages == 0 {
        return Err("virtio-blk BAR was not measured");
    }
    let bytes = pages.checked_mul(PAGE).ok_or("virtio-blk BAR is too large")?;
    if bytes > BAR_STRIDE {
        return Err("virtio-blk BAR is too large");
    }
    let window = BARS.part(usize::from(bar) * BAR_STRIDE, bytes);
    let at = window.get();
    let memory = device_memory(CONTROL, base, pages).map_err(|_| "virtio-blk could not take its BAR")?;
    map(memory, window).map_err(|_| "virtio-blk could not map its BAR")?;
    Ok(at)
}

/// The common configuration, mapped uncached. A 64-bit field is two 32-bit
/// accesses, which is what virtio PCI requires of a 64-bit register.
struct Mmio {
    base: usize,
}

impl Regs for Mmio {
    fn read32(&self, offset: usize) -> u32 {
        // SAFETY: a 4-byte field of the common configuration. `base` is that
        // region, mapped uncached, and it starts 4-byte aligned.
        unsafe { ((self.base + offset) as *const u32).read_volatile() }
    }

    fn write32(&mut self, offset: usize, value: u32) {
        // SAFETY: as in `read32`.
        unsafe { ((self.base + offset) as *mut u32).write_volatile(value) }
    }

    fn read16(&self, offset: usize) -> u16 {
        // SAFETY: a 2-byte field of the common configuration, at a 2-byte
        // aligned offset of a 4-byte aligned region.
        unsafe { ((self.base + offset) as *const u16).read_volatile() }
    }

    fn write16(&mut self, offset: usize, value: u16) {
        // SAFETY: as in `read16`.
        unsafe { ((self.base + offset) as *mut u16).write_volatile(value) }
    }

    fn read8(&self, offset: usize) -> u8 {
        // SAFETY: one byte of the common configuration, mapped uncached at `base`.
        unsafe { ((self.base + offset) as *const u8).read_volatile() }
    }

    fn write8(&mut self, offset: usize, value: u8) {
        // SAFETY: as in `read8`.
        unsafe { ((self.base + offset) as *mut u8).write_volatile(value) }
    }

    fn read64(&self, offset: usize) -> u64 {
        let low = self.read32(offset);
        let high = self.read32(offset + 4);
        u64::from(low) | u64::from(high) << 32
    }

    fn write64(&mut self, offset: usize, value: u64) {
        self.write32(offset, value as u32);
        self.write32(offset + 4, (value >> 32) as u32);
    }
}

fn read32(at: usize) -> u32 {
    // SAFETY: a 4-byte field of the device configuration, mapped uncached at
    // `at`, or of the used ring in this program's queue. Both are 4-byte aligned.
    unsafe { (at as *const u32).read_volatile() }
}

fn write_at(at: usize, bytes: &[u8]) {
    // SAFETY: `bytes` are copied into this program's queue, mapped at `at`,
    // before the device is told the buffer is available.
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len()) }
}

fn write16_ram(at: usize, value: u16) {
    // SAFETY: a 2-byte field of the queue rings, mapped at `at`. The device
    // reads the available ring after the release fence that follows the
    // descriptor writes.
    unsafe { (at as *mut u16).write_volatile(value) }
}

fn read16_ram(at: usize) -> u16 {
    // SAFETY: the used ring's `idx`, mapped at `at`. The device writes it
    // when it finishes the request.
    unsafe { (at as *const u16).read_volatile() }
}

fn write16(at: usize, value: u16) {
    // SAFETY: a 2-byte notify register, mapped uncached at `at`, which is
    // 2-byte aligned.
    unsafe { (at as *mut u16).write_volatile(value) }
}

fn read8(at: usize) -> u8 {
    // SAFETY: one byte of the device configuration, mapped uncached at `at`, or of
    // this program's queue.
    unsafe { (at as *const u8).read_volatile() }
}

fn zero(at: usize, bytes: usize) {
    // SAFETY: `bytes` of this program's queue, mapped at `at`. The device
    // is not `DRIVER_OK`, so it is not using the queue yet.
    unsafe { core::ptr::write_bytes(at as *mut u8, 0, bytes) }
}

const _: () = assert!(user::mapping::apart(&[
    &[BARS, QUEUE_AT, CLIENT_AT],
    #[cfg(feature = "ramdisk-test")]
    ramdisk::SPOTS,
]));
