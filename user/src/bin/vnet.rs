//! The virtio-net driver (`docs/design-network.md` section 4, stage N2).
//!
//! The root task claims the function and gives this program the function
//! (with `CONTROL` only), its one BAR and an endpoint, never the device
//! control (decision 5). The first call on the endpoint is the root task's,
//! with where the virtio structures are in the BAR.
//!
//! The driver resets the device before anything else (the firmware may have
//! left queues at physical addresses), negotiates only `VERSION_1`,
//! `ACCESS_PLATFORM`, `MAC`, `STATUS` and `MTU` (4.2), and confines the
//! device to four DMA windows: the two queues, the RX pool (device writes)
//! and the TX pool (device reads only). Every used-ring entry is copied out
//! once and checked (`nacre_virtio::net`); a device that breaks a rule is
//! reset, and retired after three resets in a minute (4.7).
//!
//! Frames cross to the stack on a `ring` ring with two pools, pool 0 for
//! RX and pool 1 for TX (4.4). `Driver` is the serving end. In stage N2 no
//! stack exists yet, so with `SELF_TEST` this program also runs the client
//! end in-process, over the same ring and pools, as a static 10.0.2.15
//! that asks for 10.0.2.2 by ARP, pings it, sends it a UDP datagram and
//! answers ARP for itself. The cross-domain `ATTACH` is stage N3's.
#![no_std]
#![no_main]

use core::sync::atomic::{fence, Ordering::{Acquire, Relaxed, Release, SeqCst}};

use nacre_net::{arp, ethernet, frame, icmp, ipv4, udp, Ipv4Addr, Mac};
use nacre_virtio::net::{
    self as vn, bits, config, drain, negotiate, rx_batch, Action, Backlog, Event, Misuse, Queue,
    Attaches, Resets, RxSink, Stall, Used, UsedRing, Violation, Wakes, BUFFER, HEADER, MAX_FRAME, MIN_FRAME,
    PER_WAKE, POLL_NS, RX, TX, TX_HEADER,
};
use nacre_virtio::{
    bring_up, config_vector, descriptor, fail, mark_of, max_queue, notify_at, notify_off,
    queue_size, queue_vector, reset, status, virtqueue, Mark, Queue as Placed, Regs, Virtqueue,
    BAR_BYTES, DESC_WRITE,
};
use ring::{Bell, Client, Descriptor, Pools, Region, Server, Word};
use user::link::vnet::{
    ATTACH, BAD, BAR, COMPLETE, CONFIG, FUNCTION, GONE, LINK, NO_ISR, OK, PAGES_SHIFT, POOL_PAGES,
    RING_PAGES, RX_DONE, RX_POST, SELF_TEST, SERVICE, SHUTDOWN, SUBMIT, TX as OP_TX, TX_DONE,
};
use user::link::net::VNET_BADGE;
use user::rights::SIGNAL;
use user::{
    allocate, clock, create_notification, create_reply, delete, derive, dma_attach, dma_create, dma_info, dma_map, dma_unmap,
    guarded, interrupt_ack, interrupt_bind, map, map_with_notice, message, println, receive, reply, signal, slots,
    wait_until, Error, Message, BUDGET, NO_SLOT,
};

user::program!(main);

const PAGE: usize = 4096;
/// Where things are mapped in this program, and where the device sees them.
const BAR_AT: usize = 0x4000_5000_0000;
const RXQ_AT: usize = 0x4000_5800_0000;
const TXQ_AT: usize = 0x4000_5801_0000;
// The BAR is mapped at `BAR_AT`; the queue windows start `MAX_BAR` after it.
const _: () = assert!(RXQ_AT - BAR_AT == vn::MAX_BAR);
const RING_AT: usize = 0x4000_6000_0000;
const RX_POOL_AT: usize = 0x4000_6100_0000;
const TX_POOL_AT: usize = 0x4000_6200_0000;
const RXQ_IOVA: u64 = 0x1000_0000;
const TXQ_IOVA: u64 = 0x1001_0000;
const RX_POOL_IOVA: u64 = 0x2000_0000;
const TX_POOL_IOVA: u64 = 0x3000_0000;
/// How long the root task's hand-over may take to arrive.
const HAND_OVER_NS: u64 = 10_000_000_000;
/// The self-test's whole run.
const TEST_NS: u64 = 30_000_000_000;
/// With one, it still wakes this often for its timers.
const TICK_NS: u64 = 20_000_000;
/// How long the stack may take to send `ATTACH` after the hand-over.
const ATTACH_NS: u64 = 30_000_000_000;
/// The driver's notification: bit 0 the device's message, bit 1 the stack's
/// doorbell (the cap the stack is given), bit 2 the unmap notice of the
/// stack's ring memory (4.6).
const BIT_DOORBELL: u64 = 2;
const BIT_UNMAP: u64 = 4;
/// How long a faulted ring access waits for the unmap notice that explains it.
const UNMAP_GRACE_NS: u64 = 1_000_000_000;
/// What the stack's own notification is signalled with when the driver has
/// posted completions (the badge on the cap the stack passes).
const WAKE_ALL: u64 = 7;
/// The link state is read this often (4.2: 1 Hz).
const LINK_NS: u64 = 1_000_000_000;
/// `VIRTQ_AVAIL_F_NO_INTERRUPT`: TX completions are reclaimed on other wakes.
const NO_INTERRUPT: u16 = 1;
const NO_VECTOR: u16 = 0xffff;
/// Where the kernel stops reporting a fault storm (`docs/iommu.md` 11.6).
const FAULT_LIMIT: u64 = 1024;

fn main(argument: usize) {
    for slot in [FUNCTION, BAR, SERVICE] {
        slots::reserve(slot);
    }
    match run(argument as u64) {
        Ok(()) => println!("vnet: stopped"),
        Err(what) => println!("vnet: {what}"),
    }
}

/// One virtio structure in the BAR.
#[derive(Clone, Copy)]
struct Part {
    offset: usize,
    length: usize,
}

impl Part {
    fn of(word: u64) -> Part {
        Part { offset: (word & 0xffff_ffff) as usize, length: (word >> 32) as usize }
    }

    fn fits(&self, bar: usize, align: usize, least: usize) -> bool {
        self.offset % align == 0
            && self.length >= least
            && self.offset.checked_add(self.length).is_some_and(|end| end <= bar)
    }
}

/// What the root task said, checked against the BAR's size.
struct Layout {
    common: Part,
    notify: Part,
    device: Part,
    isr: Option<usize>,
    multiplier: u64,
}

/// Takes the root task's hand-over call. Only an unbadged call counts: the
/// stack's copy of the endpoint will carry a badge (4.4).
fn hand_over(bar_bytes: usize) -> Result<Layout, &'static str> {
    let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
    let deadline = clock().saturating_add(HAND_OVER_NS);
    // A call that is not the root task's `CONFIG` (a stack that survived the
    // end of the last driver and attached to this one before it was
    // configured, `docs/restart-w1.md`) is refused and does not cost this
    // driver its start: it keeps waiting for the hand-over. Its capabilities
    // are deleted.
    let (got, layout) = loop {
        let got = receive(SERVICE, answer, 4, deadline).map_err(|_| "no hand-over from the root task")?;
        if got.badge != 0 || got.message.label != CONFIG {
            println!("vnet: refused a call before the hand-over");
            let _ = reply(answer, &Message::new(BAD, [0; 4]));
            for raw in got.message.slots.iter().filter(|&&raw| raw != NO_SLOT) {
                let _ = delete(u64::from(*raw));
            }
            continue;
        }
        let w = got.message.words;
        break (
            got,
            Layout {
                common: Part::of(w[0]),
                notify: Part::of(w[1]),
                device: Part::of(w[2]),
                isr: (w[3] & 0xffff_ffff != NO_ISR).then_some((w[3] & 0xffff_ffff) as usize),
                multiplier: w[3] >> 32,
            },
        );
    };
    let _ = got;
    let good = layout.common.fits(bar_bytes, 4, BAR_BYTES)
        && layout.notify.fits(bar_bytes, 2, 2)
        && layout.device.fits(bar_bytes, 4, vn::config_bytes(0))
        && layout.isr.is_none_or(|at| at < bar_bytes);
    let _ = reply(answer, &Message::new(if good { OK } else { BAD }, [0; 4]));
    if good { Ok(layout) } else { Err("the hand-over does not fit the BAR") }
}

fn run(argument: u64) -> Result<(), &'static str> {
    let pages = (argument >> PAGES_SHIFT) as usize;
    let bar_bytes = pages.checked_mul(PAGE).ok_or("the BAR is too large")?;
    // The queue windows start 128 MiB after the BAR: a larger BAR would be
    // mapped over them. Refused before anything is mapped.
    if !vn::bar_fits(bar_bytes) {
        return Err("the BAR is empty or larger than 128 MiB; refused");
    }
    let layout = hand_over(bar_bytes)?;
    map(BAR, BAR_AT).map_err(|_| "could not map the BAR")?;
    // SAFETY: `BAR` is the device's BAR, `bar_bytes` long (checked by the root
    // task against the function and by `bar_fits`), mapped at `BAR_AT` just
    // above, uncached, and not unmapped while this program runs.
    let bar = unsafe { Mapped::new(BAR_AT, bar_bytes) };
    let mut regs = Mmio { window: bar.part(layout.common.offset, layout.common.length) };
    // The mark now, from the kernel, not from the root task.
    let (quality, _, _) = dma_info(FUNCTION).map_err(|_| "no function")?;
    let mark = match mark_of(quality) {
        Some(mark @ (Mark::Confined | Mark::Weaker)) => mark,
        _ => {
            fail(&mut regs);
            return Err("virtio-net is not confined; refused");
        }
    };
    // 4.1 step 3: whatever the firmware left running stops here, before
    // bus mastering is on (`DMA_ATTACH`). A device that never finishes its
    // reset is not used.
    let before = status(&regs);
    if !reset_within(&mut regs) {
        fail(&mut regs);
        return Err("virtio-net did not finish its reset; retired");
    }
    println!("vnet: device status at the hand-over was {before:#x}; reset");

    let rx_size = queue_size(max_queue(&mut regs, RX), vn::QUEUE).ok_or("virtio-net RX queue unusable")?;
    let tx_size = queue_size(max_queue(&mut regs, TX), vn::QUEUE).ok_or("virtio-net TX queue unusable")?;
    let rx_layout = virtqueue(rx_size).ok_or("virtio-net RX queue unusable")?;
    let tx_layout = virtqueue(tx_size).ok_or("virtio-net TX queue unusable")?;

    // The two queues, one memory object each, read and write (4.3).
    let space = dma_create(BUDGET).map_err(|_| "could not make a DMA space")?;
    let (rxq, rxq_map) = queue_memory(rx_layout, RXQ_AT)?;
    let (txq, txq_map) = queue_memory(tx_layout, TXQ_AT)?;
    dma_attach(space, FUNCTION).map_err(|_| "could not attach the DMA space")?;
    dma_map(space, rxq, RXQ_IOVA, true).map_err(|_| "could not map the RX queue for the device")?;
    dma_map(space, txq, TXQ_IOVA, true).map_err(|_| "could not map the TX queue for the device")?;

    guarded::arm().map_err(|_| "no recovery range")?;
    let queues = [
        Placed { desc: RXQ_IOVA + rx_layout.desc, driver: RXQ_IOVA + rx_layout.driver, device: RXQ_IOVA + rx_layout.device, size: rx_size },
        Placed { desc: TXQ_IOVA + tx_layout.desc, driver: TXQ_IOVA + tx_layout.driver, device: TXQ_IOVA + tx_layout.device, size: tx_size },
    ];
    let fixed = Fixed {
        layout,
        common: regs.window,
        bar,
        mark,
        space,
        rxq_map,
        txq_map,
        rx_size,
        tx_size,
        rx_layout,
        tx_layout,
        queues,
        interrupt: core::cell::Cell::new(None),
    };
    // One round for the self-test; in service mode one for each `ATTACH`: a
    // stack that ends (its memory gone) leaves the device reset and the
    // driver waiting for the next one (4.7, stage N6).
    let selftest = argument & SELF_TEST != 0;
    let mut attaches = Attaches::default();
    loop {
        match cycle(&fixed, selftest, &mut attaches)? {
            Next::Again => {}
            Next::Done => return Ok(()),
        }
    }
}

/// What is left to do after one round.
enum Next {
    /// The stack ended; wait for the next `ATTACH`.
    Again,
    /// Nothing more: the self-test is over, or the root task said to stop.
    Done,
}

/// What lives from the hand-over to the end of the program: the device's
/// windows, its DMA space with the two queues mapped, and their sizes.
struct Fixed {
    layout: Layout,
    common: Mapped,
    bar: Mapped,
    mark: Mark,
    space: u64,
    rxq_map: Mapped,
    txq_map: Mapped,
    rx_size: u16,
    tx_size: u16,
    rx_layout: Virtqueue,
    tx_layout: Virtqueue,
    queues: [Placed; 2],
    /// The message interrupt, made once (a machine has 63 message lines in
    /// all) and bound to each round's notification.
    interrupt: core::cell::Cell<Option<u64>>,
}

/// The capabilities one stack's `ATTACH` brought, to be deleted at the end
/// of its round (deleting them removes whatever is still mapped from them).
struct Lent {
    answer: u64,
    ring: u64,
    rx: u64,
    tx: u64,
    bell: u64,
}

/// One round: bring the device up on the pools and ring of one stack (the
/// self-test's own, or those an `ATTACH` brought), serve it, and, when the
/// stack's memory has gone, leave the device reset, the pools unmapped from
/// the device and from this program, and every capability the stack gave
/// deleted.
fn cycle(fixed: &Fixed, selftest: bool, attaches: &mut Attaches) -> Result<Next, &'static str> {
    let Fixed { layout, bar, mark, space, rxq_map, txq_map, rx_size, tx_size, rx_layout, tx_layout, queues, common, .. } = fixed;
    let (bar, mark, space, rxq_map, txq_map, rx_size, tx_size, rx_layout, tx_layout, queues) =
        (*bar, *mark, *space, *rxq_map, *txq_map, *rx_size, *tx_size, *rx_layout, *tx_layout, *queues);
    let mut regs = Mmio { window: *common };
    // The device is reset (at the hand-over, or at the end of the last round)
    // and uses neither queue: start from zeroes, as `recover` does.
    rxq_map.zero(0, rx_layout.bytes);
    txq_map.zero(0, tx_layout.bytes);
    let rx_queue = Queue::new(rx_size).ok_or("virtio-net RX queue unusable")?;
    let tx_queue = Queue::new(tx_size).ok_or("virtio-net TX queue unusable")?;

    // The pools and the ring. With the self-test they are this program's own;
    // otherwise the stack (`net`) allocates them and passes them with
    // `ATTACH` (4.4), and the driver maps what it is given.
    let note = create_notification(BUDGET).map_err(|_| "no notification")?;
    let mut stack_bell = None;
    let mut attach_answer = None;
    let mut lent = None;
    let (ring_memory, rx_pool, tx_pool) = if selftest {
        let ring_memory = allocate(RING_PAGES).map_err(|_| "could not allocate the ring")?;
        map(ring_memory, RING_AT).map_err(|_| "could not map the ring")?;
        let rx_pool = allocate(POOL_PAGES).map_err(|_| "could not allocate the RX pool")?;
        let tx_pool = allocate(POOL_PAGES).map_err(|_| "could not allocate the TX pool")?;
        map(rx_pool, RX_POOL_AT).map_err(|_| "could not map the RX pool")?;
        map(tx_pool, TX_POOL_AT).map_err(|_| "could not map the TX pool")?;
        (ring_memory, rx_pool, tx_pool)
    } else {
        let attach = wait_attach(note, attaches).map_err(|what| {
            fail(&mut regs);
            what
        })?;
        let Some((answer, caps, bell)) = attach else {
            // The root task asked to stop: the device is already reset.
            let _ = delete(note);
            return Ok(Next::Done);
        };
        stack_bell = Some(bell);
        attach_answer = Some(answer);
        lent = Some(Lent { answer, ring: caps.0, rx: caps.1, tx: caps.2, bell });
        caps
    };
    dma_map(space, rx_pool, RX_POOL_IOVA, true).map_err(|_| "could not map the RX pool for the device")?;
    // The device only reads what is sent (3, the device row).
    dma_map(space, tx_pool, TX_POOL_IOVA, false).map_err(|_| "could not map the TX pool for the device")?;
    let _ = ring_memory;

    // The offer is seen once, by `bring_up`, and the bits it wrote come back:
    // no second read of what the device offers.
    let mut offered = 0;
    let features = bring_up(
        &mut regs,
        |seen| {
            offered = seen;
            negotiate(mark, seen)
        },
        &queues,
    )
    .map_err(|_| "virtio-net was refused after the claim")?;
    let mut bytes = [0u8; 12];
    let need = vn::config_bytes(features);
    if layout.device.length < need {
        fail(&mut regs);
        return Err("virtio-net device configuration is too short");
    }
    for (k, byte) in bytes[..need].iter_mut().enumerate() {
        *byte = bar.read8(layout.device.offset + k);
    }
    let Ok(device) = config(features, &bytes[..need]) else {
        fail(&mut regs);
        return Err("virtio-net configuration refused (MAC or MTU)");
    };
    let notify = |regs: &mut Mmio, queue| {
        notify_at(notify_off(regs, queue), layout.multiplier, layout.notify.length as u64)
            .map(|at| layout.notify.offset + at as usize)
    };
    let (Some(notify_rx), Some(notify_tx)) = (notify(&mut regs, RX), notify(&mut regs, TX)) else {
        fail(&mut regs);
        return Err("virtio-net notify region does not cover both queues");
    };
    let m = device.mac;
    println!(
        "vnet: virtio-net {}, MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}, features {features:#x} of {offered:#x}, link {}",
        if mark == Mark::Confined { "CONFINED" } else { "WEAKER" },
        m[0], m[1], m[2], m[3], m[4], m[5],
        match device.link_up { Some(true) => "up", Some(false) => "down", None => "unknown" },
    );

    // SAFETY: each address is a memory object this program allocated (the
    // self-test) or was lent (a stack's), mapped above with that many pages,
    // and kept mapped until the end of this round, or until the stack's
    // memory goes, which `guarded::arm` (in `run`) turns into an error, not a
    // fault. The ring is shared only with the in-process client end of the
    // self-test or with the stack; the RX pool is also written by the device
    // through its DMA window and the TX pool is also read by it, which is why
    // the ring crate copies each byte out once and treats everything in them
    // as hostile.
    let (region, rx_region, tx_region) = unsafe {
        (
            Region::new(RING_AT as *mut u8, RING_PAGES * PAGE).map_err(|_| "ring region")?,
            Region::new(RX_POOL_AT as *mut u8, POOL_PAGES * PAGE).map_err(|_| "RX pool region")?,
            Region::new(TX_POOL_AT as *mut u8, POOL_PAGES * PAGE).map_err(|_| "TX pool region")?,
        )
    };
    // The self-test lays the ring out itself; a stack's was laid out by the
    // stack, and `Server::attach` checks its header like any peer's.
    if selftest {
        ring::init(region, SUBMIT, COMPLETE).map_err(|_| "could not lay out the ring")?;
    }
    let server = Server::attach(region, NoBell(stack_bell), 0).map_err(|_| "the stack's ring is not a ring")?;
    let mut driver = Driver {
        ring_region: region,
        regs,
        bar,
        rxq: rxq_map,
        txq: txq_map,
        queues,
        notify_rx,
        notify_tx,
        isr: layout.isr,
        device_config: layout.device.offset,
        mac: device.mac,
        features,
        mark,
        rx: rx_queue,
        tx: tx_queue,
        rx_layout,
        tx_layout,
        server,
        pools: Pools::new(Some(rx_region), Some(tx_region)),
        rx_tag: [0; 256],
        tx_tag: [0; 256],
        tx_len: [0; 256],
        requeue: [0; 4],
        link_up: device.link_up.unwrap_or(true),
        link_checked: 0,
        resets: Resets::default(),
        stall: Stall::default(),
        interrupt: fixed.interrupt.get(),
        note,
        counts: Counts::default(),
        gone: false,
        tx_progress: false,
        faults: 0,
        backlog: Backlog::default(),
        wakes: Wakes::default(),
        #[cfg(feature = "net-crash-test")]
        alarm: Default::default(),
    };
    driver.arm();
    if driver.interrupt.is_some() {
        fixed.interrupt.set(driver.interrupt);
    }
    driver.backlog.link();
    driver.flush().map_err(|_| "the ring broke")?;
    let outcome = if selftest {
        let client = Client::attach(region, NoBell(None), 0).map_err(|_| "could not join the ring")?;
        let mut test = Responder::new(client, Pools::new(Some(rx_region), Some(tx_region)), Mac(device.mac));
        let outcome = self_test(&mut driver, &mut test);
        test.report();
        outcome
    } else {
        let answer = attach_answer.take().ok_or("no ATTACH to answer")?;
        let doorbell = derive(note, SIGNAL, BIT_DOORBELL).map_err(|_| "no doorbell")?;
        let mut mac_and_link = Message::new(OK, [vn::mac_word(driver.mac), u64::from(driver.link_up), 0, 0]);
        mac_and_link.slots[0] = doorbell as u16;
        mac_and_link.flags |= user::flags::MOVE;
        if reply(answer, &mac_and_link).is_err() {
            println!("vnet: the stack did not take the doorbell");
        }
        println!("vnet: the stack is attached");
        serve_stack(&mut driver)
    };
    // Stop the device before its windows go with this program, or with the stack's memory.
    let stopped = reset_within(&mut driver.regs);
    let c = driver.counts;
    let faults = dma_info(FUNCTION).map_or(u64::MAX, |(_, faults, _)| faults);
    println!(
        "vnet: {} frames received, {} sent, {} runts, {} resets, {} message interrupts, {} DMA faults",
        c.received, c.sent, c.runts, driver.resets.total(), c.interrupts, faults
    );
    println!("vnet: device {} at the end", if stopped { "reset" } else { "did not reset" });
    let Some(lent) = lent else { return outcome.map(|()| Next::Done) };
    // A stack's round is over. Its pools leave the device's view, and every
    // capability it lent goes (the windows with them), so the next `ATTACH`
    // finds the addresses free. A device that did not reset is not used again.
    drop(driver);
    let _ = dma_unmap(space, RX_POOL_IOVA);
    let _ = dma_unmap(space, TX_POOL_IOVA);
    for slot in [lent.ring, lent.rx, lent.tx, lent.bell, lent.answer, note] {
        let _ = delete(slot);
    }
    if !stopped {
        return Err("virtio-net did not finish its reset; retired");
    }
    // A stack's doing (it broke the protocol, or its ring faulted and no end
    // followed) is not the device's: wait for the next one.
    match outcome {
        Ok(()) | Err(STACK_BROKE | RING_BROKE) => Ok(Next::Again),
        Err(other) => Err(other),
    }
}

fn reset_within(regs: &mut Mmio) -> bool {
    let give_up = clock().saturating_add(vn::RESET_PATIENCE_NS);
    reset(regs, || clock() > give_up)
}

/// One queue's memory: allocated, mapped here and zeroed.
fn queue_memory(layout: Virtqueue, at: usize) -> Result<(u64, Mapped), &'static str> {
    let pages = layout.bytes.div_ceil(PAGE);
    let memory = allocate(pages).map_err(|_| "could not allocate a queue")?;
    map(memory, at).map_err(|_| "could not map a queue")?;
    // SAFETY: `memory` is `pages` pages, mapped writable at `at` just above and
    // kept mapped until this program ends. The device reaches it only once
    // `dma_map` gives it a window, after this zeroing.
    let mapped = unsafe { Mapped::new(at, pages * PAGE) };
    mapped.zero(0, pages * PAGE);
    Ok((memory, mapped))
}

/// The ring's two ends live in one thread here, so neither ever sleeps on
/// the other: only the non-blocking calls are used.
/// With the stack in another program, its doorbell is a signal capability;
/// with the self-test in this one there is nobody to wake.
struct NoBell(Option<u64>);

impl Bell for NoBell {
    type Error = ();
    fn wait(&mut self) -> Result<(), ()> {
        Ok(())
    }
    fn signal(&mut self) -> Result<(), ()> {
        match self.0 {
            Some(bell) => signal(bell).map_err(drop),
            None => Ok(()),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Counts {
    received: u64,
    /// Frames the stack's completion ring had no room for.
    dropped: u64,
    sent: u64,
    runts: u64,
    interrupts: u64,
}

/// Why the driver stopped serving.
enum Stop {
    /// The device broke a rule and may not be reset again, or did not
    /// finish a reset: retired (4.7).
    Retired(&'static str),
    /// The stack broke the ring protocol (4.4).
    Stack(Misuse),
    /// The ring itself is unusable.
    Ring,
}

/// The serving end: device on one side, the stack's ring on the other.
struct Driver {
    /// The ring's memory, for the driver's wake flag.
    ring_region: Region,
    regs: Mmio,
    /// The BAR, the RX queue's memory and the TX queue's memory.
    bar: Mapped,
    rxq: Mapped,
    txq: Mapped,
    queues: [Placed; 2],
    /// Offsets into the BAR.
    notify_rx: usize,
    notify_tx: usize,
    isr: Option<usize>,
    device_config: usize,
    /// The MAC `config` validated at bring-up: what `LINK` always says.
    mac: [u8; 6],
    features: u64,
    mark: Mark,
    rx: Queue,
    tx: Queue,
    rx_layout: Virtqueue,
    tx_layout: Virtqueue,
    server: Server<NoBell>,
    pools: Pools,
    /// The stack's tags, echoed in completions.
    rx_tag: [u64; 256],
    tx_tag: [u64; 256],
    /// Bytes given with each TX buffer: the most the device may report.
    tx_len: [u32; 256],
    /// RX buffers that are the device's by the protocol but were taken back
    /// from it (runts, and the one that broke a rule): given again.
    requeue: [u64; 4],
    link_up: bool,
    link_checked: u64,
    resets: Resets,
    stall: Stall,
    /// The message interrupt, when the machine remaps interrupts.
    interrupt: Option<u64>,
    note: u64,
    counts: Counts,
    gone: bool,
    /// The last look took TX completions.
    tx_progress: bool,
    /// DMA faults the kernel had counted at the last look.
    faults: u64,
    /// Completions the stack's ring had no room for yet.
    backlog: Backlog,
    /// Wakes that found no work: a storm of them masks the interrupt.
    wakes: Wakes,
    #[cfg(feature = "net-crash-test")]
    alarm: user::crashtest::Alarm,
}

/// The used ring of one queue, read in place. Each call is one read.
struct UsedAt {
    queue: Mapped,
    /// Offset of the used ring in the queue's memory.
    at: usize,
}

impl UsedRing for UsedAt {
    fn idx(&self) -> u16 {
        let idx = self.queue.read16(self.at + 2);
        // The entries the index covers are read after it.
        fence(Acquire);
        idx
    }

    fn entry(&self, slot: u16) -> (u32, u32) {
        let at = self.at + 4 + 8 * usize::from(slot);
        (self.queue.read32(at), self.queue.read32(at + 4))
    }
}

/// Stops a wake's sink from borrowing the whole driver: the RX queue is
/// borrowed apart, the rest of what a frame needs is here.
struct RxSide<'a> {
    pools: &'a Pools,
    server: &'a mut Server<NoBell>,
    rx_tag: &'a [u64; 256],
    counts: &'a mut Counts,
    rxq: Mapped,
    avail: usize,
    /// The completion ring failed (not merely full).
    broken: bool,
}

impl RxSink for RxSide<'_> {
    fn header(&mut self, id: u16) -> Option<[u8; HEADER]> {
        let mut header = [0u8; HEADER];
        let probe = Descriptor { pool: 0, offset: u64::from(id) * BUFFER as u64, length: HEADER as u32, ..Descriptor::default() };
        // The stack's pool gone from under the driver reads as a violation of
        // nobody's: the buffer is not passed on.
        self.pools.copy_out(&probe, &mut header).ok().map(|_| header)
    }

    fn frame(&mut self, used: Used, length: usize) -> bool {
        let d = Descriptor {
            opcode: RX_DONE,
            tag: self.rx_tag[usize::from(used.id)],
            pool: 0,
            // The buffer's start (its 12-byte header first) and the frame's
            // bytes after the header: the stack reads `offset + HEADER`.
            length: length as u32,
            offset: u64::from(used.id) * BUFFER as u64,
            ..Descriptor::default()
        };
        match self.server.try_post(&d) {
            Ok(true) => {
                self.counts.received += 1;
                true
            }
            // No room: the stack is not taking completions. The frame is
            // dropped, and not counted as received.
            Ok(false) => {
                self.counts.dropped += 1;
                false
            }
            Err(_) => {
                self.broken = true;
                false
            }
        }
    }

    fn runt(&mut self) {
        self.counts.runts += 1;
    }

    fn republish(&mut self, id: u16, at: u16, idx: u16) {
        let address = RX_POOL_IOVA + u64::from(id) * BUFFER as u64;
        self.rxq.write_bytes(16 * usize::from(id), &descriptor(address, BUFFER as u32, DESC_WRITE, 0));
        publish(self.rxq, self.avail, at, id, idx);
    }
}

impl Driver {
    /// RX on vector 0 with the message (4.6); TX and configuration changes
    /// raise nothing. Without a message the driver polls.
    fn arm(&mut self) {
        config_vector(&mut self.regs, NO_VECTOR);
        // 4.6: TX has no vector either; its completions are reclaimed on
        // other wakes (`NO_INTERRUPT`).
        queue_vector(&mut self.regs, TX, NO_VECTOR);
        self.txq.write16(self.tx_layout.driver as usize, NO_INTERRUPT);
        // Made once; every round (and every reset) binds it to the current
        // notification, which also unmasks it.
        let interrupt = match self.interrupt {
            Some(interrupt) => interrupt,
            None => match message(FUNCTION) {
                Ok(interrupt) => interrupt,
                Err(_) => {
                    println!("vnet: no message interrupt; polling every millisecond");
                    return;
                }
            },
        };
        if interrupt_bind(interrupt, self.note, 1).is_err() {
            self.interrupt = None;
            println!("vnet: could not bind the message interrupt; polling every millisecond");
            return;
        }
        self.interrupt = Some(interrupt);
        if queue_vector(&mut self.regs, RX, 0) != 0 {
            self.interrupt = None;
            println!("vnet: the device kept no vector; polling every millisecond");
        } else if self.resets.total() == 0 {
            println!("vnet: the RX interrupt is the device's message");
        }
    }

    /// Reads the ISR, and unmasks the message (as `block` does) unless a
    /// storm of wakes has the driver polling it masked.
    fn quiet(&self) {
        if let Some(isr) = self.isr {
            let _ = self.bar.read8(isr);
        }
        if !self.wakes.polling()
            && let Some(interrupt) = self.interrupt
        {
            let _ = interrupt_ack(interrupt);
        }
    }

    /// After a pass of the loop (4.6): whether an interrupt woke it and
    /// whether it did anything. Many wakes with nothing to do mask the
    /// interrupt and poll with back-off; the first progress unmasks it.
    fn pace(&mut self, woke: bool, progress: bool) -> Action {
        let action = self.wakes.observe(woke, progress);
        if action == Action::Unmask
            && let Some(interrupt) = self.interrupt
        {
            let _ = interrupt_ack(interrupt);
        }
        action
    }

    /// Posts what the stack is owed and the ring had no room for. A ring
    /// that is merely full is not an error: the rest stays owed.
    fn flush(&mut self) -> Result<(), Stop> {
        if self.backlog.is_empty() {
            return Ok(());
        }
        let mut broken = false;
        let (server, tx_tag) = (&mut self.server, &self.tx_tag);
        self.backlog.flush(|event| {
            let d = match event {
                Event::TxDone(id) => Descriptor {
                    opcode: TX_DONE,
                    tag: tx_tag[usize::from(id)],
                    pool: 1,
                    offset: u64::from(id) * BUFFER as u64,
                    ..Descriptor::default()
                },
                Event::Link => Descriptor {
                    opcode: LINK,
                    inline: [u64::from(self.link_up), vn::mac_word(self.mac), self.resets.total(), 0],
                    ..Descriptor::default()
                },
                Event::Gone => Descriptor { opcode: GONE, ..Descriptor::default() },
            };
            match server.try_post(&d) {
                Ok(posted) => posted,
                Err(_) => {
                    broken = true;
                    false
                }
            }
        });
        if broken { Err(Stop::Ring) } else { Ok(()) }
    }

    fn give_rx(&mut self, id: u16) -> Result<(), Misuse> {
        let (at, idx) = self.rx.give(id)?;
        let address = RX_POOL_IOVA + u64::from(id) * BUFFER as u64;
        self.rxq.write_bytes(16 * usize::from(id), &descriptor(address, BUFFER as u32, DESC_WRITE, 0));
        publish(self.rxq, self.rx_layout.driver as usize, at, id, idx);
        Ok(())
    }

    fn give_tx(&mut self, id: u16, len: u32) -> Result<(), Misuse> {
        let (at, idx) = self.tx.give(id)?;
        let address = TX_POOL_IOVA + u64::from(id) * BUFFER as u64;
        self.tx_len[usize::from(id)] = len;
        self.txq.write_bytes(16 * usize::from(id), &descriptor(address, len, 0, 0));
        publish(self.txq, self.tx_layout.driver as usize, at, id, idx);
        Ok(())
    }

    /// Takes at most `PER_WAKE` descriptors from the stack and gives their
    /// buffers to the device after the checks of 4.4. Whether any came.
    fn serve(&mut self) -> Result<bool, Stop> {
        let (mut rx, mut tx) = (false, false);
        for _ in 0..PER_WAKE {
            let d = match self.server.try_receive() {
                Ok(Some(d)) => d,
                Ok(None) => break,
                Err(_) => return Err(Stop::Ring),
            };
            match d.opcode {
                RX_POST => {
                    let pool = self.pools.get(0).map_err(|_| Stop::Ring)?.len();
                    let id = self.rx.check(pool, d.offset, d.length, BUFFER as u32..=BUFFER as u32);
                    let id = id.and_then(|id| if d.pool == 0 { Ok(id) } else { Err(Misuse::Offset) });
                    let id = id.map_err(Stop::Stack)?;
                    self.rx_tag[usize::from(id)] = d.tag;
                    self.give_rx(id).map_err(Stop::Stack)?;
                    rx = true;
                }
                OP_TX => {
                    let pool = self.pools.get(1).map_err(|_| Stop::Ring)?.len();
                    let lengths = (HEADER + MIN_FRAME) as u32..=(HEADER + MAX_FRAME) as u32;
                    let id = self.tx.check(pool, d.offset, d.length, lengths);
                    let id = id.and_then(|id| if d.pool == 1 { Ok(id) } else { Err(Misuse::Offset) });
                    let id = id.map_err(Stop::Stack)?;
                    // The stack checks its own header; so does the driver,
                    // since the device reads what is in the buffer.
                    let mut header = [0u8; HEADER];
                    let probe = Descriptor { pool: 1, offset: d.offset, length: HEADER as u32, ..Descriptor::default() };
                    self.pools.copy_out(&probe, &mut header).map_err(|_| Stop::Ring)?;
                    nacre_virtio::net::tx_header(&header).map_err(Stop::Stack)?;
                    self.tx_tag[usize::from(id)] = d.tag;
                    self.give_tx(id, d.length).map_err(Stop::Stack)?;
                    self.counts.sent += 1;
                    tx = true;
                }
                #[cfg(feature = "net-crash-test")]
                user::link::vnet::TEST_CRASH => self.alarm.set("vnet", d.inline[0]),
                // Nothing else is the stack's to send.
                _ => return Err(Stop::Stack(Misuse::Opcode)),
            }
        }
        self.kick(rx, tx);
        Ok(rx || tx)
    }

    fn kick(&self, rx: bool, tx: bool) {
        // The available index is published before the device is told.
        fence(SeqCst);
        if rx {
            self.bar.write16(self.notify_rx, RX);
        }
        if tx {
            self.bar.write16(self.notify_tx, TX);
        }
    }

    /// Takes what the device finished, at most `PER_WAKE` a queue, checked
    /// (4.5). `Ok(true)` if there is more waiting. A violation resets.
    fn device(&mut self, now: u64) -> Result<bool, Stop> {
        self.flush()?;
        match self.completions()? {
            Ok(more) => {
                self.check_link(now)?;
                Ok(more)
            }
            Err(violation) => {
                println!("vnet: the device broke a used-ring rule ({violation:?}); resetting");
                self.recover(now)?;
                Ok(true)
            }
        }
    }

    fn completions(&mut self) -> Result<Result<bool, Violation>, Stop> {
        let rx_used = UsedAt { queue: self.rxq, at: self.rx_layout.device as usize };
        let mut side = RxSide {
            pools: &self.pools,
            server: &mut self.server,
            rx_tag: &self.rx_tag,
            counts: &mut self.counts,
            rxq: self.rxq,
            avail: self.rx_layout.driver as usize,
            broken: false,
        };
        let rx = rx_batch(&mut self.rx, &rx_used, &mut self.requeue, &mut side);
        let broken = side.broken;
        let rx = match rx {
            Ok(rx) => rx,
            Err(violation) => {
                return if broken { Err(Stop::Ring) } else { Ok(Err(violation)) };
            }
        };
        if rx.republished {
            self.kick(true, false);
        }
        if broken {
            return Err(Stop::Ring);
        }

        let mut done = [Used { id: 0, len: 0 }; PER_WAKE];
        let mut n = 0;
        let tx_used = UsedAt { queue: self.txq, at: self.tx_layout.device as usize };
        let tx_len = self.tx_len;
        let tx_result = drain(&mut self.tx, &tx_used, PER_WAKE, |id| tx_len[usize::from(id)], |used| {
            done[n] = used;
            n += 1;
        });
        for used in &done[..n] {
            self.backlog.tx_done(used.id);
        }
        self.flush()?;
        Ok(match tx_result {
            Ok((taken, tx_more)) => {
                self.tx_progress = taken > 0;
                Ok(rx.more || tx_more)
            }
            Err(violation) => Err(violation),
        })
    }

    /// The link state at 1 Hz, and the TX stall check.
    fn check_link(&mut self, now: u64) -> Result<(), Stop> {
        if now.saturating_sub(self.link_checked) < LINK_NS {
            return Ok(());
        }
        self.link_checked = now;
        // 4.5: the kernel counts the function's DMA faults; a rising count
        // is logged, and past the kernel's storm limit the device is retired.
        if let Ok((_, faults, _)) = dma_info(FUNCTION)
            && faults > self.faults
        {
            println!("vnet: {faults} DMA faults");
            self.faults = faults;
            if faults >= FAULT_LIMIT {
                self.retire();
                return Err(Stop::Retired("a storm of DMA faults"));
            }
        }
        if self.features & vn::feature::STATUS != 0 {
            let up = self.bar.read16(self.device_config + 6) & vn::LINK_UP != 0;
            if up != self.link_up {
                self.link_up = up;
                println!("vnet: link {}", if up { "up" } else { "down" });
                self.backlog.link();
                self.flush()?;
            }
        }
        Ok(())
    }

    /// Resets the device and brings it up again on the same windows and
    /// pools (4.7). RX buffers it held are given again first, so the device
    /// can receive at once; TX buffers it held are completed to the stack as
    /// sent (they are lost, as on a wire), and `LINK` follows. Completions
    /// the ring has no room for stay owed: a full ring never aborts this.
    fn recover(&mut self, now: u64) -> Result<(), Stop> {
        if !self.resets.allow(now) {
            self.retire();
            return Err(Stop::Retired("three resets in a minute"));
        }
        if !reset_within(&mut self.regs) {
            self.retire();
            return Err(Stop::Retired("the reset did not finish"));
        }
        self.rxq.zero(0, self.rx_layout.bytes);
        self.txq.zero(0, self.tx_layout.bytes);
        let rx_held = self.rx.reset_with(self.requeue);
        self.requeue = [0; 4];
        let tx_held = self.tx.reset();
        let mark = self.mark;
        // The same features as the first time, or the device is not the one
        // that was admitted.
        match bring_up(&mut self.regs, |offered| negotiate(mark, offered), &self.queues) {
            Ok(written) if written == self.features => {}
            _ => {
                self.retire();
                return Err(Stop::Retired("the device refused to come up again"));
            }
        }
        self.arm();
        for id in bits(rx_held) {
            self.give_rx(id).map_err(Stop::Stack)?;
        }
        self.kick(true, false);
        for id in bits(tx_held) {
            self.backlog.tx_done(id);
        }
        self.backlog.link();
        self.flush()
    }

    /// No more resets: `FAILED`, and `GONE` to the stack (when the ring has
    /// room; until then it stays owed).
    fn retire(&mut self) {
        fail(&mut self.regs);
        self.gone = true;
        self.backlog.gone();
        let _ = self.flush();
    }
}

/// Writes `id` at available-ring position `at`, then `idx`, in that order.
fn publish(queue: Mapped, avail: usize, at: u16, id: u16, idx: u16) {
    queue.write16(avail + 4 + 2 * usize::from(at), id);
    fence(Release);
    queue.write16(avail + 2, idx);
}

/// The self-test's address, its gateway's, and the host's UDP port, which
/// `scripts/test-matrix.py` listens on (8.3: slirp's documented defaults).
const OURS: Ipv4Addr = Ipv4Addr([10, 0, 2, 15]);
const GATEWAY: Ipv4Addr = Ipv4Addr([10, 0, 2, 2]);
const HOST_PORT: u16 = 40815;
const OUR_PORT: u16 = 40816;
const PAYLOAD: &[u8] = b"nacre vnet N2";
const RETRY_NS: u64 = 1_000_000_000;
const TRIES: u32 = 5;

/// What the self-test is doing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Arp,
    Ping,
    Udp,
    Done,
}

/// The client end of the ring for stage N2: a static 10.0.2.15.
struct Responder {
    client: Client<NoBell>,
    pools: Pools,
    mac: Mac,
    gateway: Option<Mac>,
    step: Step,
    tries: u32,
    next: u64,
    /// TX buffers that are ours to fill.
    free_tx: [u64; 4],
    pinged: bool,
    answer: [u8; 64],
    answer_len: usize,
    arp_answered: u32,
    pings_answered: u32,
    link: Option<bool>,
}

impl Responder {
    fn new(client: Client<NoBell>, pools: Pools, mac: Mac) -> Responder {
        Responder {
            client,
            pools,
            mac,
            gateway: None,
            step: Step::Arp,
            tries: 0,
            next: 0,
            free_tx: [u64::MAX; 4],
            pinged: false,
            answer: [0; 64],
            answer_len: 0,
            arp_answered: 0,
            pings_answered: 0,
            link: None,
        }
    }

    /// Posts every RX buffer: the stack's first act after `ATTACH`.
    fn start(&mut self) -> Result<(), &'static str> {
        for id in 0..256u64 {
            let d = Descriptor { opcode: RX_POST, tag: id, pool: 0, length: BUFFER as u32, offset: id * BUFFER as u64, inline: [0; 4], flags: 0 };
            if self.client.try_submit(&d) != Ok(true) {
                return Err("could not post RX buffers");
            }
        }
        Ok(())
    }

    /// Fills a TX buffer with the 12-byte header and the frame `build`
    /// writes, and submits it.
    fn send(&mut self, build: impl FnOnce(&mut [u8]) -> Result<usize, nacre_net::Error>) -> Result<(), &'static str> {
        let Some(id) = bits(self.free_tx).next() else { return Err("no TX buffer free") };
        let mut buffer = [0u8; BUFFER];
        buffer[..HEADER].copy_from_slice(&TX_HEADER);
        let n = build(&mut buffer[HEADER..HEADER + MAX_FRAME]).map_err(|_| "could not build a frame")?;
        // The device pads nothing: a frame under 60 bytes is padded here.
        let n = n.max(60);
        let offset = u64::from(id) * BUFFER as u64;
        self.pools.write(1, offset, &buffer[..HEADER + n]).map_err(|_| "the TX pool is gone")?;
        let d = Descriptor { opcode: OP_TX, tag: u64::from(id), pool: 1, length: (HEADER + n) as u32, offset, ..Descriptor::default() };
        if self.client.try_submit(&d) != Ok(true) {
            return Err("the ring is full");
        }
        self.free_tx[usize::from(id / 64)] &= !(1 << (id % 64));
        Ok(())
    }

    fn ip(dst: Ipv4Addr, protocol: u8, id: u16) -> ipv4::Repr {
        ipv4::Repr { tos: 0, id, dont_fragment: true, ttl: 64, protocol, src: OURS, dst }
    }

    /// The next thing to send, when its time comes.
    fn step(&mut self, now: u64) -> Result<bool, &'static str> {
        if self.step == Step::Done || now < self.next {
            return Ok(false);
        }
        if self.tries == TRIES {
            match self.step {
                Step::Arp => return Err("ARP for 10.0.2.2 was not answered"),
                // 8.3 leaves open whether slirp answers a ping; say so and go on.
                Step::Ping => {
                    println!("vnet: ICMP echo to 10.0.2.2 was not answered");
                    self.step = Step::Udp;
                    self.tries = 0;
                }
                Step::Udp => return Err("the host did not answer the UDP datagram"),
                Step::Done => {}
            }
        }
        self.tries += 1;
        self.next = now.saturating_add(RETRY_NS);
        let mac = self.mac;
        match self.step {
            Step::Arp => self.send(|buf| {
                let packet = arp::Packet {
                    operation: arp::Operation::Request,
                    sender_mac: mac,
                    sender_ip: OURS,
                    target_mac: Mac::ZERO,
                    target_ip: GATEWAY,
                };
                ethernet::emit_header(buf, Mac::BROADCAST, mac, ethernet::ETHERTYPE_ARP)?;
                Ok(ethernet::HEADER_LEN + arp::emit(&mut buf[ethernet::HEADER_LEN..], &packet)?)
            })?,
            Step::Ping => {
                let gateway = self.gateway.ok_or("no gateway")?;
                let seq = self.tries as u16;
                self.send(|buf| {
                    let mut icmp = [0u8; 40];
                    let echo = icmp::Echo { kind: icmp::Kind::Request, ident: 0x4e32, seq, data: b"nacre ping" };
                    let n = icmp::emit(&mut icmp, &echo)?;
                    let repr = Self::ip(GATEWAY, ipv4::PROTO_ICMP, seq);
                    ethernet::emit_header(buf, gateway, mac, ethernet::ETHERTYPE_IPV4)?;
                    Ok(ethernet::HEADER_LEN + ipv4::emit(&mut buf[ethernet::HEADER_LEN..], &repr, &icmp[..n])?)
                })?;
            }
            Step::Udp => {
                let gateway = self.gateway.ok_or("no gateway")?;
                let id = 0x100 + self.tries as u16;
                self.send(|buf| {
                    let mut datagram = [0u8; 64];
                    let d = udp::Datagram { src_port: OUR_PORT, dst_port: HOST_PORT, payload: PAYLOAD };
                    let n = udp::emit(&mut datagram, OURS, GATEWAY, &d)?;
                    let repr = Self::ip(GATEWAY, ipv4::PROTO_UDP, id);
                    ethernet::emit_header(buf, gateway, mac, ethernet::ETHERTYPE_IPV4)?;
                    Ok(ethernet::HEADER_LEN + ipv4::emit(&mut buf[ethernet::HEADER_LEN..], &repr, &datagram[..n])?)
                })?;
                if self.tries == 1 {
                    println!("vnet: UDP datagram sent to 10.0.2.2:{HOST_PORT}");
                }
            }
            Step::Done => {}
        }
        Ok(true)
    }

    /// Takes the driver's completions. Whether there were any.
    fn take(&mut self) -> Result<bool, &'static str> {
        let mut any = false;
        loop {
            let d = match self.client.try_complete() {
                Ok(Some(d)) => d,
                Ok(None) => return Ok(any),
                Err(_) => return Err("the ring broke"),
            };
            any = true;
            match d.opcode {
                RX_DONE => {
                    let mut frame = [0u8; MAX_FRAME];
                    let source = Descriptor { offset: d.offset + HEADER as u64, ..d };
                    // Copy, then parse (docs/ipc.md 4.8).
                    let n = self.pools.copy_out(&source, &mut frame).map_err(|_| "bad RX completion")?;
                    self.frame(&frame[..n])?;
                    let again = Descriptor { opcode: RX_POST, length: BUFFER as u32, ..d };
                    if self.client.try_submit(&again) != Ok(true) {
                        return Err("could not post an RX buffer again");
                    }
                }
                TX_DONE => {
                    let id = (d.offset / BUFFER as u64) as u16;
                    self.free_tx[usize::from(id / 64)] |= 1 << (id % 64);
                }
                LINK => self.link = Some(d.inline[0] != 0),
                GONE => return Err("the device was retired"),
                _ => return Err("an unknown completion"),
            }
        }
    }

    fn frame(&mut self, data: &[u8]) -> Result<(), &'static str> {
        let Ok(parsed) = frame::parse(data) else { return Ok(()) };
        let mac = self.mac;
        match parsed.payload {
            frame::Payload::Arp(p) if p.operation == arp::Operation::Request && p.target_ip == OURS => {
                self.arp_answered += 1;
                self.send(|buf| {
                    let reply = arp::Packet {
                        operation: arp::Operation::Reply,
                        sender_mac: mac,
                        sender_ip: OURS,
                        target_mac: p.sender_mac,
                        target_ip: p.sender_ip,
                    };
                    ethernet::emit_header(buf, p.sender_mac, mac, ethernet::ETHERTYPE_ARP)?;
                    Ok(ethernet::HEADER_LEN + arp::emit(&mut buf[ethernet::HEADER_LEN..], &reply)?)
                })?;
            }
            frame::Payload::Arp(p)
                if p.operation == arp::Operation::Reply && p.sender_ip == GATEWAY && p.target_ip == OURS && parsed.eth.dst == mac =>
            {
                if self.step == Step::Arp {
                    let g = p.sender_mac.0;
                    println!(
                        "vnet: ARP: 10.0.2.2 is at {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                        g[0], g[1], g[2], g[3], g[4], g[5]
                    );
                    self.gateway = Some(p.sender_mac);
                    self.advance(Step::Ping);
                }
            }
            frame::Payload::Icmp(ip, echo) if ip.dst == OURS && parsed.eth.dst == mac => match echo.kind {
                icmp::Kind::Reply if ip.src == GATEWAY && echo.ident == 0x4e32 && self.step == Step::Ping => {
                    println!("vnet: ICMP echo to 10.0.2.2 answered");
                    self.pinged = true;
                    self.advance(Step::Udp);
                }
                icmp::Kind::Request => {
                    self.pings_answered += 1;
                    let src = parsed.eth.src;
                    self.send(|buf| {
                        let mut icmp = [0u8; MAX_FRAME];
                        let reply = icmp::Echo { kind: icmp::Kind::Reply, ..echo };
                        let n = icmp::emit(&mut icmp, &reply)?;
                        let repr = Self::ip(ip.src, ipv4::PROTO_ICMP, ip.id);
                        ethernet::emit_header(buf, src, mac, ethernet::ETHERTYPE_IPV4)?;
                        Ok(ethernet::HEADER_LEN + ipv4::emit(&mut buf[ethernet::HEADER_LEN..], &repr, &icmp[..n])?)
                    })?;
                }
                _ => {}
            },
            frame::Payload::Udp(ip, d)
                if ip.src == GATEWAY && ip.dst == OURS && d.src_port == HOST_PORT && d.dst_port == OUR_PORT && parsed.eth.dst == mac =>
            {
                if self.step == Step::Udp {
                    let n = d.payload.len().min(self.answer.len());
                    self.answer[..n].copy_from_slice(&d.payload[..n]);
                    self.answer_len = n;
                    self.advance(Step::Done);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn advance(&mut self, step: Step) {
        self.step = step;
        self.tries = 0;
        self.next = 0;
    }

    fn report(&self) {
        let answer = core::str::from_utf8(&self.answer[..self.answer_len]).unwrap_or("?");
        if self.step == Step::Done {
            println!("vnet: the host answered the UDP datagram: \"{answer}\"");
        }
        println!(
            "vnet: answered {} ARP requests and {} pings for 10.0.2.15; link {}",
            self.arp_answered,
            self.pings_answered,
            match self.link { Some(true) => "up", Some(false) => "down", None => "not reported" }
        );
    }
}

fn self_test(driver: &mut Driver, test: &mut Responder) -> Result<(), &'static str> {
    test.start()?;
    let give_up = clock().saturating_add(TEST_NS);
    let mut reset_once = false;
    // The last wait ended on an interrupt.
    let mut woke = false;
    loop {
        let now = clock();
        if now > give_up {
            return Err("the self-test timed out");
        }
        // Once the gateway has answered, the path of 4.7 once on purpose:
        // reset, the same windows and pools, the RX buffers given again. The
        // rest of the test then runs on the device as it came back.
        if test.step == Step::Ping && !reset_once {
            reset_once = true;
            println!("vnet: self-test: one reset on purpose");
            if driver.recover(now).is_err() {
                return Err("the device did not come back from a reset");
            }
        }
        let mut busy = test.step(now)?;
        busy |= match driver.serve() {
            Ok(any) => any,
            Err(stop) => return Err(stopped_with(stop)),
        };
        busy |= match driver.device(now) {
            Ok(more) => more,
            Err(stop) => return Err(stopped_with(stop)),
        };
        if driver.stall.stalled(now, driver.tx.outstanding() > 0, driver.tx_progress, driver.link_up) {
            println!("vnet: TX stalled for 5 s; resetting");
            if let Err(stop) = driver.recover(now) {
                return Err(stopped_with(stop));
            }
        }
        busy |= test.take()?;
        if test.step == Step::Done && driver.tx.outstanding() == 0 {
            return Ok(());
        }
        let action = driver.pace(woke, busy);
        woke = false;
        // Busy, the driver still yields: a zero-deadline wait takes a wake
        // that is already there and gives the core to others (4.5).
        let deadline = if busy {
            0
        } else {
            let wait = match action {
                Action::Masked(wait) => wait,
                _ if driver.interrupt.is_some() => TICK_NS,
                _ => POLL_NS,
            };
            clock().saturating_add(wait).min(test.next.max(now + POLL_NS))
        };
        match wait_until(driver.note, 1, deadline) {
            Ok(_) => {
                woke = true;
                driver.counts.interrupts += 1;
                driver.quiet();
            }
            Err(Error::TimedOut) => {}
            Err(_) => return Err("could not wait"),
        }
    }
}

/// Takes the stack's `ATTACH` (4.4): the call through the badge only `root`
/// gave `net`, carrying the ring's memory, the two pools and a signal
/// capability for the stack's notification. Maps them (the ring with an
/// unmap notice: the stack ending ends the round). The answer is held until
/// the device is up, because it carries the MAC. `Ok(None)`: the root task
/// asked, with its own unbadged call, for the driver to stop. A stack that
/// attaches more than `MAX_ATTACHES` times in a minute is not taken (4.7).
#[allow(clippy::type_complexity)]
fn wait_attach(note: u64, attaches: &mut Attaches) -> Result<Option<(u64, (u64, u64, u64), u64)>, &'static str> {
    let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
    // A call that is refused (not an ATTACH, a stack that attaches too often,
    // memory that cannot be mapped) costs the device nothing: it is answered
    // and the driver goes on waiting, so that a buggy or hostile stack cannot
    // end the driver for the next one. Whatever it lent is deleted.
    loop {
        let got = receive(SERVICE, answer, 4, clock().saturating_add(ATTACH_NS)).map_err(|_| "no ATTACH from the stack")?;
        let m = got.message;
        if got.badge == 0 && m.label == SHUTDOWN {
            let _ = reply(answer, &Message::new(OK, [0; 4]));
            let _ = delete(answer);
            return Ok(None);
        }
        let lent = m.slots.map(u64::from);
        let refuse = |what: &str| {
            println!("vnet: refused a call: {what}");
            let _ = reply(answer, &Message::new(BAD, [0; 4]));
            for slot in lent.into_iter().zip(m.slots).filter(|(_, raw)| *raw != NO_SLOT).map(|(slot, _)| slot) {
                let _ = delete(slot);
            }
        };
        let complete = m.slots.iter().all(|&s| s != NO_SLOT);
        if got.badge != VNET_BADGE
            || m.label != ATTACH
            || !complete
            || m.words[0] != 0
            || m.words[1] != POOL_PAGES as u64
            || m.words[2] != POOL_PAGES as u64
            || m.words[3] != RING_PAGES as u64
        {
            refuse("a bad ATTACH");
            continue;
        }
        if !attaches.allow(clock()) {
            refuse("too many ATTACHes in a minute");
            continue;
        }
        let [ring, rx, tx, bell] = lent;
        // The unmap notice from each: any of the three going is the stack's end.
        if map_with_notice(ring, RING_AT, note, BIT_UNMAP).is_err()
            || map_with_notice(rx, RX_POOL_AT, note, BIT_UNMAP).is_err()
            || map_with_notice(tx, TX_POOL_AT, note, BIT_UNMAP).is_err()
        {
            refuse("could not map the stack's memory");
            continue;
        }
        return Ok(Some((answer, (ring, rx, tx), bell)));
    }
}

/// Serves the stack until it ends or the driver stops: ring in, device,
/// ring out. When idle it says so in the ring's wake flag, looks once more,
/// and only then sleeps on the notification (the doorbell protocol of
/// `docs/ipc.md` 4.8). A stack that ends (its ring memory unmapped), or one
/// that breaks the ring protocol, ends the driver after a device reset: its
/// pools are going away, so no buffer may stay posted. Taking a new `ATTACH`
/// is stage N6's (`cycle`).
fn serve_stack(driver: &mut Driver) -> Result<(), &'static str> {
    let mut woke = false;
    let mut armed = false;
    loop {
        #[cfg(feature = "net-crash-test")]
        driver.alarm.check("vnet");
        let now = clock();
        let mut busy = match driver.serve() {
            Ok(any) => any,
            Err(stop) => return gone_or_stopped(driver, stop),
        };
        busy |= match driver.device(now) {
            Ok(more) => more,
            Err(stop) => return gone_or_stopped(driver, stop),
        };
        if driver.stall.stalled(now, driver.tx.outstanding() > 0, driver.tx_progress, driver.link_up) {
            println!("vnet: TX stalled for 5 s; resetting");
            if let Err(stop) = driver.recover(now) {
                return Err(stopped_with(stop));
            }
        }
        let action = driver.pace(woke, busy);
        woke = false;
        let deadline = if busy {
            armed = false;
            0
        } else if !armed {
            // Not asleep yet: say so, then take one more look before sleeping.
            let _ = driver.ring_region.store_at(Word::ServerWake.offset(), 1, Relaxed);
            fence(SeqCst);
            armed = true;
            continue;
        } else {
            let wait = match action {
                Action::Masked(wait) => wait,
                _ if driver.interrupt.is_some() => TICK_NS,
                _ => POLL_NS,
            };
            armed = false;
            clock().saturating_add(wait)
        };
        match wait_until(driver.note, WAKE_ALL, deadline) {
            Ok(bits) => {
                if bits & BIT_UNMAP != 0 {
                    println!("vnet: the stack's memory is gone; device reset");
                    return Ok(());
                }
                if bits & 1 != 0 {
                    woke = true;
                    driver.counts.interrupts += 1;
                    driver.quiet();
                }
            }
            Err(Error::TimedOut) => {}
            Err(_) => return Err("could not wait"),
        }
    }
}

/// A ring access that faulted is the stack's memory going away if the unmap
/// notice follows at once (the stack revoked it, or ended): that is the
/// normal end, not a broken ring (4.7).
fn gone_or_stopped(driver: &Driver, stop: Stop) -> Result<(), &'static str> {
    if matches!(stop, Stop::Ring) && wait_until(driver.note, BIT_UNMAP, clock().saturating_add(UNMAP_GRACE_NS)).is_ok() {
        println!("vnet: the stack's memory is gone; device reset");
        return Ok(());
    }
    Err(stopped_with(stop))
}

/// What a stop says when it is the stack's doing, not the device's: the round
/// ends, the device is reset and the driver waits for the next `ATTACH`.
const STACK_BROKE: &str = "the stack broke the ring protocol";
const RING_BROKE: &str = "the ring broke";

/// What a stop of the driver says, for the self-test's result.
fn stopped_with(stop: Stop) -> &'static str {
    match stop {
        Stop::Stack(misuse) => {
            println!("vnet: WRONG, the stack broke the ring protocol ({misuse:?})");
            STACK_BROKE
        }
        Stop::Ring => RING_BROKE,
        Stop::Retired(why) => {
            println!("vnet: device retired: {why}");
            "the device was retired"
        }
    }
}

/// A window of this program's address space that the device shares or
/// answers from: the BAR, or a queue's memory. Every access is one volatile
/// load or store, bounds and alignment checked against the window, so the
/// `unsafe` is in this type alone and its one contract is the constructor's.
/// Nothing read through it is trusted before `nacre_virtio::net` has checked
/// it.
#[derive(Clone, Copy)]
struct Mapped {
    base: usize,
    len: usize,
}

impl Mapped {
    /// # Safety
    /// `base..base + len` must be mapped in this program, readable and
    /// writable, and stay mapped for as long as any copy of the handle is
    /// used (device registers, or memory the device may write at any time).
    unsafe fn new(base: usize, len: usize) -> Mapped {
        Mapped { base, len }
    }

    /// The part of the window at `offset`, `length` bytes. A part that does
    /// not fit is a bug of this program (the layout was checked).
    fn part(&self, offset: usize, length: usize) -> Mapped {
        assert!(offset.checked_add(length).is_some_and(|end| end <= self.len));
        Mapped { base: self.base + offset, len: length }
    }

    /// The address of `size` bytes at `offset`, aligned to `size`.
    fn at(&self, offset: usize, size: usize) -> usize {
        assert!(offset.checked_add(size).is_some_and(|end| end <= self.len), "access outside the window");
        let at = self.base + offset;
        assert!(at % size == 0, "unaligned access");
        at
    }

    fn read32(&self, offset: usize) -> u32 {
        // SAFETY: `at` is 4 bytes, aligned, inside the window `new` vouched for.
        unsafe { (self.at(offset, 4) as *const u32).read_volatile() }
    }

    fn read16(&self, offset: usize) -> u16 {
        // SAFETY: `at` is 2 bytes, aligned, inside the window `new` vouched for.
        unsafe { (self.at(offset, 2) as *const u16).read_volatile() }
    }

    fn read8(&self, offset: usize) -> u8 {
        // SAFETY: `at` is 1 byte inside the window `new` vouched for.
        unsafe { (self.at(offset, 1) as *const u8).read_volatile() }
    }

    fn write32(&self, offset: usize, value: u32) {
        // SAFETY: `at` is 4 bytes, aligned, inside the window `new` vouched for.
        unsafe { (self.at(offset, 4) as *mut u32).write_volatile(value) }
    }

    fn write16(&self, offset: usize, value: u16) {
        // SAFETY: `at` is 2 bytes, aligned, inside the window `new` vouched for.
        unsafe { (self.at(offset, 2) as *mut u16).write_volatile(value) }
    }

    fn write8(&self, offset: usize, value: u8) {
        // SAFETY: `at` is 1 byte inside the window `new` vouched for.
        unsafe { (self.at(offset, 1) as *mut u8).write_volatile(value) }
    }

    /// Copies `bytes` to `offset` (a descriptor slot).
    fn write_bytes(&self, offset: usize, bytes: &[u8]) {
        assert!(offset.checked_add(bytes.len()).is_some_and(|end| end <= self.len), "access outside the window");
        // SAFETY: the destination is inside the window `new` vouched for, the
        // source is a slice of this program's own memory: they cannot overlap.
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), (self.base + offset) as *mut u8, bytes.len()) }
    }

    /// Zeroes `bytes` at `offset`, while the device does not use the memory:
    /// before the first bring-up, or after a reset.
    fn zero(&self, offset: usize, bytes: usize) {
        assert!(offset.checked_add(bytes).is_some_and(|end| end <= self.len), "access outside the window");
        // SAFETY: inside the window `new` vouched for; the callers' contract
        // is that the device is not using it.
        unsafe { core::ptr::write_bytes((self.base + offset) as *mut u8, 0, bytes) }
    }
}

/// The common configuration, mapped uncached. A 64-bit field is two 32-bit
/// accesses, as virtio PCI requires of a 64-bit register.
struct Mmio {
    window: Mapped,
}

impl Regs for Mmio {
    fn read32(&self, offset: usize) -> u32 {
        self.window.read32(offset)
    }

    fn write32(&mut self, offset: usize, value: u32) {
        self.window.write32(offset, value)
    }

    fn read16(&self, offset: usize) -> u16 {
        self.window.read16(offset)
    }

    fn write16(&mut self, offset: usize, value: u16) {
        self.window.write16(offset, value)
    }

    fn read8(&self, offset: usize) -> u8 {
        self.window.read8(offset)
    }

    fn write8(&mut self, offset: usize, value: u8) {
        self.window.write8(offset, value)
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
