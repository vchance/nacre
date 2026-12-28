//! A USB network adapter, CDC-ECM or CDC-NCM (`docs/design-usb.md` 7.4,
//! stage U10): over a pipe session to `xhci` on one side, and `vnet`'s frame
//! ring to `net` on the other. What is done with the adapter is the crate
//! `nacre-usbnic`: its `Adapter` for the start and the framing, its `engine`
//! for the slots, the order, the recovery and the limits. This program gives
//! them the two rings and the pools.
//!
//! It holds no device and no DMA space (`user::link::usb::adapter`). The root
//! task is to start it only for the port `usb-net=` names; no kernel starts it
//! yet (design 7.4, "to be joined").
#![no_std]
#![no_main]

use user::mapping::Addr;
use user::mapping::Spot;
use core::sync::atomic::{fence, Ordering::{Relaxed, SeqCst}};

use nacre_usb::request::Setup;
use nacre_usb::{CONFIGURATION_MAX, Speed};
use nacre_usbnic::engine::{
    self, Bounded, Buffers, End, Engine, How, Io, Notice, Post, Stack, CONTROL_AT, INTERRUPT_AT, POOL_USED, SEND_NS,
    SLOT_BYTES,
};
use nacre_usbnic::{Adapter, Pipe, PipeError, Target};
use nacre_virtio::net::{tx_header, Action, Attaches, Misuse, BUFFER, HEADER};
use ring::{Bell, Client, Descriptor, Pools, Region, Server, Word};
use user::link::usb::{
    self as link, adapter::{ALIVE, DOORBELL, REPORT, SERVICE, XHCI}, disk::{AGAIN, FAILED, READY}, status, ATTACH,
    CANCEL, CLEAR, CLEAR_LEAST_NS, COMPLETE, CONTROL, DONE, GONE_NOW, IN, OUT, POOL_BYTES, POOL_PAGES as USB_POOL_PAGES,
    RING_PAGES as USB_RING_PAGES, SUBMIT,
};
use user::link::vnet::{POOL_PAGES, RING_PAGES, RX_DONE, RX_POST, TX as OP_TX};
use user::netserve::{
    answer_attach, flush, serve_stack, turn_down, wait_attach, NoBell, Served, Stop, RING_AT, RING_BROKE, RX_POOL_AT,
    STACK_BROKE, TX_POOL_AT,
};
use user::rights::SIGNAL;
use user::sync::Mutex;
use user::{
    allocate, call, clock, create_notification, delete, derive, guarded, map, println, signal, slots, wait_until,
    Message, BUDGET,
};

user::program!(main);

const PAGE: usize = 4096;
/// Where `xhci`'s side is mapped: its ring, the pool the controller writes and
/// the one it reads. The stack's are where `netserve` puts them.
const USB_RING_AT: Spot = Spot::new(0x5000_0000, 16 << 20);
const IN_AT: Spot = Spot::new(0x5100_0000, 16 << 20);
const OUT_AT: Spot = Spot::new(0x5200_0000, 16 << 20);
const _: () = assert!(POOL_USED <= POOL_BYTES);
/// The bit of the notification that `xhci` signals: `netserve`'s bit of a
/// device's message.
const BIT_XHCI: u64 = 1;
/// The longest wait without a word that this program is alive.
const BEAT_NS: u64 = 500_000_000;
const ATTACH_NS: u64 = 10_000_000_000;
const REPORT_NS: u64 = 10_000_000_000;
/// How long past a control request's limit its answer is waited for.
const WAIT_MORE_NS: u64 = 2_000_000_000;
/// The most taken from either ring in a pass.
const PER_PASS: usize = 64;

static BUFFERS: Mutex<Buffers> = Mutex::new(Buffers::new());

struct Doorbell;

impl Bell for Doorbell {
    type Error = ();
    fn wait(&mut self) -> Result<(), ()> {
        // Only the calls that do not block are used.
        Err(())
    }
    fn signal(&mut self) -> Result<(), ()> {
        signal(DOORBELL).map_err(drop)
    }
}

/// The session to the adapter.
struct Session {
    client: Client<Doorbell>,
    ring: Region,
    note: u64,
    tag: u64,
    gone: bool,
}

impl Session {
    fn submit(&mut self, mut d: Descriptor) -> Option<u64> {
        self.tag += 1;
        d.tag = self.tag;
        if self.gone || !matches!(self.client.try_submit(&d), Ok(true)) {
            self.gone = true;
            return None;
        }
        Some(d.tag)
    }

    /// The next answer that has come.
    fn next(&mut self) -> Option<Descriptor> {
        loop {
            match self.client.try_complete() {
                Ok(Some(d)) if d.opcode == DONE => return Some(d),
                Ok(Some(d)) if d.opcode == GONE_NOW => self.gone = true,
                Ok(Some(_)) => {}
                Ok(None) => return None,
                Err(_) => {
                    self.gone = true;
                    return None;
                }
            }
        }
    }

    /// Says that a signal is wanted; the ring is to be looked at once more.
    fn arm(&self) {
        let _ = self.ring.store_at(Word::ClientWake.offset(), 1, Relaxed);
        fence(SeqCst);
    }

    /// Submits `d` and waits for its answer: the bytes moved, or why not. No
    /// transfer is under way while one of these is.
    fn run(&mut self, d: Descriptor, limit: u64) -> Result<usize, PipeError> {
        let length = d.length as usize;
        let tag = self.submit(d).ok_or(PipeError::Gone)?;
        let deadline = clock().saturating_add(limit).saturating_add(WAIT_MORE_NS);
        let done = loop {
            let mut found = self.next();
            if found.is_none() {
                self.arm();
                found = self.next();
            }
            match found {
                Some(done) if done.tag == tag => break done,
                Some(_) => continue,
                None => {}
            }
            if self.gone || clock() >= deadline {
                self.gone = true;
                return Err(PipeError::Gone);
            }
            let _ = signal(ALIVE);
            let _ = wait_until(self.note, BIT_XHCI, deadline.min(clock().saturating_add(BEAT_NS)));
        };
        match done.flags {
            status::OK => Ok((done.length as usize).min(length)),
            status::STALL | status::HALTED => Err(PipeError::Stall),
            status::TIMEOUT => Err(PipeError::Timeout),
            status::GONE | status::LOST => {
                self.gone = true;
                Err(PipeError::Gone)
            }
            _ => Err(PipeError::Failed),
        }
    }
}

/// Copies from the pool the controller writes, after a transfer's `DONE`.
fn from_pool(at: usize, to: &mut [u8]) {
    assert!(at + to.len() <= POOL_BYTES);
    // SAFETY: the pool is mapped at `IN_AT` for this program's whole life,
    // `POOL_BYTES` long, and `to` is its own memory, apart from it. The
    // controller does not write this range once `xhci` has answered; a
    // controller that does anyway changes only what is copied.
    unsafe { core::ptr::copy_nonoverlapping((IN_AT.here() + at) as *const u8, to.as_mut_ptr(), to.len()) }
}

fn to_pool(at: usize, from: &[u8]) {
    assert!(at + from.len() <= POOL_BYTES);
    // SAFETY: as in `from_pool`, the pool at `OUT_AT`, which no one writes but
    // this program.
    unsafe { core::ptr::copy_nonoverlapping(from.as_ptr(), (OUT_AT.here() + at) as *mut u8, from.len()) }
}

impl Pipe for Session {
    fn control(&mut self, setup: Setup, data: &mut [u8], timeout_ns: u64) -> Result<usize, PipeError> {
        let length = usize::from(setup.length);
        if length > data.len() || length > CONFIGURATION_MAX {
            return Err(PipeError::Failed);
        }
        if !setup.is_in() {
            to_pool(CONTROL_AT, &data[..length]);
        }
        let moved = self.run(
            Descriptor {
                opcode: CONTROL,
                pool: u32::from(!setup.is_in()),
                offset: CONTROL_AT as u64,
                length: length as u32,
                inline: [u64::from_le_bytes(setup.to_bytes()), timeout_ns, 0, 0],
                ..Descriptor::default()
            },
            timeout_ns,
        )?;
        if setup.is_in() {
            from_pool(CONTROL_AT, &mut data[..moved]);
        }
        Ok(moved)
    }

    fn clear_halt(&mut self, endpoint: u8, timeout_ns: u64) -> Result<(), PipeError> {
        // A clear that does not end in its limit resets the device.
        let limit = timeout_ns.max(CLEAR_LEAST_NS);
        let d = Descriptor { opcode: CLEAR, inline: [u64::from(endpoint), limit, 0, 0], ..Descriptor::default() };
        self.run(d, limit).map(drop)
    }

    fn now_ns(&mut self) -> u64 {
        clock()
    }
}

impl Io for Session {
    fn post(&mut self, post: Post) -> Option<u64> {
        let transfer = |opcode, endpoint: u8, pool, offset: usize, length: usize, limit| Descriptor {
            opcode,
            pool,
            offset: offset as u64,
            length: length as u32,
            inline: [u64::from(endpoint), limit, 0, 0],
            ..Descriptor::default()
        };
        self.submit(match post {
            // No limit: a quiet link is not a fault.
            Post::Receive { endpoint, slot, length } => transfer(IN, endpoint, 0, slot * SLOT_BYTES, length, 0),
            Post::Interrupt { endpoint, length } => transfer(IN, endpoint, 0, INTERRUPT_AT, length, 0),
            Post::Send { endpoint, slot, length } => transfer(OUT, endpoint, 1, slot * SLOT_BYTES, length, SEND_NS),
            Post::Cancel { endpoint } => transfer(CANCEL, endpoint, 0, 0, 0, 0),
        })
    }

    fn received(&mut self, slot: usize, into: &mut [u8]) {
        from_pool(slot * SLOT_BYTES, into);
    }

    fn notified(&mut self, into: &mut [u8]) {
        from_pool(INTERRUPT_AT, into);
    }

    fn fill(&mut self, slot: usize, bytes: &[u8]) {
        to_pool(slot * SLOT_BYTES, bytes);
    }

    fn answer(&mut self) -> Option<(u64, How, usize)> {
        let done = self.next()?;
        let how = match done.flags {
            status::OK => How::Ok,
            status::CANCELLED | status::TIMEOUT => How::Cut,
            status::GONE | status::LOST => How::Gone,
            _ => How::Failed,
        };
        Some((done.tag, how, done.length as usize))
    }

    fn gone(&self) -> bool {
        self.gone
    }
}

/// The stack's side of one round.
struct Peer {
    server: Server<NoBell>,
    pools: Pools,
    /// The stack's tags, echoed in completions.
    rx_tag: [u64; 256],
    tx_tag: [u64; 256],
    /// Its ring or memory broke.
    broken: bool,
}

impl Stack for Peer {
    fn frame(&mut self, id: u16, into: &mut [u8]) -> bool {
        let offset = u64::from(id) * BUFFER as u64 + HEADER as u64;
        let d = Descriptor { pool: 1, offset, length: into.len() as u32, ..Descriptor::default() };
        let copied = self.pools.copy_out(&d, into).is_ok();
        self.broken |= !copied;
        copied
    }

    fn deliver(&mut self, id: u16, frame: &[u8]) -> bool {
        let offset = u64::from(id) * BUFFER as u64;
        if self.pools.write(0, offset + HEADER as u64, frame).is_err() {
            self.broken = true;
            return false;
        }
        let d = Descriptor {
            opcode: RX_DONE,
            tag: self.rx_tag[usize::from(id)],
            pool: 0,
            offset,
            length: frame.len() as u32,
            ..Descriptor::default()
        };
        match self.server.try_post(&d) {
            Ok(posted) => posted,
            Err(_) => {
                self.broken = true;
                false
            }
        }
    }
}

/// The serving end: the adapter on one side, the stack's ring on the other.
struct Driver<'a, 'b> {
    engine: &'a mut Engine<'b, Bounded<Session>>,
    peer: Peer,
    ring_region: Region,
    note: u64,
    alive_at: u64,
    #[cfg(feature = "net-crash-test")]
    alarm: user::crashtest::Alarm,
}

fn over(end: End) -> Stop {
    Stop::Retired(match end {
        End::Removed => "the adapter left",
        End::Failed => "the adapter is given up",
    })
}

impl Driver<'_, '_> {
    fn flush(&mut self) -> Result<(), Stop> {
        let (up, mac) = (self.engine.link(), self.engine.mac());
        flush(self.engine.backlog(), &mut self.peer.server, &self.peer.tx_tag, up, mac, 0)
    }

    /// Takes the adapter's answers and moves what they allow. Whether any
    /// came or anything moved.
    fn turn(&mut self) -> Result<bool, End> {
        let mut any = false;
        for _ in 0..PER_PASS {
            if !self.engine.take()? {
                break;
            }
            any = true;
        }
        any |= self.engine.pump(&mut self.peer)?;
        while let Some(notice) = self.engine.notice() {
            say(notice);
        }
        Ok(any)
    }

    /// The adapter is over: the stack is told that the link is down, which it
    /// stays until another driver is attached.
    fn end(&mut self, end: End) -> Stop {
        let mac = self.engine.mac();
        let backlog = self.engine.backlog();
        backlog.link();
        let _ = flush(backlog, &mut self.peer.server, &self.peer.tx_tag, false, mac, 0);
        over(end)
    }
}

fn say(notice: Notice) {
    match notice {
        Notice::Link(up) => println!("usbnet: link {}", if up { "up" } else { "down" }),
        Notice::Speed(down, up) => {
            println!("usbnet: {} Mbit/s in, {} Mbit/s out", down / 1_000_000, up / 1_000_000)
        }
        Notice::Dropped(n) => println!("usbnet: {n} blocks or frames dropped"),
        Notice::Recovered => println!("usbnet: a transfer failed; the adapter was recovered"),
    }
}

impl Served for Driver<'_, '_> {
    const NAME: &'static str = "usbnet";

    fn note(&self) -> u64 {
        self.note
    }

    fn ring_region(&self) -> Region {
        self.ring_region
    }

    fn serve(&mut self) -> Result<bool, Stop> {
        let mut any = false;
        for _ in 0..PER_PASS {
            let d = match self.peer.server.try_receive() {
                Ok(Some(d)) => d,
                Ok(None) => break,
                Err(_) => return Err(Stop::Ring),
            };
            match d.opcode {
                RX_POST => {
                    let pool = self.peer.pools.get(0).map_err(|_| Stop::Ring)?.len();
                    let id = self.engine.rx_post(pool, d.pool, d.offset, d.length).map_err(Stop::Stack)?;
                    self.peer.rx_tag[usize::from(id)] = d.tag;
                }
                OP_TX => {
                    let pool = self.peer.pools.get(1).map_err(|_| Stop::Ring)?.len();
                    let id = self.engine.send(pool, d.pool, d.offset, d.length).map_err(Stop::Stack)?;
                    let mut header = [0u8; HEADER];
                    let probe =
                        Descriptor { pool: 1, offset: d.offset, length: HEADER as u32, ..Descriptor::default() };
                    self.peer.pools.copy_out(&probe, &mut header).map_err(|_| Stop::Ring)?;
                    tx_header(&header).map_err(Stop::Stack)?;
                    self.peer.tx_tag[usize::from(id)] = d.tag;
                }
                #[cfg(feature = "net-crash-test")]
                user::link::vnet::TEST_CRASH => self.alarm.set("usbnet", d.inline[0]),
                _ => return Err(Stop::Stack(Misuse::Opcode)),
            }
            any = true;
        }
        Ok(any)
    }

    fn device(&mut self, now: u64) -> Result<bool, Stop> {
        if now >= self.alive_at {
            self.alive_at = now.saturating_add(BEAT_NS);
            let _ = signal(ALIVE);
        }
        self.flush()?;
        let mut more = match self.turn() {
            Ok(any) => any,
            Err(end) => return Err(self.end(end)),
        };
        // Before the loop may sleep: `xhci` is told that a signal is wanted,
        // and what came meanwhile is taken.
        self.engine.adapter().pipe().pipe.arm();
        more |= match self.turn() {
            Ok(any) => any,
            Err(end) => return Err(self.end(end)),
        };
        if self.peer.broken {
            return Err(Stop::Ring);
        }
        self.flush()?;
        Ok(more)
    }

    /// Every transfer to the adapter has a time limit of its own.
    fn stalled(&mut self, _now: u64) -> bool {
        false
    }

    fn recover(&mut self, _now: u64) -> Result<(), Stop> {
        Ok(())
    }

    fn pace(&mut self, _woke: bool, _progress: bool) -> Action {
        Action::Interrupts
    }

    fn has_interrupt(&self) -> bool {
        true
    }

    fn interrupted(&mut self) {}

    #[cfg(feature = "net-crash-test")]
    fn alarm(&mut self) -> &mut user::crashtest::Alarm {
        &mut self.alarm
    }
}

enum Refused {
    Again,
    Failed(&'static str),
}

/// `pages` pages of this program's budget, mapped at `at`: the capability.
fn memory(pages: usize, at: Addr) -> Result<u64, Refused> {
    let memory = allocate(pages).map_err(|_| Refused::Failed("no memory"))?;
    map(memory, at).map_err(|_| Refused::Failed("could not map its memory"))?;
    Ok(memory)
}

/// Lays the ring out and attaches it: the session and what it is of.
fn attach(note: u64) -> Result<(Session, Target), Refused> {
    let interface_of = |word: u64| word as u8;
    let ring = memory(USB_RING_PAGES, USB_RING_AT.at())?;
    let wake = derive(note, SIGNAL, BIT_XHCI).map_err(|_| Refused::Failed("no signal"))?;
    // SAFETY: the ring's pages, mapped writable above for this program's whole
    // life and shared only with `xhci`, which the ring crate treats as hostile.
    let region = unsafe { Region::new(USB_RING_AT.here() as *mut u8, USB_RING_PAGES * PAGE) }
        .map_err(|_| Refused::Failed("no ring"))?;
    ring::init(region, SUBMIT, COMPLETE).map_err(|_| Refused::Failed("the ring could not be laid out"))?;
    let message = Message::new(ATTACH, [USB_RING_PAGES as u64, USB_POOL_PAGES as u64, USB_POOL_PAGES as u64, 0])
        .with_capabilities(&[ring as u16, wake as u16], false);
    signal(DOORBELL).map_err(|_| Refused::Failed("could not ring xhci"))?;
    let answer = call(XHCI, &message, 2, clock().saturating_add(ATTACH_NS))
        .map_err(|_| Refused::Failed("xhci does not answer"))?;
    match answer.label {
        link::OK => {}
        link::AGAIN | link::GONE => return Err(Refused::Again),
        _ => return Err(Refused::Failed("xhci refused the session")),
    }
    // The pools are `xhci`'s memory, lent with the answer.
    for (slot, at) in answer.slots.into_iter().zip([IN_AT.at(), OUT_AT.at()]) {
        map(u64::from(slot), at).map_err(|_| Refused::Failed("could not map a pool"))?;
    }
    let what = answer.words[0];
    let speed = match (what >> 24) as u8 {
        1 => Speed::Low,
        2 => Speed::Full,
        3 => Speed::High,
        4 => Speed::Super,
        _ => return Err(Refused::Failed("no such speed")),
    };
    let target = Target { interface: interface_of(what), configuration: (what >> 32) as u8, speed };
    let client = Client::attach(region, Doorbell, 0).map_err(|_| Refused::Failed("the ring is not a ring"))?;
    Ok((Session { client, ring: region, note, tag: 0, gone: false }, target))
}

fn report(label: u32) {
    let _ = call(REPORT, &Message::new(label, [0; 4]), 0, clock().saturating_add(REPORT_NS));
}

/// Serves one stack after another until the adapter is over or the root task
/// says to stop.
fn serve(
    engine: &mut Engine<'_, Bounded<Session>>,
    note: u64,
    #[cfg(feature = "net-crash-test")] refuses: bool,
) -> Result<(), &'static str> {
    let mut attaches = Attaches::default();
    loop {
        let Some((answer, (ring_memory, rx_pool, tx_pool), bell)) = wait_attach("usbnet", note, &mut attaches)? else {
            engine.adapter().stop();
            return Ok(());
        };
        let lent = [ring_memory, rx_pool, tx_pool, bell, answer];
        #[cfg(feature = "net-crash-test")]
        if refuses {
            turn_down("usbnet", "the boot options ask it to refuse", answer, &lent);
            continue;
        }
        // SAFETY: each address is a memory object the stack lent, mapped by
        // `wait_attach` with that many pages and kept mapped until the end of
        // this round, or until the stack's memory goes, which `guarded::arm`
        // turns into an error, not a fault. All three are shared with the
        // stack, and the ring crate copies each byte out once and treats what
        // is in them as hostile.
        let regions = unsafe {
            (
                Region::new(RING_AT.here() as *mut u8, RING_PAGES * PAGE),
                Region::new(RX_POOL_AT.here() as *mut u8, POOL_PAGES * PAGE),
                Region::new(TX_POOL_AT.here() as *mut u8, POOL_PAGES * PAGE),
            )
        };
        let (Ok(region), Ok(rx), Ok(tx)) = regions else {
            return Err("no region");
        };
        let Ok(server) = Server::attach(region, NoBell(Some(bell)), 0) else {
            turn_down("usbnet", "its ring is not a ring", answer, &lent);
            continue;
        };
        if let Err(end) = engine.attach() {
            let why = match end {
                End::Removed => "the adapter left",
                End::Failed => "the adapter is given up",
            };
            turn_down("usbnet", why, answer, &lent);
            return Err(why);
        }
        let peer =
            Peer { server, pools: Pools::new(Some(rx), Some(tx)), rx_tag: [0; 256], tx_tag: [0; 256], broken: false };
        let mut driver = Driver {
            engine: &mut *engine,
            peer,
            ring_region: region,
            note,
            alive_at: 0,
            #[cfg(feature = "net-crash-test")]
            alarm: Default::default(),
        };
        driver.engine.backlog().link();
        let outcome = match driver.flush() {
            Ok(()) => {
                let (mac, up) = (driver.engine.mac(), driver.engine.link());
                answer_attach("usbnet", answer, note, mac, up).and_then(|()| serve_stack(&mut driver))
            }
            Err(_) => Err(RING_BROKE),
        };
        engine.detach();
        for slot in lent {
            let _ = delete(slot);
        }
        // A stack's doing is not the adapter's: wait for the next one.
        match outcome {
            Ok(()) | Err(STACK_BROKE | RING_BROKE) => {}
            Err(other) => return Err(other),
        }
    }
}

fn run(buffers: &mut Buffers, #[cfg(feature = "net-crash-test")] refuses: bool) -> Result<(), Refused> {
    // The stack's memory may go while it is read.
    guarded::arm().map_err(|_| Refused::Failed("this kernel cannot recover a fault"))?;
    let note = create_notification(BUDGET).map_err(|_| Refused::Failed("no notification"))?;
    let (session, target) = attach(note)?;
    let mut adapter = Adapter::new(Bounded::new(session), target);
    let info = engine::start(&mut adapter, &mut [0; CONFIGURATION_MAX]).map_err(|why| {
        println!("usbnet: the adapter did not start: {why:?}");
        Refused::Failed("no adapter")
    })?;
    let m = info.mac;
    println!(
        "usbnet: CDC-{}, MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        if info.ncm.is_some() { "NCM" } else { "ECM" },
        m[0], m[1], m[2], m[3], m[4], m[5],
    );
    let mut engine = Engine::new(adapter, buffers).ok_or(Refused::Failed("no adapter"))?;
    engine.begin().map_err(|_| Refused::Failed("the adapter left as it was set up"))?;
    report(READY);
    // Ready has been said: what ends it now is its end, not a failed start.
    if let Err(why) = serve(
        &mut engine,
        note,
        #[cfg(feature = "net-crash-test")]
        refuses,
    ) {
        println!("usbnet: {why}");
    }
    Ok(())
}

fn main(argument: usize) {
    // Test only (`netadapter.rs`).
    #[cfg(not(feature = "net-crash-test"))]
    let _ = argument;
    for slot in [XHCI, DOORBELL, SERVICE, REPORT, ALIVE] {
        slots::reserve(slot);
    }
    let Ok(wake) = create_notification(BUDGET) else {
        return report(FAILED);
    };
    #[cfg(feature = "net-crash-test")]
    let run = |buffers: &mut Buffers| run(buffers, argument != 0);
    match BUFFERS.with(wake, run) {
        Ok(()) => {}
        Err(Refused::Again) => report(AGAIN),
        Err(Refused::Failed(what)) => {
            println!("usbnet: {what}");
            report(FAILED);
        }
    }
}

const _: () = assert!(user::mapping::apart(&[USB_RING_AT, IN_AT, OUT_AT, user::netserve::RING_AT, user::netserve::RX_POOL_AT, user::netserve::TX_POOL_AT]));
