//! The driver for Intel's I210 and the 82576, QEMU's `igb`
//! (`docs/design-laptop-network.md` section 4, stage L2). The logic is in the
//! crate `nacre-igb`; this program gives it the machine and serves the stack
//! over the ring `vnet` serves it over (`user::netserve`), so `net` does not
//! know which of the two it has.
//!
//! The root task claims the function and gives this program the function
//! (with `CONTROL` only), the BAR with the registers and an endpoint. The
//! first call on the endpoint is the root task's, with the identifiers of the
//! function.
//!
//! The driver stops and resets the card before it gives it any window (the
//! firmware, or the driver before this one, may have left queues running), and
//! looks that it is stopped. It brings it up on two rings and the stack's two
//! pools for each `ATTACH`, waits a short while for the link so that the answer
//! does not call a cable out that is only negotiating, and stops it again
//! before the pools are unmapped. A card that does not stop ends the program.
//!
//! Where this differs from `vnet` is in the crate's documentation ("What the
//! program does that `vnet` does not"). Here: nothing is posted to transmit
//! while the link is down, and what the stack asks to send then is completed at
//! once; a link that goes down just after a start is not told to the stack
//! before [`LINK_WAIT_NS`].
#![no_std]
#![no_main]

use user::mapping::Spot;
use core::sync::atomic::{fence, Ordering::SeqCst};

use nacre_igb::device::{self, Chip, Rings, StaleSemaphore, Stopped};
use nacre_igb::regs::{RCTL, RCTL_RXEN, REGISTER_BYTES, SWSM, SWSM_SMBI, TCTL, TCTL_EN};
use nacre_igb::rings::{Rx, RxSink, Sent, Tx, BUFFERS, RING_BYTES};
use nacre_igb::{Hw, Ring, BUFFER, HEADER, PER_WAKE};
use nacre_virtio::net::{bits, tx_header, Action, Attaches, Backlog, Misuse, Resets, Stall, Wakes};
use nacre_virtio::{mark_of, Mark};
use ring::{Descriptor, Pools, Region, Server};
use user::link::vnet::{
    BAD, BAR, CONFIG, FUNCTION, OK, PAGES_SHIFT, POOL_PAGES, RESTART_ONCE, RING_PAGES, RX_DONE, RX_POST,
    SERVICE, TX as OP_TX,
};
use user::netserve::{
    answer_attach, flush, serve_stack, turn_down, wait_attach, NoBell, Served, Stop, RING_AT, RING_BROKE, RX_POOL_AT,
    STACK_BROKE, TX_POOL_AT,
};
use user::window::{queue_memory, Mapped};
use user::{
    clock, create_notification, create_reply, delete, dma_attach, dma_create, dma_info, dma_map, dma_unmap, guarded,
    interrupt_ack, interrupt_bind, map, message, println, receive, reply, slots, wait_until, Message, BUDGET, NO_SLOT,
};

user::program!(main);

const PAGE: usize = 4096;
/// Where things are mapped in this program, and where the card sees them. The
/// pools and the stack's ring are where `user::netserve` puts them.
const BAR_AT: Spot = Spot::new(0x5000_0000, 128 << 20);
const RXR_AT: Spot = Spot::new(0x5800_0000, 64 << 10);
const TXR_AT: Spot = Spot::new(0x5801_0000, 64 << 10);
const _: () = assert!(RXR_AT.offset() - BAR_AT.offset() >= REGISTER_BYTES);
const RXR_IOVA: u64 = 0x1000_0000;
const TXR_IOVA: u64 = 0x1001_0000;
const RX_POOL_IOVA: u64 = 0x2000_0000;
const TX_POOL_IOVA: u64 = 0x3000_0000;
/// How long the root task's hand-over may take to arrive.
const HAND_OVER_NS: u64 = 10_000_000_000;
/// How long the answer to `ATTACH`, and the news that the link is down after a
/// restart, wait for the link to come up. Negotiation takes about half a second
/// in QEMU and some seconds on copper. A cable that is out costs this long at
/// each start, and no more. Well inside the time `net` allows for `ATTACH`.
const LINK_WAIT_NS: u64 = 3_000_000_000;
/// The link's cause, the DMA faults and a skipped receive slot are looked at
/// this often.
const CHECK_NS: u64 = 1_000_000_000;
/// Where the kernel stops reporting a fault storm (`docs/iommu.md` 11.6).
const FAULT_LIMIT: u64 = 1024;

fn main(argument: usize) {
    for slot in [FUNCTION, BAR, SERVICE] {
        slots::reserve(slot);
    }
    match run(argument as u64) {
        Ok(()) => println!("igb: stopped"),
        Err(what) => println!("igb: {what}"),
    }
}

/// The card: its registers, its two rings, and a notification nothing signals,
/// to sleep on.
#[derive(Clone, Copy)]
struct Card {
    bar: Mapped,
    rx: Mapped,
    tx: Mapped,
    never: u64,
}

impl Card {
    fn ring(&self, ring: Ring) -> Mapped {
        match ring {
            Ring::Rx => self.rx,
            Ring::Tx => self.tx,
        }
    }

    /// Whether the card's receiver or transmitter is on.
    fn running(&mut self) -> (bool, bool) {
        (self.read32(RCTL) & RCTL_RXEN != 0, self.read32(TCTL) & TCTL_EN != 0)
    }
}

impl Hw for Card {
    fn read32(&mut self, reg: usize) -> u32 {
        self.bar.read32(reg)
    }

    fn write32(&mut self, reg: usize, value: u32) {
        self.bar.write32(reg, value)
    }

    fn load(&mut self, ring: Ring, at: usize) -> u32 {
        self.ring(ring).read32(at)
    }

    fn store(&mut self, ring: Ring, at: usize, value: u32) {
        self.ring(ring).write32(at, value)
    }

    fn notify(&mut self, reg: usize, value: u32) {
        fence(SeqCst);
        self.bar.write32(reg, value)
    }

    fn now(&mut self) -> u64 {
        clock()
    }

    fn idle(&mut self, deadline: u64, turn: u32) {
        // From a microsecond to a millisecond.
        let pause = 1000u64 << turn.min(10);
        let _ = wait_until(self.never, u64::MAX, clock().saturating_add(pause).min(deadline));
    }
}

/// Takes the root task's hand-over call: the chip its identifiers name. Only an
/// unbadged call counts, as in `vnet`.
fn hand_over() -> Result<Chip, &'static str> {
    let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
    let deadline = clock().saturating_add(HAND_OVER_NS);
    loop {
        let got = receive(SERVICE, answer, 4, deadline).map_err(|_| "no hand-over from the root task")?;
        if got.badge != 0 || got.message.label != CONFIG {
            println!("igb: refused a call before the hand-over");
            let _ = reply(answer, &Message::new(BAD, [0; 4]));
            for raw in got.message.slots.iter().filter(|&&raw| raw != NO_SLOT) {
                let _ = delete(u64::from(*raw));
            }
            continue;
        }
        let ids = got.message.words[0];
        let chip = device::identify(ids as u16, (ids >> 16) as u16);
        let _ = reply(answer, &Message::new(if chip.is_ok() { OK } else { BAD }, [0; 4]));
        return chip.map_err(|_| "the function handed over is not a card this driver serves");
    }
}

/// What lives from the hand-over to the end of the program.
struct Fixed {
    card: Card,
    chip: Chip,
    mark: Mark,
    space: u64,
    /// The stop that the next start takes.
    stopped: Option<Stopped>,
    /// One for the program (the crate's rule).
    stale: StaleSemaphore,
    /// The card did not stop: nothing it may still reach is given back.
    stuck: bool,
    /// The message interrupt, made once.
    interrupt: Option<u64>,
    /// Test kernels: stop and start the card once, under the first frame the
    /// stack sends.
    restart_once: bool,
}

fn run(argument: u64) -> Result<(), &'static str> {
    let bytes = ((argument >> PAGES_SHIFT) as usize).checked_mul(PAGE).ok_or("the BAR is too large")?;
    // The root task refuses a BAR of another size; so does this program.
    if bytes != REGISTER_BYTES {
        return Err("the BAR is not the 128 KiB of registers; refused");
    }
    let chip = hand_over()?;
    map(BAR, BAR_AT.at()).map_err(|_| "could not map the BAR")?;
    // SAFETY: `BAR` is the device's BAR, `REGISTER_BYTES` long (checked by the
    // root task against the function), mapped at `BAR_AT` just above, uncached,
    // and not unmapped while this program runs.
    let bar = unsafe { Mapped::new(BAR_AT.here(), REGISTER_BYTES) };
    // The mark now, from the kernel, not from the root task.
    let (quality, _, _) = dma_info(FUNCTION).map_err(|_| "no function")?;
    let mark = match mark_of(quality) {
        Some(mark @ (Mark::Confined | Mark::Weaker)) => mark,
        _ => return Err("the card is not confined; refused"),
    };
    // The rings' memory, mapped here only: the card gets it after the stop.
    let (rx_memory, rx) = queue_memory(RING_BYTES, RXR_AT.at())?;
    let (tx_memory, tx) = queue_memory(RING_BYTES, TXR_AT.at())?;
    let never = create_notification(BUDGET).map_err(|_| "no notification")?;
    let mut card = Card { bar, rx, tx, never };

    let (receiving, sending) = card.running();
    let stopped = device::stop(&mut card, chip).map_err(|_| "the card did not stop")?;
    let on = |on| if on { "on" } else { "off" };
    println!("igb: at the hand-over receive was {}, transmit {}; stopped and reset", on(receiving), on(sending));
    if stopped.pending() {
        println!("igb: the card still had requests pending when it was reset");
    }

    let space = dma_create(BUDGET).map_err(|_| "could not make a DMA space")?;
    // A card left running would use its old queues' addresses through the new
    // windows.
    if card.running() != (false, false) {
        return Err("WRONG, the card was not stopped before its windows");
    }
    dma_attach(space, FUNCTION).map_err(|_| "could not attach the DMA space")?;
    dma_map(space, rx_memory, RXR_IOVA, true).map_err(|_| "could not map the RX ring for the card")?;
    dma_map(space, tx_memory, TXR_IOVA, true).map_err(|_| "could not map the TX ring for the card")?;
    guarded::arm().map_err(|_| "no recovery range")?;

    let mut fixed = Fixed {
        card,
        chip,
        mark,
        space,
        stopped: Some(stopped),
        stale: StaleSemaphore::default(),
        stuck: false,
        interrupt: None,
        restart_once: argument & RESTART_ONCE != 0,
    };
    // One round for each `ATTACH`, as `vnet`'s.
    let mut attaches = Attaches::default();
    loop {
        match cycle(&mut fixed, &mut attaches)? {
            Next::Again => {}
            Next::Done => return Ok(()),
        }
    }
}

/// What is left to do after one round.
enum Next {
    /// The stack ended; wait for the next `ATTACH`.
    Again,
    /// The root task said to stop.
    Done,
}

/// Waits, for at most `LINK_WAIT_NS`, until the link is up. Whether it is.
fn wait_for_link(card: &mut Card) -> bool {
    let since = clock();
    let deadline = since.saturating_add(LINK_WAIT_NS);
    let mut turn = 0;
    loop {
        match device::link_up(card) {
            Some(true) => {
                println!("igb: link up after {} ms", (clock() - since) / 1_000_000);
                return true;
            }
            Some(false) if clock() < deadline => {
                card.idle(deadline, turn);
                turn += 1;
            }
            _ => {
                println!("igb: no link after {} ms", (clock() - since) / 1_000_000);
                return false;
            }
        }
    }
}

/// One round: bring the card up on the pools and ring an `ATTACH` brought,
/// serve that stack, and when its memory has gone leave the card stopped, the
/// pools unmapped and every capability it lent deleted.
fn cycle(fixed: &mut Fixed, attaches: &mut Attaches) -> Result<Next, &'static str> {
    let (chip, space) = (fixed.chip, fixed.space);
    let mut card = fixed.card;
    // Stopped (at the hand-over, or at the end of the last round): the rings
    // are this program's, and start from zeroes.
    card.rx.zero(0, RING_BYTES);
    card.tx.zero(0, RING_BYTES);
    let note = create_notification(BUDGET).map_err(|_| "no notification")?;
    let Some((answer, (ring_memory, rx_pool, tx_pool), bell)) = wait_attach("igb", note, attaches)? else {
        // The root task asked to stop: the card is already stopped.
        let _ = delete(note);
        return Ok(Next::Done);
    };
    // What can be wrong with what the stack lent is looked for before the card
    // is started on it. It costs the driver nothing: it waits for the next.
    let refuse = |why: &str| {
        let _ = dma_unmap(space, RX_POOL_IOVA);
        let _ = dma_unmap(space, TX_POOL_IOVA);
        turn_down("igb", why, answer, &[ring_memory, rx_pool, tx_pool, bell, answer, note]);
    };
    // The card only reads what is sent.
    if dma_map(space, rx_pool, RX_POOL_IOVA, true).is_err() || dma_map(space, tx_pool, TX_POOL_IOVA, false).is_err() {
        refuse("its pools could not be mapped for the card");
        return Ok(Next::Again);
    }
    // SAFETY: each address is a memory object the stack lent, mapped by
    // `wait_attach` with that many pages, and kept mapped until the end of this
    // round, or until the stack's memory goes, which `guarded::arm` (in `run`)
    // turns into an error, not a fault. The ring is shared with the stack; the
    // RX pool is also written by the card through its DMA window and the TX
    // pool is also read by it, which is why the ring crate copies each byte out
    // once and treats everything in them as hostile.
    let (region, rx_region, tx_region) = unsafe {
        (
            Region::new(RING_AT.here() as *mut u8, RING_PAGES * PAGE).map_err(|_| "ring region")?,
            Region::new(RX_POOL_AT.here() as *mut u8, POOL_PAGES * PAGE).map_err(|_| "RX pool region")?,
            Region::new(TX_POOL_AT.here() as *mut u8, POOL_PAGES * PAGE).map_err(|_| "TX pool region")?,
        )
    };
    // The stack laid the ring out; `attach` checks its header like any peer's.
    let Ok(server) = Server::attach(region, NoBell(Some(bell)), 0) else {
        refuse("its ring is not a ring");
        return Ok(Next::Again);
    };

    let stopped = fixed.stopped.take().ok_or("the card was not stopped")?;
    let rings = Rings { rx: RXR_IOVA, tx: TXR_IOVA };
    let up = match device::start(&mut card, chip, stopped, rings, &mut fixed.stale) {
        Ok(up) => up,
        Err(failed) => {
            println!("igb: the card did not start: {failed:?}");
            let _ = device::stop(&mut card, chip);
            return Err("the card was refused at the start");
        }
    };
    let m = up.mac;
    println!(
        "igb: {} {}, MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}, PHY {:?}",
        match chip {
            Chip::I82576 => "82576",
            Chip::I210 => "I210",
        },
        if fixed.mark == Mark::Confined { "CONFINED" } else { "WEAKER" },
        m[0], m[1], m[2], m[3], m[4], m[5],
        up.phy,
    );
    if !up.configured {
        println!("igb: the chip did not say its PHY configuration was done");
    }
    let link = wait_for_link(&mut card);

    let mut driver = Driver {
        fixed,
        card,
        ring_region: region,
        rx: Rx::new(RX_POOL_IOVA),
        tx: Tx::new(TX_POOL_IOVA),
        server,
        pools: Pools::new(Some(rx_region), Some(tx_region)),
        rx_tag: [0; 256],
        tx_tag: [0; 256],
        mac: up.mac,
        up: link,
        told: link,
        grace: 0,
        link_cause: false,
        checked: clock(),
        resets: Resets::default(),
        stall: Stall::default(),
        tx_progress: false,
        note,
        counts: Counts::default(),
        faults: 0,
        backlog: Backlog::default(),
        wakes: Wakes::default(),
        #[cfg(feature = "net-crash-test")]
        alarm: Default::default(),
    };
    driver.arm(true);
    driver.backlog.link();
    // The stack's memory may have gone while the link was waited for: the card
    // is then stopped below, as at the end of any round.
    let outcome = match driver.flush() {
        Ok(()) => answer_attach("igb", answer, note, driver.mac, driver.told).and_then(|()| serve_stack(&mut driver)),
        Err(_) => {
            println!("igb: the ring broke before the ATTACH was answered");
            let _ = reply(answer, &Message::new(BAD, [0; 4]));
            Err(RING_BROKE)
        }
    };

    // Stop the card before the stack's memory, or this program's, goes.
    let stopped = if driver.fixed.stuck { None } else { device::stop(&mut card, chip).ok() };
    let faults = dma_info(FUNCTION).map_or(u64::MAX, |(_, faults, _)| faults);
    let c = driver.counts;
    println!(
        "igb: {} frames received, {} sent, {} runts, {} resets, {} message interrupts, {} DMA faults",
        c.received,
        c.sent,
        driver.rx.counts().runt,
        driver.resets.total(),
        c.interrupts,
        faults
    );
    println!(
        "igb: transmit: {} asked, {} completed, {} with the card, {} dropped with the link down",
        c.asked,
        c.completed,
        driver.tx.outstanding(),
        c.down
    );
    let Some(stopped) = stopped else {
        println!("igb: the card did not stop");
        return Err("the card may still write: ending");
    };
    println!("igb: device reset at the end");
    drop(driver);
    fixed.stopped = Some(stopped);
    let _ = dma_unmap(space, RX_POOL_IOVA);
    let _ = dma_unmap(space, TX_POOL_IOVA);
    for slot in [ring_memory, rx_pool, tx_pool, bell, answer, note] {
        let _ = delete(slot);
    }
    // A stack's doing is not the card's: wait for the next one.
    match outcome {
        Ok(()) | Err(STACK_BROKE | RING_BROKE) => Ok(Next::Again),
        Err(other) => Err(other),
    }
}

#[derive(Clone, Copy, Default)]
struct Counts {
    received: u64,
    /// Frames the stack's completion ring had no room for.
    dropped: u64,
    sent: u64,
    interrupts: u64,
    /// Frames the stack asked to send, and transmit buffers given back to it.
    /// The difference is what the card holds.
    asked: u64,
    completed: u64,
    /// Of those asked, not sent because the link was down.
    down: u64,
}

/// The serving end: the card on one side, the stack's ring on the other.
struct Driver<'a> {
    fixed: &'a mut Fixed,
    card: Card,
    ring_region: Region,
    rx: Rx,
    tx: Tx,
    server: Server<NoBell>,
    pools: Pools,
    /// The stack's tags, echoed in completions.
    rx_tag: [u64; 256],
    tx_tag: [u64; 256],
    mac: [u8; 6],
    /// The link as the card last said it was, and as the stack was told.
    up: bool,
    told: bool,
    /// Until then a link that is down is not told: it is coming back from a
    /// restart.
    grace: u64,
    /// The card may have a link cause to read.
    link_cause: bool,
    checked: u64,
    resets: Resets,
    stall: Stall,
    tx_progress: bool,
    note: u64,
    counts: Counts,
    /// DMA faults the kernel had counted at the last look.
    faults: u64,
    backlog: Backlog,
    wakes: Wakes,
    #[cfg(feature = "net-crash-test")]
    alarm: user::crashtest::Alarm,
}

/// What a received frame needs, borrowed apart from the RX ring.
struct RxSide<'a> {
    server: &'a mut Server<NoBell>,
    rx_tag: &'a [u64; 256],
    counts: &'a mut Counts,
    broken: bool,
}

impl RxSink for RxSide<'_> {
    fn frame(&mut self, id: u16, length: usize) -> bool {
        let d = Descriptor {
            opcode: RX_DONE,
            tag: self.rx_tag[usize::from(id)],
            pool: 0,
            // The buffer's start and the frame's bytes: the card received past
            // the first `HEADER` bytes, and the stack reads `offset + HEADER`.
            length: length as u32,
            offset: u64::from(id) * BUFFER as u64,
            ..Descriptor::default()
        };
        match self.server.try_post(&d) {
            Ok(true) => {
                self.counts.received += 1;
                true
            }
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
}

impl Driver<'_> {
    /// Binds the message to this round's notification. Without one the driver
    /// polls.
    fn arm(&mut self, say: bool) {
        let interrupt = match self.fixed.interrupt {
            Some(interrupt) => interrupt,
            None => match message(FUNCTION) {
                Ok(interrupt) => interrupt,
                Err(_) => {
                    println!("igb: no message interrupt; polling every millisecond");
                    return;
                }
            },
        };
        if interrupt_bind(interrupt, self.note, 1).is_err() {
            self.fixed.interrupt = None;
            println!("igb: could not bind the message interrupt; polling every millisecond");
            return;
        }
        self.fixed.interrupt = Some(interrupt);
        if say {
            println!("igb: the RX interrupt is the device's message");
        }
    }

    /// The transmit buffer `id` is the stack's again.
    fn pay(&mut self, id: u16) {
        self.counts.completed += 1;
        self.backlog.tx_done(id);
    }

    fn flush(&mut self) -> Result<(), Stop> {
        flush(&mut self.backlog, &mut self.server, &self.tx_tag, self.told, self.mac, self.resets.total())
    }

    /// Tells the stack of the link, if it differs from what it was told.
    fn tell(&mut self, now: u64) {
        if self.up != self.told && (self.up || now >= self.grace) {
            self.told = self.up;
            println!("igb: link {}", if self.up { "up" } else { "down" });
            self.backlog.link();
        }
    }

    fn look_at_link(&mut self) {
        if let Some(up) = device::link_up(&mut self.card) {
            self.up = up;
        }
    }

    /// Stops the card and brings it up again on the same rings and pools. RX
    /// buffers it held are given again; TX buffers it held are completed to the
    /// stack as sent. `test` is the restart the test kernels ask for.
    fn restart(&mut self, test: bool) -> Result<(), Stop> {
        let chip = self.fixed.chip;
        let Ok(stopped) = device::stop(&mut self.card, chip) else {
            self.fixed.stuck = true;
            return Err(Stop::Retired("the card did not stop"));
        };
        let rx_held = self.rx.reset(&mut self.card);
        let tx_held = self.tx.reset(&mut self.card);
        if test {
            // As a holder ended in the middle of a bring-up would leave the
            // software semaphore: the start has to get past it.
            let _ = self.card.read32(SWSM);
        }
        let rings = Rings { rx: RXR_IOVA, tx: TXR_IOVA };
        if let Err(failed) = device::start(&mut self.card, chip, stopped, rings, &mut self.fixed.stale) {
            println!("igb: the card did not start again: {failed:?}");
            self.retire();
            return Err(Stop::Retired("the card did not start again"));
        }
        if test {
            // Reading takes it if it is free, so it is given back.
            if self.card.read32(SWSM) & SWSM_SMBI != 0 {
                println!("igb: WRONG, the semaphore is still held after the start");
            }
            self.card.write32(SWSM, 0);
        }
        let now = clock();
        self.up = false;
        self.look_at_link();
        self.grace = now.saturating_add(LINK_WAIT_NS);
        self.checked = now;
        self.arm(false);
        self.rx.repost(&mut self.card, rx_held);
        for id in bits(tx_held) {
            self.pay(id);
        }
        Ok(())
    }

    /// No more restarts: the card stopped, and `GONE` to the stack.
    fn retire(&mut self) {
        if device::stop(&mut self.card, self.fixed.chip).is_err() {
            self.fixed.stuck = true;
        }
        self.backlog.gone();
        let _ = self.flush();
    }

    /// What the stack asks to send: checked as `vnet` checks it, then given to
    /// the card, or completed at once.
    fn transmit(&mut self, d: &Descriptor) -> Result<(), Stop> {
        let pool = self.pools.get(1).map_err(|_| Stop::Ring)?.len();
        let id = self.tx.check(pool, d.offset, d.length);
        let id = id.and_then(|id| if d.pool == 1 { Ok(id) } else { Err(Misuse::Offset) });
        let id = id.map_err(Stop::Stack)?;
        // The stack checks its own header; so does the driver.
        let mut header = [0u8; HEADER];
        let probe = Descriptor { pool: 1, offset: d.offset, length: HEADER as u32, ..Descriptor::default() };
        self.pools.copy_out(&probe, &mut header).map_err(|_| Stop::Ring)?;
        tx_header(&header).map_err(Stop::Stack)?;
        self.tx_tag[usize::from(id)] = d.tag;
        self.counts.asked += 1;
        if core::mem::take(&mut self.fixed.restart_once) {
            println!("igb: self-test: one restart on purpose");
            self.restart(true)?;
        }
        // A card without a link would keep the frame and send it when the link
        // comes back, however old.
        if !self.up {
            self.counts.down += 1;
            self.pay(id);
            return Ok(());
        }
        match self.tx.post(&mut self.card, id, d.length).map_err(Stop::Stack)? {
            Sent::Queued => self.counts.sent += 1,
            Sent::Dropped => self.pay(id),
        }
        Ok(())
    }

    fn completions(&mut self, now: u64) -> Result<bool, Stop> {
        let mut side = RxSide { server: &mut self.server, rx_tag: &self.rx_tag, counts: &mut self.counts, broken: false };
        let rx = self.rx.wake(&mut self.card, &mut side);
        if side.broken {
            return Err(Stop::Ring);
        }
        let mut done = [0u16; PER_WAKE];
        let mut n = 0;
        let tx = self.tx.reap(&mut self.card, |id| {
            done[n] = id;
            n += 1;
        });
        self.tx_progress = tx.taken > 0;
        for &id in &done[..n] {
            self.pay(id);
        }
        match rx {
            Ok(rx) => Ok(rx.more || tx.more),
            Err(violation) => {
                println!("igb: the card broke a ring rule ({violation:?}); restarting it");
                self.recover(now)?;
                Ok(true)
            }
        }
    }

    /// Once a second: the link's cause, the DMA faults, and a card that
    /// completes receive slots out of order.
    fn check(&mut self, now: u64) -> Result<(), Stop> {
        if now.saturating_sub(self.checked) < CHECK_NS {
            return Ok(());
        }
        self.checked = now;
        self.link_cause = true;
        if let Ok((_, faults, _)) = dma_info(FUNCTION)
            && faults > self.faults
        {
            println!("igb: {faults} DMA faults");
            self.faults = faults;
            if faults >= FAULT_LIMIT {
                self.retire();
                return Err(Stop::Retired("a storm of DMA faults"));
            }
        }
        if let Err(violation) = self.rx.look(&mut self.card) {
            println!("igb: the card broke a ring rule ({violation:?}); restarting it");
            self.recover(now)?;
        }
        Ok(())
    }
}

impl Served for Driver<'_> {
    const NAME: &'static str = "igb";

    fn note(&self) -> u64 {
        self.note
    }

    fn ring_region(&self) -> Region {
        self.ring_region
    }

    /// Takes at most `PER_WAKE` descriptors from the stack. Whether any came.
    fn serve(&mut self) -> Result<bool, Stop> {
        let mut any = false;
        for _ in 0..PER_WAKE {
            let d = match self.server.try_receive() {
                Ok(Some(d)) => d,
                Ok(None) => break,
                Err(_) => return Err(Stop::Ring),
            };
            match d.opcode {
                RX_POST => {
                    let pool = self.pools.get(0).map_err(|_| Stop::Ring)?.len();
                    let id = self.rx.check(pool, d.offset, d.length);
                    let id = id.and_then(|id| if d.pool == 0 { Ok(id) } else { Err(Misuse::Offset) });
                    let id = id.map_err(Stop::Stack)?;
                    self.rx_tag[usize::from(id)] = d.tag;
                    self.rx.post(&mut self.card, id).map_err(Stop::Stack)?;
                }
                OP_TX => self.transmit(&d)?,
                #[cfg(feature = "net-crash-test")]
                user::link::vnet::TEST_CRASH => self.alarm.set("igb", d.inline[0]),
                _ => return Err(Stop::Stack(Misuse::Opcode)),
            }
            any = true;
        }
        self.rx.publish(&mut self.card);
        self.tx.publish(&mut self.card);
        Ok(any)
    }

    fn device(&mut self, now: u64) -> Result<bool, Stop> {
        self.flush()?;
        let more = self.completions(now)?;
        self.check(now)?;
        if core::mem::take(&mut self.link_cause) && device::link_changed(&mut self.card) {
            let was_up = self.up;
            self.look_at_link();
            // The card would keep what it holds and send it when the link is
            // back, however old, and maybe on another network.
            if was_up && !self.up && self.tx.outstanding() > 0 {
                println!("igb: the link went down with {} frames unsent; restarting the card", self.tx.outstanding());
                self.restart(false)?;
                // This link was not lost by the restart: it is told at once.
                self.grace = 0;
                self.backlog.link();
            }
        }
        self.tell(now);
        self.flush()?;
        Ok(more)
    }

    fn stalled(&mut self, now: u64) -> bool {
        // A link that is down stalls nothing.
        self.stall.stalled(now, self.tx.outstanding() > 0, self.tx_progress, self.up)
    }

    fn recover(&mut self, now: u64) -> Result<(), Stop> {
        if !self.resets.allow(now) {
            self.retire();
            return Err(Stop::Retired("three resets in a minute"));
        }
        self.restart(false)?;
        // The reset count changed.
        self.backlog.link();
        self.flush()
    }

    /// Many wakes with nothing to do mask the message and poll with back-off.
    fn pace(&mut self, woke: bool, progress: bool) -> Action {
        let action = self.wakes.observe(woke, progress);
        match action {
            Action::Masked(_) => device::mask(&mut self.card),
            Action::Unmask => {
                device::unmask(&mut self.card);
                if let Some(interrupt) = self.fixed.interrupt {
                    let _ = interrupt_ack(interrupt);
                }
            }
            Action::Interrupts => {}
        }
        action
    }

    fn has_interrupt(&self) -> bool {
        self.fixed.interrupt.is_some()
    }

    fn interrupted(&mut self) {
        self.counts.interrupts += 1;
        self.link_cause = true;
        if !self.wakes.polling()
            && let Some(interrupt) = self.fixed.interrupt
        {
            let _ = interrupt_ack(interrupt);
        }
    }

    #[cfg(feature = "net-crash-test")]
    fn alarm(&mut self) -> &mut user::crashtest::Alarm {
        &mut self.alarm
    }
}

// The tags are one for each buffer of the two pools.
const _: () = assert!(BUFFERS == 256);

const _: () = assert!(user::mapping::apart(&[BAR_AT, RXR_AT, TXR_AT, user::netserve::RING_AT, user::netserve::RX_POOL_AT, user::netserve::TX_POOL_AT]));
