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

use core::sync::atomic::{fence, Ordering::{Acquire, Release, SeqCst}};

use nacre_net::{arp, ethernet, frame, icmp, ipv4, udp, Ipv4Addr, Mac};
use nacre_virtio::net::{
    self as vn, config, drain, negotiate, received, Misuse, Queue, Received, Resets, Stall, Used,
    UsedRing, Violation, BUFFER, HEADER, MAX_FRAME, MIN_FRAME, PER_WAKE, RX, TX, TX_HEADER,
};
use nacre_virtio::{
    bring_up, config_vector, descriptor, fail, mark_of, max_queue, notify_at, notify_off,
    offered_features, queue_size, queue_vector, reset, status, virtqueue, Mark, Queue as Placed,
    Regs, Virtqueue, BAR_BYTES, DESC_WRITE,
};
use ring::{Bell, Client, Descriptor, Pools, Region, Server};
use user::link::vnet::{
    BAD, BAR, COMPLETE, CONFIG, FUNCTION, GONE, LINK, NO_ISR, OK, PAGES_SHIFT, POOL_PAGES,
    RING_PAGES, RX_DONE, RX_POST, SELF_TEST, SERVICE, SUBMIT, TX as OP_TX, TX_DONE,
};
use user::{
    allocate, clock, create_notification, create_reply, dma_attach, dma_create, dma_info, dma_map,
    guarded, interrupt_ack, interrupt_bind, map, message, println, receive, reply, slots,
    wait_until, Error, Message, BUDGET,
};

user::program!(main);

const PAGE: usize = 4096;
/// Where things are mapped in this program, and where the device sees them.
const BAR_AT: usize = 0x4000_5000_0000;
const RXQ_AT: usize = 0x4000_5800_0000;
const TXQ_AT: usize = 0x4000_5801_0000;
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
/// Without a message the driver looks every millisecond (4.6).
const POLL_NS: u64 = 1_000_000;
/// With one, it still wakes this often for its timers.
const TICK_NS: u64 = 20_000_000;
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
    let got = receive(SERVICE, answer, 0, clock().saturating_add(HAND_OVER_NS))
        .map_err(|_| "no hand-over from the root task")?;
    let w = got.message.words;
    let layout = Layout {
        common: Part::of(w[0]),
        notify: Part::of(w[1]),
        device: Part::of(w[2]),
        isr: (w[3] & 0xffff_ffff != NO_ISR).then_some((w[3] & 0xffff_ffff) as usize),
        multiplier: w[3] >> 32,
    };
    let good = got.badge == 0
        && got.message.label == CONFIG
        && layout.common.fits(bar_bytes, 4, BAR_BYTES)
        && layout.notify.fits(bar_bytes, 2, 2)
        && layout.device.fits(bar_bytes, 4, vn::config_bytes(0))
        && layout.isr.is_none_or(|at| at < bar_bytes);
    let _ = reply(answer, &Message::new(if good { OK } else { BAD }, [0; 4]));
    if good { Ok(layout) } else { Err("the hand-over does not fit the BAR") }
}

fn run(argument: u64) -> Result<(), &'static str> {
    let pages = (argument >> PAGES_SHIFT) as usize;
    let bar_bytes = pages.checked_mul(PAGE).ok_or("the BAR is too large")?;
    let layout = hand_over(bar_bytes)?;
    map(BAR, BAR_AT).map_err(|_| "could not map the BAR")?;
    let mut regs = Mmio { base: BAR_AT + layout.common.offset };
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
    let rx_queue = Queue::new(rx_size).ok_or("virtio-net RX queue unusable")?;
    let tx_queue = Queue::new(tx_size).ok_or("virtio-net TX queue unusable")?;

    // The two queues, one memory object each, read and write (4.3).
    let space = dma_create(BUDGET).map_err(|_| "could not make a DMA space")?;
    let rxq = queue_memory(rx_layout, RXQ_AT)?;
    let txq = queue_memory(tx_layout, TXQ_AT)?;
    dma_attach(space, FUNCTION).map_err(|_| "could not attach the DMA space")?;
    dma_map(space, rxq, RXQ_IOVA, true).map_err(|_| "could not map the RX queue for the device")?;
    dma_map(space, txq, TXQ_IOVA, true).map_err(|_| "could not map the TX queue for the device")?;

    // The pools and the ring. In stage N3 the stack allocates these and
    // passes them with `ATTACH`; here the self-test does, the same shapes.
    if argument & SELF_TEST == 0 {
        fail(&mut regs);
        return Err("no stack yet: only the self-test runs in this stage");
    }
    guarded::arm().map_err(|_| "no recovery range")?;
    let ring_memory = allocate(RING_PAGES).map_err(|_| "could not allocate the ring")?;
    map(ring_memory, RING_AT).map_err(|_| "could not map the ring")?;
    let rx_pool = allocate(POOL_PAGES).map_err(|_| "could not allocate the RX pool")?;
    let tx_pool = allocate(POOL_PAGES).map_err(|_| "could not allocate the TX pool")?;
    map(rx_pool, RX_POOL_AT).map_err(|_| "could not map the RX pool")?;
    map(tx_pool, TX_POOL_AT).map_err(|_| "could not map the TX pool")?;
    dma_map(space, rx_pool, RX_POOL_IOVA, true).map_err(|_| "could not map the RX pool for the device")?;
    // The device only reads what is sent (3, the device row).
    dma_map(space, tx_pool, TX_POOL_IOVA, false).map_err(|_| "could not map the TX pool for the device")?;

    let queues = [
        Placed { desc: RXQ_IOVA + rx_layout.desc, driver: RXQ_IOVA + rx_layout.driver, device: RXQ_IOVA + rx_layout.device, size: rx_size },
        Placed { desc: TXQ_IOVA + tx_layout.desc, driver: TXQ_IOVA + tx_layout.driver, device: TXQ_IOVA + tx_layout.device, size: tx_size },
    ];
    let offered = offered_features(&mut regs);
    bring_up(&mut regs, |offered| negotiate(mark, offered), &queues)
        .map_err(|_| "virtio-net was refused after the claim")?;
    let features = negotiate(mark, offered).map_err(|_| "virtio-net was refused after the claim")?;
    let mut bytes = [0u8; 12];
    let need = vn::config_bytes(features);
    if layout.device.length < need {
        fail(&mut regs);
        return Err("virtio-net device configuration is too short");
    }
    for (k, byte) in bytes[..need].iter_mut().enumerate() {
        *byte = read8(BAR_AT + layout.device.offset + k);
    }
    let Ok(device) = config(features, &bytes[..need]) else {
        fail(&mut regs);
        return Err("virtio-net configuration refused (MAC or MTU)");
    };
    let notify = |regs: &mut Mmio, queue| {
        notify_at(notify_off(regs, queue), layout.multiplier, layout.notify.length as u64)
            .map(|at| BAR_AT + layout.notify.offset + at as usize)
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

    // SAFETY: `RING_AT` is the ring memory just mapped, `RING_PAGES` pages,
    // shared with nobody else in this stage; the pools likewise. All access
    // through these regions is guarded (armed above).
    let (region, rx_region, tx_region) = unsafe {
        (
            Region::new(RING_AT as *mut u8, RING_PAGES * PAGE).map_err(|_| "ring region")?,
            Region::new(RX_POOL_AT as *mut u8, POOL_PAGES * PAGE).map_err(|_| "RX pool region")?,
            Region::new(TX_POOL_AT as *mut u8, POOL_PAGES * PAGE).map_err(|_| "TX pool region")?,
        )
    };
    ring::init(region, SUBMIT, COMPLETE).map_err(|_| "could not lay out the ring")?;
    let server = Server::attach(region, NoBell, 0).map_err(|_| "could not serve the ring")?;
    let client = Client::attach(region, NoBell, 0).map_err(|_| "could not join the ring")?;

    let note = create_notification(BUDGET).map_err(|_| "no notification")?;
    let mut driver = Driver {
        regs,
        queues,
        notify_rx,
        notify_tx,
        isr: layout.isr.map(|at| BAR_AT + at),
        device_config: BAR_AT + layout.device.offset,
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
        interrupt: None,
        note,
        counts: Counts::default(),
        gone: false,
        tx_progress: false,
        faults: 0,
    };
    driver.arm();
    driver.link()?;
    let mut test = Responder::new(client, Pools::new(Some(rx_region), Some(tx_region)), Mac(device.mac));
    let outcome = self_test(&mut driver, &mut test);
    // Stop the device before its windows go with this program.
    let stopped = reset_within(&mut driver.regs);
    test.report();
    let c = driver.counts;
    let faults = dma_info(FUNCTION).map_or(u64::MAX, |(_, faults, _)| faults);
    println!(
        "vnet: {} frames received, {} sent, {} runts, {} resets, {} message interrupts, {} DMA faults",
        c.received, c.sent, c.runts, driver.resets.total(), c.interrupts, faults
    );
    println!("vnet: device {} at the end", if stopped { "reset" } else { "did not reset" });
    outcome
}

fn reset_within(regs: &mut Mmio) -> bool {
    let give_up = clock().saturating_add(vn::RESET_PATIENCE_NS);
    reset(regs, || clock() > give_up)
}

/// One queue's memory: allocated, mapped here and zeroed.
fn queue_memory(layout: Virtqueue, at: usize) -> Result<u64, &'static str> {
    let pages = layout.bytes.div_ceil(PAGE);
    let memory = allocate(pages).map_err(|_| "could not allocate a queue")?;
    map(memory, at).map_err(|_| "could not map a queue")?;
    zero(at, pages * PAGE);
    Ok(memory)
}

/// The ring's two ends live in one thread here, so neither ever sleeps on
/// the other: only the non-blocking calls are used.
struct NoBell;

impl Bell for NoBell {
    type Error = ();
    fn wait(&mut self) -> Result<(), ()> {
        Ok(())
    }
    fn signal(&mut self) -> Result<(), ()> {
        Ok(())
    }
}

#[derive(Clone, Copy, Default)]
struct Counts {
    received: u64,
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
    regs: Mmio,
    queues: [Placed; 2],
    notify_rx: usize,
    notify_tx: usize,
    isr: Option<usize>,
    device_config: usize,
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
}

/// The used ring of one queue, read in place. Each call is one read.
struct UsedAt(usize);

impl UsedRing for UsedAt {
    fn idx(&self) -> u16 {
        let idx = read16(self.0 + 2);
        // The entries the index covers are read after it.
        fence(Acquire);
        idx
    }

    fn entry(&self, slot: u16) -> (u32, u32) {
        let at = self.0 + 4 + 8 * usize::from(slot);
        (read32(at), read32(at + 4))
    }
}

impl Driver {
    /// RX on vector 0 with the message (4.6); TX and configuration changes
    /// raise nothing. Without a message the driver polls.
    fn arm(&mut self) {
        config_vector(&mut self.regs, NO_VECTOR);
        queue_vector(&mut self.regs, TX, NO_VECTOR);
        write16(TXQ_AT + self.tx_layout.driver as usize, NO_INTERRUPT);
        if self.interrupt.is_none() {
            let Ok(interrupt) = message(FUNCTION) else {
                println!("vnet: no message interrupt; polling every millisecond");
                return;
            };
            if interrupt_bind(interrupt, self.note, 1).is_err() {
                return;
            }
            self.interrupt = Some(interrupt);
        }
        if queue_vector(&mut self.regs, RX, 0) != 0 {
            self.interrupt = None;
            println!("vnet: the device kept no vector; polling every millisecond");
        } else if self.resets.total() == 0 {
            println!("vnet: the RX interrupt is the device's message");
        }
    }

    /// Reads the ISR and unmasks the message (as `block` does).
    fn quiet(&self) {
        if let Some(isr) = self.isr {
            let _ = read8(isr);
        }
        if let Some(interrupt) = self.interrupt {
            let _ = interrupt_ack(interrupt);
        }
    }

    fn post(&mut self, d: Descriptor) -> Result<(), Stop> {
        match self.server.try_post(&d) {
            Ok(true) => Ok(()),
            _ => Err(Stop::Ring),
        }
    }

    /// Tells the stack the link state, the MAC and how many resets.
    fn link(&mut self) -> Result<(), &'static str> {
        let d = Descriptor {
            opcode: LINK,
            inline: [u64::from(self.link_up), mac_word(self.device_config), self.resets.total(), 0],
            ..Descriptor::default()
        };
        self.post(d).map_err(|_| "the ring is full")
    }

    fn give_rx(&mut self, id: u16) -> Result<(), Misuse> {
        let (at, idx) = self.rx.give(id)?;
        let address = RX_POOL_IOVA + u64::from(id) * BUFFER as u64;
        write_bytes(RXQ_AT + 16 * usize::from(id), &descriptor(address, BUFFER as u32, DESC_WRITE, 0));
        publish(RXQ_AT + self.rx_layout.driver as usize, at, id, idx);
        Ok(())
    }

    fn give_tx(&mut self, id: u16, len: u32) -> Result<(), Misuse> {
        let (at, idx) = self.tx.give(id)?;
        let address = TX_POOL_IOVA + u64::from(id) * BUFFER as u64;
        self.tx_len[usize::from(id)] = len;
        write_bytes(TXQ_AT + 16 * usize::from(id), &descriptor(address, len, 0, 0));
        publish(TXQ_AT + self.tx_layout.driver as usize, at, id, idx);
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
                    self.tx_tag[usize::from(id)] = d.tag;
                    self.give_tx(id, d.length).map_err(Stop::Stack)?;
                    self.counts.sent += 1;
                    tx = true;
                }
                // Nothing else is the stack's to send.
                _ => return Err(Stop::Stack(Misuse::Length)),
            }
        }
        self.kick(rx, tx);
        Ok(rx || tx)
    }

    fn kick(&self, rx: bool, tx: bool) {
        // The available index is published before the device is told.
        fence(SeqCst);
        if rx {
            write16(self.notify_rx, RX);
        }
        if tx {
            write16(self.notify_tx, TX);
        }
    }

    /// Takes what the device finished, at most `PER_WAKE` a queue, checked
    /// (4.5). `Ok(true)` if there is more waiting. A violation resets.
    fn device(&mut self, now: u64) -> Result<bool, Stop> {
        match self.completions() {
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

    fn completions(&mut self) -> Result<bool, Violation> {
        let mut done = [Used { id: 0, len: 0 }; PER_WAKE];
        let mut n = 0;
        let rx_used = UsedAt(RXQ_AT + self.rx_layout.device as usize);
        let rx_result = drain(&mut self.rx, &rx_used, PER_WAKE, |_| BUFFER as u32, |used| {
            done[n] = used;
            n += 1;
        });
        let mut requeued = false;
        for used in &done[..n] {
            let offset = u64::from(used.id) * BUFFER as u64;
            let mut header = [0u8; HEADER];
            let probe = Descriptor { pool: 0, offset, length: HEADER as u32, ..Descriptor::default() };
            // The stack's pool gone from under the driver reads as a
            // violation of nobody's: the buffer is not passed on.
            let checked = match self.pools.copy_out(&probe, &mut header) {
                Ok(_) => received(used.len, &header),
                Err(_) => Ok(Received::Runt),
            };
            match checked {
                Ok(Received::Frame(length)) => {
                    let d = Descriptor {
                        opcode: RX_DONE,
                        tag: self.rx_tag[usize::from(used.id)],
                        pool: 0,
                        length: length as u32,
                        offset,
                        ..Descriptor::default()
                    };
                    if self.server.try_post(&d) != Ok(true) {
                        // No room: the stack is not taking completions. The
                        // frame is dropped and the buffer goes straight back
                        // to the device, which is whose it is by the protocol.
                        let _ = self.give_rx(used.id);
                        requeued = true;
                    }
                    self.counts.received += 1;
                }
                Ok(Received::Runt) => {
                    self.counts.runts += 1;
                    let _ = self.give_rx(used.id);
                    requeued = true;
                }
                Err(violation) => {
                    self.requeue[usize::from(used.id / 64)] |= 1 << (used.id % 64);
                    return Err(violation);
                }
            }
        }
        if requeued {
            self.kick(true, false);
        }
        let (_, rx_more) = rx_result?;

        let mut n = 0;
        let tx_used = UsedAt(TXQ_AT + self.tx_layout.device as usize);
        let tx_len = self.tx_len;
        let tx_result = drain(&mut self.tx, &tx_used, PER_WAKE, |id| tx_len[usize::from(id)], |used| {
            done[n] = used;
            n += 1;
        });
        for used in &done[..n] {
            let d = Descriptor {
                opcode: TX_DONE,
                tag: self.tx_tag[usize::from(used.id)],
                pool: 1,
                offset: u64::from(used.id) * BUFFER as u64,
                ..Descriptor::default()
            };
            let _ = self.server.try_post(&d);
        }
        let (taken, tx_more) = tx_result?;
        self.tx_progress = taken > 0;
        Ok(rx_more || tx_more)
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
            let up = read16(self.device_config + 6) & vn::LINK_UP != 0;
            if up != self.link_up {
                self.link_up = up;
                println!("vnet: link {}", if up { "up" } else { "down" });
                self.link().map_err(|_| Stop::Ring)?;
            }
        }
        Ok(())
    }

    /// Resets the device and brings it up again on the same windows and
    /// pools (4.7). RX buffers it held are given again; TX buffers it held
    /// are completed to the stack as sent (they are lost, as on a wire).
    fn recover(&mut self, now: u64) -> Result<(), Stop> {
        if !self.resets.allow(now) {
            self.retire();
            return Err(Stop::Retired("three resets in a minute"));
        }
        if !reset_within(&mut self.regs) {
            self.retire();
            return Err(Stop::Retired("the reset did not finish"));
        }
        zero(RXQ_AT, self.rx_layout.bytes);
        zero(TXQ_AT, self.tx_layout.bytes);
        let mut rx_held = self.rx.reset();
        let tx_held = self.tx.reset();
        for (word, extra) in rx_held.iter_mut().zip(self.requeue) {
            *word |= extra;
        }
        self.requeue = [0; 4];
        let mark = self.mark;
        if bring_up(&mut self.regs, |offered| negotiate(mark, offered), &self.queues).is_err() {
            self.retire();
            return Err(Stop::Retired("the device refused to come up again"));
        }
        self.arm();
        for id in bits(tx_held) {
            let d = Descriptor {
                opcode: TX_DONE,
                tag: self.tx_tag[usize::from(id)],
                pool: 1,
                offset: u64::from(id) * BUFFER as u64,
                ..Descriptor::default()
            };
            self.post(d)?;
        }
        for id in bits(rx_held) {
            self.give_rx(id).map_err(Stop::Stack)?;
        }
        self.kick(true, false);
        self.link().map_err(|_| Stop::Ring)
    }

    /// No more resets: `FAILED`, and `GONE` to the stack.
    fn retire(&mut self) {
        fail(&mut self.regs);
        self.gone = true;
        let _ = self.post(Descriptor { opcode: GONE, ..Descriptor::default() });
    }
}

/// The ids whose bits are set.
fn bits(map: [u64; 4]) -> impl Iterator<Item = u16> {
    (0..256u16).filter(move |&id| map[usize::from(id / 64)] & 1 << (id % 64) != 0)
}

/// Writes `id` at available-ring position `at`, then `idx`, in that order.
fn publish(avail: usize, at: u16, id: u16, idx: u16) {
    write16(avail + 4 + 2 * usize::from(at), id);
    fence(Release);
    write16(avail + 2, idx);
}

/// The MAC from the device configuration, as one word for `LINK`.
fn mac_word(config: usize) -> u64 {
    (0..6).fold(0, |word, k| word | u64::from(read8(config + k)) << (8 * k))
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
            Err(Stop::Stack(misuse)) => {
                println!("vnet: WRONG, the self-test broke the ring protocol ({misuse:?})");
                return Err("the stack broke the ring protocol");
            }
            Err(Stop::Ring) => return Err("the ring broke"),
            Err(Stop::Retired(why)) => return Err(why),
        };
        busy |= match driver.device(now) {
            Ok(more) => more,
            Err(Stop::Retired(why)) => {
                println!("vnet: device retired: {why}");
                return Err("the device was retired");
            }
            Err(_) => return Err("the ring broke"),
        };
        if driver.stall.stalled(now, driver.tx.outstanding() > 0, driver.tx_progress, driver.link_up) {
            println!("vnet: TX stalled for 5 s; resetting");
            if let Err(Stop::Retired(why)) = driver.recover(now) {
                println!("vnet: device retired: {why}");
                return Err("the device was retired");
            }
        }
        busy |= test.take()?;
        if test.step == Step::Done && driver.tx.outstanding() == 0 {
            return Ok(());
        }
        if busy {
            continue;
        }
        let wait = if driver.interrupt.is_some() { TICK_NS } else { POLL_NS };
        let deadline = clock().saturating_add(wait).min(test.next.max(now + POLL_NS));
        match wait_until(driver.note, 1, deadline) {
            Ok(_) => {
                driver.counts.interrupts += 1;
                driver.quiet();
            }
            Err(Error::TimedOut) => {}
            Err(_) => return Err("could not wait"),
        }
    }
}

/// The common configuration, mapped uncached. A 64-bit field is two 32-bit
/// accesses, as virtio PCI requires of a 64-bit register.
struct Mmio {
    base: usize,
}

impl Regs for Mmio {
    fn read32(&self, offset: usize) -> u32 {
        read32(self.base + offset)
    }

    fn write32(&mut self, offset: usize, value: u32) {
        // SAFETY: a 4-byte field of the common configuration, which the
        // root task's hand-over put inside the BAR mapped at `BAR_AT`
        // (checked in `hand_over`), 4-byte aligned.
        unsafe { ((self.base + offset) as *mut u32).write_volatile(value) }
    }

    fn read16(&self, offset: usize) -> u16 {
        read16(self.base + offset)
    }

    fn write16(&mut self, offset: usize, value: u16) {
        write16(self.base + offset, value)
    }

    fn read8(&self, offset: usize) -> u8 {
        read8(self.base + offset)
    }

    fn write8(&mut self, offset: usize, value: u8) {
        // SAFETY: one byte of the common configuration, inside the mapped BAR.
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

// The accesses below are to this program's own mappings: the BAR (uncached
// device registers) and the two queue memories, which the device may write
// at any time. Volatile, so each is one access the compiler keeps; nothing
// read is trusted before `nacre_virtio::net` has checked it.

fn read32(at: usize) -> u32 {
    // SAFETY: a 4-byte aligned word of the BAR or of a queue, both mapped by
    // `run` before any `Driver` exists.
    unsafe { (at as *const u32).read_volatile() }
}

fn read16(at: usize) -> u16 {
    // SAFETY: a 2-byte aligned field of the BAR or of a queue, mapped.
    unsafe { (at as *const u16).read_volatile() }
}

fn read8(at: usize) -> u8 {
    // SAFETY: one byte of the BAR, mapped.
    unsafe { (at as *const u8).read_volatile() }
}

fn write16(at: usize, value: u16) {
    // SAFETY: a 2-byte aligned field of a queue's available ring or a notify
    // register in the BAR, both mapped writable by `run`.
    unsafe { (at as *mut u16).write_volatile(value) }
}

fn write_bytes(at: usize, bytes: &[u8]) {
    // SAFETY: a descriptor slot of a queue's table, mapped writable by
    // `run`; `at` is `16 * id` into it with `id` below the queue size.
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len()) }
}

fn zero(at: usize, bytes: usize) {
    // SAFETY: a queue's memory, mapped writable at `at`, while the device
    // does not use it: before the first bring-up, or after a reset.
    unsafe { core::ptr::write_bytes(at as *mut u8, 0, bytes) }
}
