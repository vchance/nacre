//! One virtio-blk function (`docs/virtio-blk.md`). The test kernel's image
//! table is full at `boot::MAX_IMAGES`, 17. The kernel built with the
//! `block` feature carries this program and `store`, and the root task starts them.
//!
//! Regions `PCI_INFO` can name are checked before `PCI_CLAIM`. A missing
//! common, notify or device region is refused without spending the function.
//! The claim then maps the common and device BARs, reads the device
//! configuration, and brings up queue 0. It serves one session on the
//! endpoint in slot 1: `INFO`, `READ`, `WRITE` and `FLUSH`, one call each.
//! Where the machine remaps interrupts, queue 0 raises one message and the
//! driver waits for it. A request that is not done in two seconds still
//! retires the device.
#![no_std]
#![no_main]

use core::sync::atomic::AtomicU64;
use core::sync::atomic::Ordering::Relaxed;

use nacre_blk::{
    admit, answer, blocks_of, bring_up, decide, device_config, fail, features_of, info_record,
    info_words, max_queue, notify_at, notify_off, offered_features, queue_parts, queue_size,
    queue_vector,
    op, reply_of, request_chain, sector_of, virtqueue, Action, Info, Limits, Mark, Offer, Queue, Refuse, Regs,
    Status, AVAIL_IDX, AVAIL_RING, BAR_BYTES, BLK_SIZE, BLK_SIZE_AT, CONFIG_WCE, ID_BYTES,
    MAX_TRANSFER, S_IOERR, S_OK, S_UNSUPP, T_FLUSH, T_GET_ID, T_IN, T_OUT, USED_IDX, WRITEBACK_AT,
    BeforeClaim,
};
use user::{
    allocate, clock, create_notification, create_reply, delete, device_memory, dma_attach, dma_create,
    dma_map, dma_unmap, guarded, interrupt_ack, interrupt_bind, map, message, pci_claim, pci_info,
    pci_virtio, println, range_create, range_derive, range_info, receive, reply, slots, wait_until,
    BUDGET, Error, Message, NEVER, NO_SLOT,
};

user::program!(main);

/// The device control, the slot root lends.
const CONTROL: u64 = 0;
/// The endpoint a client calls. Root lends it.
const CLIENTS: u64 = 1;
/// One BAR is mapped here. The next BAR is 256 MiB on, so two do not meet.
const BARS: usize = 0x4000_5000_0000;
const BAR_STRIDE: usize = 256 << 20;
/// The queue, in this program and in the device's DMA space.
const QUEUE_AT: usize = 0x4000_5800_0000;
const QUEUE_IOVA: u64 = 0x1000_0000;
/// The client's buffer, past every BAR stride.
const CLIENT_AT: usize = 0x4000_c000_0000;
const CLIENT_IOVA: u64 = 0x2000_0000;
const PAGE: usize = 4096;
/// How long one read may take. The note leaves the number to the driver.
const PATIENCE_NS: u64 = 2_000_000_000;
// A device may sample the old vector before publishing the used entry.
// Bound the delay of a missing notification independently of device failure.
const RECHECK_NS: u64 = 1_000_000;

fn main(_argument: usize) {
    // The mark bits `decide` uses are `abi::dma::quality`.
    const _: () = assert!(abi::dma::quality::CONFINED == 1);
    const _: () = assert!(abi::dma::quality::WEAKER == 2);
    const _: () = assert!(abi::dma::quality::TRUSTED == 4);
    slots::reserve(CONTROL);
    slots::reserve(CLIENTS);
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
            BeforeClaim::Proceed(mark) => return bring(index, function.address, mark),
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

    let (function, claimed) = pci_claim(CONTROL, address).map_err(|_| "virtio-blk could not be claimed")?;
    let common_at = map_bar(index, common.bar)?;
    let common_regs = add(common_at, common.offset).ok_or("virtio-blk common configuration is out of its BAR")?;
    let mut regs = Mmio { base: common_regs };
    if !mark_matches(mark, claimed) {
        fail(&mut regs);
        return Err("virtio-blk mark changed at the claim");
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
    let Some((_, status_at)) = queue_parts(layout) else {
        fail(&mut regs);
        return Err("virtio-blk queue is not a size this driver can use");
    };
    // The identity sits after the status byte. Both are in this one page.
    let id_at = status_at + 1;
    if device.length < 8 {
        fail(&mut regs);
        return Err("virtio-blk device configuration does not cover its capacity");
    }
    if id_at + ID_BYTES > PAGE {
        fail(&mut regs);
        return Err("virtio-blk queue is not a size this driver can use");
    }
    let memory = allocate(1).map_err(|_| "virtio-blk could not allocate its queue")?;
    map(memory, QUEUE_AT).map_err(|_| "virtio-blk could not map its queue")?;
    zero(QUEUE_AT, PAGE);
    let space = dma_create(BUDGET).map_err(|_| "virtio-blk could not make a DMA space")?;
    dma_attach(space, function).map_err(|_| "virtio-blk could not attach its DMA space")?;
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
    let mut posted = 0u16;
    let id_addr = QUEUE_IOVA + id_at as u64;
    let mut identity = [0u8; ID_BYTES];
    match kick(
        &mut regs,
        notify_regs,
        layout,
        size,
        &mut posted,
        T_GET_ID,
        0,
        Some((id_addr, ID_BYTES as u32)),
        true,
    ) {
        Ok(S_OK) => {
            for (i, byte) in identity.iter_mut().enumerate() {
                *byte = read8(QUEUE_AT + id_at + i);
            }
        }
        Ok(_) => {}
        Err(()) => return Err("virtio-blk request timed out"),
    }
    let info = Info {
        logical: negotiated.logical,
        physical: negotiated.physical,
        blocks,
        max_transfer: MAX_TRANSFER,
        depth: size,
        volatile_cache: negotiated.volatile_cache,
        flush: negotiated.flush,
        fua: negotiated.fua,
        read_only: negotiated.read_only,
        writes_refused: negotiated.writes_refused(),
        mark: negotiated.mark,
        identity,
    };
    // A fault in the client's buffer is recovered. Without that, `INFO`
    // still answers in the four words and does not write the record.
    let guarded_copy = guarded::arm().is_ok();
    let root = range_create(BUDGET, 0, info.blocks, u64::from(!info.writes_refused))
        .map_err(|_| "virtio-blk could not name its range")?;
    let origin = range_info(root).map_err(|_| "virtio-blk could not read its range")?.origin;
    println!("block: serving");
    serve(regs, notify_regs, layout, size, space, info, posted, guarded_copy, root, origin)
}

/// The one session's buffer.
struct Session {
    bytes: u64,
    at: usize,
    /// The buffer capability. A later open drops it.
    slot: u64,
}

fn serve(
    mut regs: Mmio,
    notify: usize,
    layout: nacre_blk::Virtqueue,
    size: u16,
    space: u64,
    info: Info,
    mut posted: u16,
    guarded_copy: bool,
    root: u64,
    origin: u64,
) -> Result<(), &'static str> {
    let answer_slot = create_reply(BUDGET).map_err(|_| "virtio-blk could not make a reply")?;
    let mut session: Option<Session> = None;
    let mut gone = false;
    let mut range_start = 0u64;
    let mut range_blocks = info.blocks;
    let mut range_write = !info.writes_refused;
    loop {
        let incoming = match receive(CLIENTS, answer_slot, 1, NEVER) {
            Ok(incoming) => incoming,
            Err(_) => return Err("virtio-blk client endpoint is gone"),
        };
        let brought = incoming.message.slots[0];
        if !incoming.message.called() {
            drop_slot(brought);
            continue;
        }
        let asked = incoming.message.label;
        // A new client replaces the session, so the device can be used after
        // the program that opened it is gone.
        if asked == op::OPEN && session.is_some() {
            close_session(space, &mut session);
        }
        if asked == op::RANGE {
            drop_slot(brought);
            let (label, words, grant) = grant_range(root, incoming.message.words);
            finish(answer_slot, label, words, grant);
            continue;
        }
        let dropped = matches!(asked, op::READ | op::WRITE | op::FLUSH);
        let shift = if dropped {
            let found = presented(brought, origin);
            drop_slot(brought);
            match found {
                Ok(shift) => shift,
                Err(status) => {
                    let (label, words) = reply_of(status);
                    finish(answer_slot, label, words, None);
                    continue;
                }
            }
        } else {
            None
        };
        let mut limits = Limits {
            logical: info.logical,
            blocks: info.blocks,
            window: session.as_ref().map(|s| s.bytes).unwrap_or(0),
            writes_refused: info.writes_refused,
            flush: info.flush,
            open: session.is_some(),
            gone,
            range_start,
            range_blocks,
            range_write,
        };
        if let Some(view) = &shift {
            // The call's block is relative to the presented range.
            limits.range_start = 0;
            limits.range_blocks = view.blocks;
            limits.range_write = view.write;
        }
        let (label, words) = match admit(&limits, asked, incoming.message.words) {
            Err(status) => {
                if !dropped {
                    drop_slot(brought);
                }
                reply_of(status)
            }
            Ok(Action::Open { bytes }) => open_session(
                space,
                &mut session,
                brought,
                incoming.message.slots[1],
                bytes,
            ),
            Ok(Action::Info) => {
                drop_slot(brought);
                info_answer(&mut gone, &session, &info, guarded_copy)
            }
            Ok(Action::Read { block, sector, bytes }) => {
                let Some((sector, block)) = placed(&shift, block, sector, info.logical) else {
                    finish(answer_slot, answer::INVALID, [0; 4], None);
                    continue;
                };
                transfer(
                    &mut regs,
                    notify,
                    layout,
                    size,
                    &mut posted,
                    &mut gone,
                    &session,
                    T_IN,
                    sector,
                    bytes,
                    true,
                    block,
                )
            }
            Ok(Action::Write { block, sector, bytes }) => {
                let Some((sector, block)) = placed(&shift, block, sector, info.logical) else {
                    finish(answer_slot, answer::INVALID, [0; 4], None);
                    continue;
                };
                transfer(
                    &mut regs,
                    notify,
                    layout,
                    size,
                    &mut posted,
                    &mut gone,
                    &session,
                    T_OUT,
                    sector,
                    bytes,
                    false,
                    block,
                )
            }
            Ok(Action::Narrow { start, blocks, write }) => {
                drop_slot(brought);
                range_start = start;
                range_blocks = blocks;
                range_write = write;
                reply_of(Status::Ok)
            }
            Ok(Action::Flush) => {
                transfer(
                    &mut regs,
                    notify,
                    layout,
                    size,
                    &mut posted,
                    &mut gone,
                    &session,
                    T_FLUSH,
                    0,
                    0,
                    false,
                    0,
                )
            }
        };
        finish(answer_slot, label, words, None);
    }
}

/// A range the caller presented. Block numbers in the call are relative to `start`.
struct Presented {
    start: u64,
    blocks: u64,
    write: bool,
}

/// `Some` when the caller presented a range whose origin is `origin`.
fn presented(slot: u16, origin: u64) -> Result<Option<Presented>, Status> {
    if slot == NO_SLOT {
        return Ok(None);
    }
    match range_info(u64::from(slot)) {
        Ok(info) if info.origin == origin => Ok(Some(Presented {
            start: info.start,
            blocks: info.blocks,
            write: info.write,
        })),
        _ => Err(Status::Invalid),
    }
}

/// The sector to post, and the block a medium error names. A presented range
/// makes the caller's block relative.
fn placed(shift: &Option<Presented>, block: u64, sector: u64, logical: u32) -> Option<(u64, u64)> {
    match shift {
        Some(view) => {
            let absolute = view.start.checked_add(block)?;
            Some((sector_of(absolute, logical)?, block))
        }
        None => Some((sector, block)),
    }
}

fn grant_range(root: u64, words: [u64; 4]) -> (u32, [u64; 4], Option<u16>) {
    match range_derive(root, words[0], words[1], words[2]) {
        Ok(slot) => (answer::OK, [0; 4], Some(slot as u16)),
        Err(Error::NotPermitted) => (answer::READ_ONLY, [0; 4], None),
        Err(_) => (answer::INVALID, [0; 4], None),
    }
}

fn finish(answer_slot: u64, label: u32, words: [u64; 4], grant: Option<u16>) {
    let mut message = Message::new(label, words);
    if let Some(slot) = grant {
        message = message.with_capabilities(&[slot], true);
    }
    if reply(answer_slot, &message).is_err() {
        if let Some(slot) = grant {
            let _ = delete(u64::from(slot));
        }
    }
}

fn close_session(space: u64, session: &mut Option<Session>) {
    let Some(old) = session.take() else {
        return;
    };
    let _ = dma_unmap(space, CLIENT_IOVA);
    let _ = delete(old.slot);
}

fn open_session(
    space: u64,
    session: &mut Option<Session>,
    brought: u16,
    extra: u16,
    bytes: u64,
) -> (u32, [u64; 4]) {
    let slot = u64::from(brought);
    if brought == NO_SLOT || extra != NO_SLOT {
        drop_slot(brought);
        return reply_of(Status::Invalid);
    }
    if map(slot, CLIENT_AT).is_err() || dma_map(space, slot, CLIENT_IOVA, true).is_err() {
        let _ = delete(slot);
        return reply_of(Status::Invalid);
    }
    *session = Some(Session { bytes, at: CLIENT_AT, slot });
    reply_of(Status::Ok)
}

fn info_answer(
    gone: &mut bool,
    session: &Option<Session>,
    info: &Info,
    guarded_copy: bool,
) -> (u32, [u64; 4]) {
    let Some(session) = session else {
        return (answer::OK, info_words(info));
    };
    if !guarded_copy {
        return (answer::OK, info_words(info));
    }
    let record = info_record(info);
    // SAFETY: `session.at` is the client's buffer, mapped writable for this
    // session, and the record is its first bytes. The client may write those
    // bytes too. The copy is the guarded one, so a deleted buffer faults
    // here instead of ending the program.
    if unsafe { guarded::copy_out(&record, session.at as *mut u8) }.is_err() {
        *gone = true;
        return (answer::GONE, [0; 4]);
    }
    (answer::OK, info_words(info))
}

fn transfer(
    regs: &mut Mmio,
    notify: usize,
    layout: nacre_blk::Virtqueue,
    size: u16,
    posted: &mut u16,
    gone: &mut bool,
    session: &Option<Session>,
    kind: u32,
    sector: u64,
    bytes: u32,
    device_writes: bool,
    block: u64,
) -> (u32, [u64; 4]) {
    if *gone {
        return reply_of(Status::Gone);
    }
    let Some(session) = session else {
        return reply_of(Status::Invalid);
    };
    if bytes as u64 > session.bytes {
        return reply_of(Status::Invalid);
    }
    let data = if bytes == 0 { None } else { Some((CLIENT_IOVA, bytes)) };
    match kick(regs, notify, layout, size, posted, kind, sector, data, device_writes) {
        Ok(S_OK) => reply_of(Status::Ok),
        Ok(S_IOERR) => reply_of(Status::Medium(block)),
        Ok(S_UNSUPP) => reply_of(Status::Unsupported),
        Ok(_) => reply_of(Status::Invalid),
        Err(()) => {
            *gone = true;
            (answer::TIMEOUT, [0; 4])
        }
    }
}

fn kick(
    regs: &mut Mmio,
    notify: usize,
    layout: nacre_blk::Virtqueue,
    size: u16,
    posted: &mut u16,
    kind: u32,
    sector: u64,
    data: Option<(u64, u32)>,
    device_writes: bool,
) -> Result<u8, ()> {
    let Some(chain) = request_chain(layout, QUEUE_IOVA, kind, sector, data, device_writes) else {
        fail(regs);
        return Err(());
    };
    write_at(QUEUE_AT, &chain.descriptors[..chain.descriptor_bytes]);
    write_at(QUEUE_AT + chain.header_at, &chain.header);
    write8(QUEUE_AT + chain.status_at, 0xff);
    let avail = QUEUE_AT + layout.driver as usize;
    let index = usize::from(*posted % size);
    write16_ram(avail + AVAIL_RING + index * 2, 0);
    core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
    *posted = posted.wrapping_add(1);
    write16_ram(avail + AVAIL_IDX, *posted);
    write16(notify, 0);
    let used = QUEUE_AT + layout.device as usize + USED_IDX;
    if !wait_used(regs, used, *posted) {
        fail(regs);
        return Err(());
    }
    Ok(read8(QUEUE_AT + chain.status_at))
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

fn wait_used(regs: &mut Mmio, at: usize, want: u16) -> bool {
    let start = clock();
    let deadline = start.saturating_add(PATIENCE_NS);
    let note = NOTIFY.load(Relaxed);
    if read16_ram(at) == want {
        core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
        return true;
    }
    // Recheck the index after the vector write has been read back. The
    // device may have completed between the fast path and that write.
    let armed = note != 0 && queue_vector(regs, 0) == 0;
    let done = nacre_blk::wait_for_used(
        || read16_ram(at) == want,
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
        core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
    }
    done
}

fn drop_slot(slot: u16) {
    if slot != NO_SLOT {
        let _ = delete(u64::from(slot));
    }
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
    let at = BARS + usize::from(bar) * BAR_STRIDE;
    let memory = device_memory(CONTROL, base, pages).map_err(|_| "virtio-blk could not take its BAR")?;
    map(memory, at).map_err(|_| "virtio-blk could not map its BAR")?;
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
    // SAFETY: a 4-byte field of the device configuration, mapped uncached
    // at `at`, which is 4-byte aligned.
    unsafe { (at as *const u32).read_volatile() }
}

fn write_at(at: usize, bytes: &[u8]) {
    // SAFETY: `bytes` are copied into this program's queue, mapped at `at`,
    // before the device is told the buffer is available.
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len()) }
}

fn write8(at: usize, value: u8) {
    // SAFETY: one byte of this program's queue, mapped at `at`, before the
    // device is told the buffer is available.
    unsafe { (at as *mut u8).write_volatile(value) }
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
    // SAFETY: one byte of the device configuration, mapped uncached at `at`.
    unsafe { (at as *const u8).read_volatile() }
}

fn zero(at: usize, bytes: usize) {
    // SAFETY: `bytes` of this program's queue, mapped at `at`. The device
    // is not `DRIVER_OK`, so it is not using the queue yet.
    unsafe { core::ptr::write_bytes(at as *mut u8, 0, bytes) }
}
