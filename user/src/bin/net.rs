//! The network service (`docs/design-network.md` sections 5 to 7, stages N3
//! and N4).
//!
//! It sits on `vnet` (frames over a `ring` ring with two pools, 4.4) and on
//! the sans-I/O `nacre_net::stack::Stack`, which does every protocol
//! decision; this program is the system calls around it: the driver ring,
//! the clients' sessions and the control calls that make grants.
//!
//! * The ISN key and every other secret come from `entropy::fill` (never
//!   `fill_weak`), 32 bytes, at every start. If the kernel's generator is not
//!   seeded the service does not start: there is no network without it, and
//!   no weaker mode.
//! * Everything a client writes goes through `proto::decode` and then the
//!   stack's checks (grants, sessions, quotas). Every byte read from a
//!   client's memory is copied once, by the ring crate or `Pools`, and a
//!   fault there ends that session.
//! * The TX header is written by the stack and checked again here before a
//!   buffer is handed to the driver (4.4: the driver does not look at it).
//!
//! * The address is DHCP's when the argument's address is 0 (the stack runs the
//!   client, lease, renewal and expiry included, and this program only gives
//!   it the clock and the frames), else the static one the argument carries
//!   (`user::link::net`). Names are resolved by the stack too, through the
//!   resolver the lease names; this program copies the name out of the
//!   client's pool and the answer back.
//!
//! Differences from the design, on purpose, for this stage: one thread, with
//! the control endpoint polled each pass (`receive` with deadline 0; a
//! `CALL` therefore waits for the next pass, at most `TICK_NS`), instead of
//! a data thread and a control thread. Stage N5 adds TCP: the stack owns the
//! sockets' buffers (one allocation, made at start), `SEND` and `RECV` copy
//! between them and the client's pool by guarded copies, and the stream data
//! for posted buffers is pulled from the stack once a pass
//! (`tcp_deliveries`).
#![no_std]
#![no_main]

extern crate alloc;

use user::mapping::Spot;
use alloc::boxed::Box;
use alloc::vec;
use core::sync::atomic::{fence, Ordering::{Relaxed, SeqCst}};

use nacre_net::attach;
use nacre_net::grant;
use nacre_net::proto::{self, op, Op, Raw, Status};
use nacre_net::stack::{
    tx_header_valid, Config, Delivery, Event, Kind, Resolved, Revoked, Sent, Stack, HEADER, SESSIONS, SYN_SLOTS, TCP_MEMORY,
};
use nacre_net::tcp::SynSlot;
use nacre_net::{Ipv4Addr, Mac};
use ring::{Bell, Client, Descriptor, Pools, Region, Server, Word};
use user::link::net::{
    ADD_GRANT, CLOSE, DERIVE, ENTROPY, INFO, MAX_POOL_PAGES, MIN_POOL_PAGES, OPEN, REVOKE,
    ATTACHED, DETACHED, REATTACH, REATTACH_BADGE, RING_PAGES as SESSION_RING_PAGES, SERVICE, STOP, STOP_BADGE, USAGE, VNET,
};
use user::link::net::split;
use user::link::vnet::{ATTACH, COMPLETE, GONE, LINK, POOL_PAGES, RING_PAGES, RX_DONE, RX_POST, SUBMIT, TX, TX_DONE};
use user::rights::{GRANT, READ, SEND, SIGNAL, WRITE};
use user::{
    allocate, call, clock, create_notification, create_reply, delete, derive, entropy, guarded, map, map_with_notice,
    println, receive, reply, revoke, signal, slots, wait_until, Error, Message, BUDGET, NO_SLOT,
};

user::program!(main);

const _: () = assert!(STOP_BADGE == grant::STOP_BADGE);
const _: () = assert!(REATTACH_BADGE == grant::REATTACH_BADGE);

const PAGE: usize = 4096;
/// The driver's buffers (4.3).
const BUFFER: usize = 2048;
const BUFFERS: usize = 256;
const FRAME_HEADER: usize = 12;
const MAX_FRAME: usize = 1514;
/// Where things are mapped in this program.
const RING_AT: Spot = user::spot!(0x6000_0000, 16 << 20);
const RX_POOL_AT: Spot = user::spot!(0x6100_0000, 16 << 20);
const TX_POOL_AT: Spot = user::spot!(0x6200_0000, 16 << 20);
/// Session memory: one GiB of addresses each, so one client's large object
/// cannot spill into the next session's place.
const SESSION_AT: Spot = user::spot!(0x1_0000_0000, SESSIONS * SESSION_SPAN);
const SESSION_SPAN: usize = 1 << 30;
/// The most of its span a session's memory may take: its ring and the largest
/// pool. Nothing is ever mapped after that, so that a larger object is found
/// there.
const SESSION_WINDOW: usize = (SESSION_RING_PAGES + MAX_POOL_PAGES) * PAGE;
const _: () = assert!(SESSION_WINDOW < SESSION_SPAN);
/// Waiting for `vnet`'s answer to `ATTACH` at the start.
const ATTACH_NS: u64 = 30_000_000_000;
/// Waiting for it after a restart of the driver: the driver is configured and
/// waiting (root said so), and this ends well before root's own wait (15 s) so
/// that `net` answers `Gone` first.
const REATTACH_NS: u64 = 8_000_000_000;
/// The longest an idle service sleeps. A client's `CALL` is taken at the
/// next pass, so this is also the most it waits for the service.
const TICK_NS: u64 = 2_000_000;
/// Descriptors taken from the driver and from each session in one pass
/// (5.5, fairness).
const FRAMES_PER_PASS: usize = 64;
const PER_SESSION: usize = 16;
/// Completions kept for a client whose ring is full. Past this the client is
/// not taking them, and its session ends.
const BACKLOG: usize = 32;
/// Bits of this program's notification: 0 the driver, 1 to 10 the sessions'
/// doorbells, 11 to 20 their unmap notices.
const BIT_DRIVER: u64 = 1;
const fn doorbell(n: usize) -> u64 {
    1 << (1 + n)
}
const fn unmap(n: usize) -> u64 {
    1 << (11 + n)
}
/// Slots kept free for the calls in flight: a receive window of two, a
/// derived grant, a doorbell.
const SLOTS_SPARE: usize = 5;

fn main(argument: usize) {
    for slot in [SERVICE, VNET, ENTROPY] {
        slots::reserve(slot);
    }
    match run(argument as u64) {
        Ok(()) => println!("net: stopped"),
        Err(what) => println!("net: {what}"),
    }
}

/// Wakes a peer that sleeps: a signal on its notification.
struct Wake(u64);

impl Bell for Wake {
    type Error = ();
    fn wait(&mut self) -> Result<(), ()> {
        Ok(())
    }
    fn signal(&mut self) -> Result<(), ()> {
        signal(self.0).map_err(drop)
    }
}

fn desc_of(raw: &Raw) -> Descriptor {
    Descriptor {
        opcode: raw.opcode,
        flags: raw.flags,
        tag: raw.tag,
        pool: raw.pool,
        length: raw.length,
        offset: raw.offset,
        inline: raw.inline,
    }
}

fn raw_of(d: &Descriptor) -> Raw {
    Raw { opcode: d.opcode, flags: d.flags, tag: d.tag, pool: d.pool, length: d.length, offset: d.offset, inline: d.inline }
}

/// One client's session.
struct Session {
    server: Server<Wake>,
    region: Region,
    pools: Pools,
    pool_bytes: usize,
    /// The client's memory and its signal capability, in this program's table.
    memory: u64,
    client_signal: u64,
    /// Completions the ring had no room for.
    backlog: [Descriptor; BACKLOG],
    owed: usize,
    dead: bool,
}

impl Session {
    /// Posts a completion, or keeps it for when the client has taken some.
    fn post(&mut self, d: Descriptor) {
        if self.owed == 0 {
            match self.server.try_post(&d) {
                Ok(true) => return,
                Ok(false) => {}
                Err(_) => {
                    self.dead = true;
                    return;
                }
            }
        }
        match self.backlog.get_mut(self.owed) {
            Some(slot) => {
                *slot = d;
                self.owed += 1;
            }
            // A client that never takes completions: its session ends.
            None => self.dead = true,
        }
    }

    fn flush(&mut self) {
        let mut sent = 0;
        while sent < self.owed {
            let Some(d) = self.backlog.get(sent).copied() else { break };
            match self.server.try_post(&d) {
                Ok(true) => sent += 1,
                Ok(false) => break,
                Err(_) => {
                    self.dead = true;
                    return;
                }
            }
        }
        if sent > 0 {
            self.backlog.copy_within(sent..self.owed, 0);
            self.owed -= sent;
        }
    }

    fn complete(&mut self, opcode: u32, tag: u64, status: Status, handle: u16, length: u32, a: u64, b: u64) {
        self.post(desc_of(&proto::complete(opcode, tag, status, handle, length, a, b)));
    }
}

/// The service.
struct Net {
    stack: Box<Stack>,
    note: u64,
    reply: u64,
    /// The driver's memory, whose revocation is the driver's cue (4.7).
    memories: [u64; 3],
    stopping: bool,
    ring: Client<Wake>,
    /// The capability to the driver's bell, the one `ring` signals.
    bell: u64,
    /// The driver's bell failed: the driver ended. The ring is not used until
    /// root says (`REATTACH`) that a new driver is configured and waiting
    /// (`docs/restart-w1.md`); the stack and the clients go on meanwhile.
    vnet_lost: bool,
    /// Frames for the wire dropped while detached (not `bad_frames`).
    dropped_detached: u64,
    ring_region: Region,
    pools: Pools,
    /// One bit per TX buffer: free for the stack to fill.
    tx_free: [u64; BUFFERS / 64],
    sessions: [Option<Box<Session>>; SESSIONS],
    mac: Mac,
    link_up: bool,
    gone: bool,
    /// Frames the driver delivered that failed a check.
    bad_frames: u64,
    /// Per grant node, the capability its endpoints were made from. Revoking
    /// it in the kernel kills every copy a client still holds (B2: a
    /// REVOKE of a grant is also the end of its endpoints).
    mids: [Option<u64>; grant::NODES],
    /// The grant just made, for the undo if its answer is never taken.
    derived: Option<(u64, u32)>,
    /// A frame the stack gave for the device when no TX buffer was free.
    stash: [u8; BUFFER],
    stash_len: usize,
    /// The stack's lease counters at the last look, to say when they change.
    leases: (u64, u64),
    #[cfg(feature = "net-crash-test")]
    alarm: user::crashtest::Alarm,
}

/// What the driver's answer to `ATTACH` carries.
struct Attached {
    bell: u64,
    mac: Mac,
    up: bool,
}

/// `ATTACH` (4.4): the ring, the pools (the TX pool read-only: the device
/// reads it, and the driver needs no more) and a signal for the driver's
/// wake-ups, as capabilities derived for this call alone. The call waits on
/// the endpoint the root task keeps, so it is also how a restarted driver
/// is joined (`docs/restart-w1.md`). What was derived is deleted whatever
/// the answer.
fn attach_vnet(note: u64, memories: [u64; 3], wait_ns: u64) -> Result<Attached, &'static str> {
    let [ring_memory, rx_pool, tx_pool] = memories;
    let to_us = derive(note, SIGNAL, BIT_DRIVER).map_err(|_| "no signal for the driver")?;
    let for_driver = [derive(ring_memory, READ | WRITE, 0), derive(rx_pool, READ | WRITE, 0), derive(tx_pool, READ, 0)];
    let [Ok(ring_cap), Ok(rx_cap), Ok(tx_cap)] = for_driver else {
        let _ = delete(to_us);
        for cap in for_driver.into_iter().flatten() {
            let _ = delete(cap);
        }
        return Err("could not derive the driver's memory");
    };
    let mut attach = Message::new(ATTACH, [0, POOL_PAGES as u64, POOL_PAGES as u64, RING_PAGES as u64]);
    for (to, from) in attach.slots.iter_mut().zip([ring_cap, rx_cap, tx_cap, to_us]) {
        *to = from as u16;
    }
    let answered = call(VNET, &attach, 1, clock().saturating_add(wait_ns));
    for slot in [ring_cap, rx_cap, tx_cap, to_us] {
        let _ = delete(slot);
    }
    let answer = answered.map_err(|e| {
        println!("net: ATTACH failed: {e:?}");
        "vnet did not take ATTACH"
    })?;
    if answer.label != 0 || answer.slots[0] == NO_SLOT {
        return Err("vnet refused ATTACH");
    }
    let bytes: [u8; 6] = core::array::from_fn(|k| (answer.words[0] >> (8 * k)) as u8);
    Ok(Attached { bell: u64::from(answer.slots[0]), mac: Mac(bytes), up: answer.words[1] != 0 })
}

/// An `ATTACH` with a ring of one page more than it claims.
#[cfg(feature = "net-crash-test")]
fn lend_too_long(note: u64, rx_pool: u64, tx_pool: u64) -> Result<(), &'static str> {
    let ring = allocate(RING_PAGES + 1).map_err(|_| "no memory for the long ring")?;
    let answer = attach_vnet(note, [ring, rx_pool, tx_pool], ATTACH_NS);
    delete(ring).map_err(|_| "could not delete the long ring")?;
    match answer {
        Err("vnet refused ATTACH") => println!("net: a ring longer than claimed was refused"),
        _ => println!("net: WRONG, a ring longer than claimed was not refused"),
    }
    Ok(())
}

fn run(argument: u64) -> Result<(), &'static str> {
    let (ip, gateway, instance) = split(argument);
    let (ip, gateway) = (Ipv4Addr(ip), Ipv4Addr(gateway));
    // The secrets of the stack: 32 bytes from a seeded generator, every
    // start. Without them there is no ISN key and no network.
    let mut key = [0u8; 32];
    match entropy::fill(ENTROPY, &mut key) {
        Ok(quality) if quality.seeded() => {}
        Ok(_) | Err(Error::NotReady) => {
            return Err("the kernel's random generator is not seeded: no key for the stack, not starting");
        }
        Err(_) => return Err("no entropy capability: not starting"),
    }
    guarded::arm().map_err(|_| "no recovery range")?;
    if !user::has_recovery() {
        return Err("the kernel gives no unmap notices: sessions cannot be reaped");
    }
    let note = create_notification(BUDGET).map_err(|_| "no notification")?;
    let reply_object = create_reply(BUDGET).map_err(|_| "no reply object")?;

    // The ring and the two pools: this program's budget (4.3).
    let ring_memory = allocate(RING_PAGES).map_err(|_| "could not allocate the driver ring")?;
    let rx_pool = allocate(POOL_PAGES).map_err(|_| "could not allocate the RX pool")?;
    let tx_pool = allocate(POOL_PAGES).map_err(|_| "could not allocate the TX pool")?;
    map(ring_memory, RING_AT.at(RING_PAGES * PAGE)).map_err(|_| "could not map the driver ring")?;
    map(rx_pool, RX_POOL_AT.at(POOL_PAGES * PAGE)).map_err(|_| "could not map the RX pool")?;
    map(tx_pool, TX_POOL_AT.at(POOL_PAGES * PAGE)).map_err(|_| "could not map the TX pool")?;
    // SAFETY: each is a memory object allocated above with that many pages,
    // mapped writable at that address and kept mapped until this program
    // ends. The driver maps them too, and the device reaches the pools; the
    // ring crate copies each value out once and checks it, and `guarded::arm`
    // ran above.
    let (ring_region, rx_region, tx_region) = unsafe {
        (
            Region::new(RING_AT.here() as *mut u8, RING_PAGES * PAGE).map_err(|_| "ring region")?,
            Region::new(RX_POOL_AT.here() as *mut u8, POOL_PAGES * PAGE).map_err(|_| "RX pool region")?,
            Region::new(TX_POOL_AT.here() as *mut u8, POOL_PAGES * PAGE).map_err(|_| "TX pool region")?,
        )
    };
    ring::init(ring_region, SUBMIT, COMPLETE).map_err(|_| "could not lay out the driver ring")?;

    // The test kernel: the first instance first lends a ring a page longer
    // than it claims, which the driver must refuse.
    #[cfg(feature = "net-crash-test")]
    if instance == 0 {
        lend_too_long(note, rx_pool, tx_pool)?;
    }

    // `ATTACH` (4.4).
    let attached = attach_vnet(note, [ring_memory, rx_pool, tx_pool], ATTACH_NS)?;
    let (driver_bell, mac, up) = (attached.bell, attached.mac, attached.up);
    let m = mac.0;
    println!("net: attached to vnet, MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", m[0], m[1], m[2], m[3], m[4], m[5]);

    // Nothing keeps the key but the stack: the copy here is wiped.
    let dhcp = ip == Ipv4Addr::UNSPECIFIED;
    let mut stack = if dhcp {
        Box::new(Stack::new_dhcp_wiping(mac, clock() / 1_000_000, &mut key))
    } else {
        Box::new(Stack::new_wiping(Config { mac, ip, prefix: 24, gateway }, &mut key))
    };
    if !stack.set_instance(instance) {
        return Err("the instance number is too large for a grant generation");
    }
    // The TCP sockets' memory: one allocation, kept for the life of the
    // service (the stack lends it out and takes it back; nothing grows).
    let tcp_memory: &'static mut [u8] = Box::leak(vec![0u8; TCP_MEMORY].into_boxed_slice());
    let tcp_syns: &'static mut [SynSlot] = Box::leak(vec![SynSlot::EMPTY; SYN_SLOTS].into_boxed_slice());
    stack.enable_tcp(tcp_memory, tcp_syns).map_err(|_| "could not give the stack its TCP memory")?;
    stack.link(up);
    let client = Client::attach(ring_region, Wake(driver_bell), 0).map_err(|_| "could not join the driver ring")?;
    let mut net = Net {
        stack,
        note,
        reply: reply_object,
        memories: [ring_memory, rx_pool, tx_pool],
        stopping: false,
        ring: client,
        ring_region,
        pools: Pools::new(Some(rx_region), Some(tx_region)),
        tx_free: [u64::MAX; BUFFERS / 64],
        sessions: [const { None }; SESSIONS],
        mac,
        link_up: up,
        bell: driver_bell,
        vnet_lost: false,
        dropped_detached: 0,
        gone: false,
        bad_frames: 0,
        mids: [None; grant::NODES],
        derived: None,
        stash: [0; BUFFER],
        stash_len: 0,
        leases: (0, 0),
        #[cfg(feature = "net-crash-test")]
        alarm: Default::default(),
    };
    // The RX buffers go to the device before anything else.
    for id in 0..BUFFERS as u64 {
        net.post_rx(id)?;
    }
    if dhcp {
        println!("net: DHCP, {}; serving", if net.link_up { "link up" } else { "link down" });
    } else {
        println!(
            "net: {}.{}.{}.{} {}, gateway {}.{}.{}.{}; serving",
            ip.0[0], ip.0[1], ip.0[2], ip.0[3],
            if net.link_up { "link up" } else { "link down" },
            gateway.0[0], gateway.0[1], gateway.0[2], gateway.0[3],
        );
    }
    net.serve()
}

impl Net {
    fn post_rx(&mut self, id: u64) -> Result<(), &'static str> {
        let d = Descriptor {
            opcode: RX_POST,
            tag: id,
            pool: 0,
            length: BUFFER as u32,
            offset: id * BUFFER as u64,
            ..Descriptor::default()
        };
        match self.ring.try_submit(&d) {
            Ok(true) => Ok(()),
            // The driver's bell is gone: the buffer is posted (the head was
            // published) and the ring is left alone until `REATTACH`.
            Err(ring::Error::Bell(())) => {
                self.vnet_lost = true;
                Ok(())
            }
            _ => Err("could not post an RX buffer"),
        }
    }

    fn serve(&mut self) -> Result<(), &'static str> {
        let mut armed = false;
        loop {
            #[cfg(feature = "net-crash-test")]
            self.alarm.check("net");
            let now = clock() / 1_000_000;
            let mut busy = self.control(now);
            if self.stopping {
                return Ok(self.shut_down());
            }
            busy |= self.driver(now)?;
            busy |= self.sessions(now);
            self.stack.poll(now);
            busy |= self.events();
            busy |= self.pump_tx(now);
            // What the frames just sent or taken ended (a name, a lease).
            busy |= self.events();
            busy |= self.tcp_deliveries();
            self.say_lease(now);
            if busy {
                armed = false;
                // Yields: a zero-deadline wait takes a wake that is already
                // there and lets others run.
                if let Ok(bits) = wait_until(self.note, u64::MAX, 0) {
                    self.reap(bits);
                }
                continue;
            }
            if !armed {
                // About to sleep: say so on every ring, then look once more.
                let _ = self.ring_region.store_at(Word::ClientWake.offset(), 1, Relaxed);
                for s in self.sessions.iter().flatten() {
                    let _ = s.region.store_at(Word::ServerWake.offset(), 1, Relaxed);
                }
                fence(SeqCst);
                armed = true;
                continue;
            }
            armed = false;
            let mut deadline = clock().saturating_add(TICK_NS);
            if let Some(ms) = self.stack.next_deadline() {
                deadline = deadline.min(ms.saturating_mul(1_000_000).max(clock()));
            }
            match wait_until(self.note, u64::MAX, deadline) {
                Ok(bits) => self.reap(bits),
                Err(Error::TimedOut) => {}
                Err(_) => return Err("could not wait"),
            }
        }
    }

    /// `STOP`: every session ends, and the driver's memory is revoked, which
    /// is `vnet`'s cue to reset the device (4.7). Nothing is left to the
    /// kernel to clean up.
    fn shut_down(&mut self) {
        for n in 0..SESSIONS {
            self.kill(n, "the service is stopping");
        }
        self.report_tx_buffers();
        for memory in self.memories {
            let _ = revoke(memory);
        }
    }

    /// Says how many of the transmit buffers are back, after a moment for
    /// those on their way. Every one given to the driver comes back; a driver
    /// that keeps some starves the stack only after all of them, which no
    /// test would see.
    fn report_tx_buffers(&mut self) {
        if self.vnet_lost || self.gone {
            return;
        }
        let give_up = clock().saturating_add(1_000_000_000);
        loop {
            if self.driver(clock() / 1_000_000).is_err() {
                return;
            }
            let free: u32 = self.tx_free.iter().map(|word| word.count_ones()).sum();
            if free as usize == BUFFERS || clock() > give_up {
                println!("net: {free} of {BUFFERS} transmit buffers free at the end");
                return;
            }
            let _ = wait_until(self.note, BIT_DRIVER, clock().saturating_add(1_000_000));
        }
    }

    /// Ends the sessions whose memory went away.
    fn reap(&mut self, bits: u64) {
        for n in 0..SESSIONS {
            if bits & unmap(n) != 0 {
                self.kill(n, "its memory is gone");
            }
        }
    }

    fn kill(&mut self, n: usize, why: &str) {
        let Some(session) = self.sessions.get_mut(n).and_then(Option::take) else { return };
        self.stack.drop_session(n);
        // Deleting the capability removes the mapping if it is still there;
        // the notice is then certainly given, and taken here without waiting.
        let _ = delete(session.memory);
        let _ = delete(session.client_signal);
        let _ = wait_until(self.note, unmap(n), 0);
        println!("net: session {n} ended: {why}");
    }

    /// Whether the driver's bell still reaches a notification. A signal on a
    /// live bell only sets a bit the driver ignores.
    fn bell_alive(&mut self) -> bool {
        signal(self.bell).is_ok()
    }

    /// Joins the driver again after it was restarted (`docs/restart-w1.md`),
    /// on root's word: a driver takes its hand-over before any `ATTACH`, so
    /// this program never calls `ATTACH` on its own (an `ATTACH` taken for the
    /// hand-over would end the new driver).
    /// The stack, its sockets, sessions, grants, lease and ARP cache are not
    /// touched, and the link is not taken down (that would start DHCP again):
    /// what changes is the ring, which is laid out afresh, and the buffers,
    /// all of which come back as this program's own. Nothing that was on the
    /// old ring or in a buffer the device owned is read again. The call waits
    /// for the new driver on the endpoint root keeps; it is waiting, so the
    /// gap in service is one `cycle`'s start.
    fn reattach(&mut self) -> Result<(), &'static str> {
        // Detached stays true on every error: nothing below makes the old
        // ring or the old bell live again, and root's answer is the cascade.
        ring::init(self.ring_region, SUBMIT, COMPLETE).map_err(|_| "could not lay out the driver ring again")?;
        let attached = attach_vnet(self.note, self.memories, REATTACH_NS)?;
        if !attach::may_join(self.mac, attached.mac) {
            let _ = delete(attached.bell);
            return Err("the new driver has another MAC: not joining it");
        }
        let client = match Client::attach(self.ring_region, Wake(attached.bell), 0) {
            Ok(client) => client,
            Err(_) => {
                let _ = delete(attached.bell);
                return Err("could not join the driver ring again");
            }
        };
        let _ = delete(self.bell);
        self.bell = attached.bell;
        self.ring = client;
        // Every TX buffer is free again, and every RX buffer goes to the device.
        self.tx_free = [u64::MAX; BUFFERS / 64];
        self.vnet_lost = false;
        for id in 0..BUFFERS as u64 {
            self.post_rx(id)?;
        }
        if attached.up != self.link_up {
            self.link_up = attached.up;
            self.stack.link(attached.up);
        }
        println!(
            "net: attached to vnet again; {} sessions kept, {} frames dropped while detached",
            self.sessions.iter().flatten().count(),
            core::mem::take(&mut self.dropped_detached)
        );
        Ok(())
    }

    // ---- control calls ----

    fn control(&mut self, now: u64) -> bool {
        let mut any = false;
        for _ in 0..4 {
            let Ok(got) = receive(SERVICE, self.reply, 2, 0) else { break };
            any = true;
            let answer = self.handle_call(now, got.message, got.badge);
            let made = self.derived.take();
            // A client that gave up leaves nothing to answer: what the
            // answer carried goes, and a grant it announced is revoked.
            if reply(self.reply, &answer).is_err() {
                self.cleanup_undelivered(&answer);
                if let Some((parent, index)) = made {
                    let _ = self.revoke_grant(parent, index);
                }
            }
        }
        any
    }

    /// Removes grant `child` below the grant `badge` names: the stack ends
    /// its sockets and the sessions opened under it (their memory and
    /// signals are released here), and the kernel revokes the endpoints
    /// that were made for it.
    fn revoke_grant(&mut self, badge: u64, child: u32) -> Result<(), Status> {
        let Revoked { nodes, sessions } = self.stack.revoke(badge, child)?;
        for n in 0..SESSIONS {
            if sessions & (1 << n) != 0 {
                self.kill(n, "the grant it was opened under was revoked");
            }
        }
        for (index, mid) in self.mids.iter_mut().enumerate() {
            if nodes & (1 << index) != 0 {
                if let Some(mid) = mid.take() {
                    let _ = revoke(mid);
                    let _ = delete(mid);
                }
            }
        }
        // Posted buffers of the closed sockets come back as completions.
        self.events();
        Ok(())
    }

    /// An answer that carried a capability and was not taken: the capability
    /// is still in this program's table, and goes.
    fn cleanup_undelivered(&mut self, answer: &Message) {
        for &slot in answer.slots.iter().filter(|&&s| s != NO_SLOT) {
            let _ = delete(u64::from(slot));
        }
    }

    fn handle_call(&mut self, _now: u64, m: Message, badge: u64) -> Message {
        let status = |s: Status| Message::new(s.code(), [0; 4]);
        let received: [u16; 4] = m.slots;
        let drop_caps = || {
            for &slot in received.iter().filter(|&&s| s != NO_SLOT) {
                let _ = delete(u64::from(slot));
            }
        };
        match m.label {
            INFO => {
                drop_caps();
                match self.stack.info(badge) {
                    Ok((spec, _, _)) => {
                        let [w0, w1, w2, _] = spec.pack();
                        Message::new(0, [w0, w1, w2, badge])
                    }
                    Err(s) => status(s),
                }
            }
            USAGE => {
                drop_caps();
                match self.stack.info(badge) {
                    Ok((_, open, lent)) => Message::new(0, [u64::from(open), u64::from(lent), 0, 0]),
                    Err(s) => status(s),
                }
            }
            DERIVE => {
                drop_caps();
                if slots::free() < SLOTS_SPARE {
                    return status(Status::Quota);
                }
                let child = match self.stack.derive(badge, m.words) {
                    Ok(child) => child,
                    Err(s) => return status(s),
                };
                let index = grant::split(child).0;
                // The badged copy that goes to the caller: it can send and
                // pass capabilities (for `OPEN`), and carries the grant. It
                // is made from a capability of this grant alone, kept here,
                // so that `REVOKE` can revoke it in the kernel and every
                // copy a holder kept dies with the grant.
                let made = derive(SERVICE, SEND | GRANT, child).and_then(|mid| {
                    if let Some(slot) = self.mids.get_mut(index as usize) {
                        *slot = Some(mid);
                    }
                    derive(mid, SEND | GRANT, 0)
                });
                match made {
                    Ok(slot) => {
                        self.derived = Some((badge, index));
                        let mut answer = Message::new(0, [child, u64::from(index), 0, 0]);
                        answer.slots[0] = slot as u16;
                        answer.flags |= user::flags::MOVE;
                        answer
                    }
                    Err(_) => {
                        let _ = self.revoke_grant(badge, index);
                        status(Status::Quota)
                    }
                }
            }
            REVOKE => {
                drop_caps();
                let child = u32::try_from(m.words[0]).unwrap_or(u32::MAX);
                match self.revoke_grant(badge, child) {
                    Ok(()) => status(Status::Ok),
                    Err(s) => status(s),
                }
            }
            OPEN => self.open(badge, &m),
            REATTACH | ATTACHED => {
                drop_caps();
                let from_root = badge == REATTACH_BADGE;
                if m.label == ATTACHED {
                    return status(if !from_root {
                        Status::Denied
                    } else if self.vnet_lost || self.gone {
                        Status::Gone
                    } else {
                        Status::Ok
                    });
                }
                // The bell is only tried if there is a question left (a
                // signal on a live bell sets a bit the driver ignores).
                let bell_alive = from_root && !self.vnet_lost && !self.gone && self.bell_alive();
                let plan = attach::plan(attach::Know { from_root, lost: self.vnet_lost, gone: self.gone, bell_alive });
                if let Some(refused) = attach::status(plan) {
                    if plan == attach::Plan::Busy {
                        println!("net: REATTACH while the driver's bell answers; refused");
                    }
                    return status(refused);
                }
                match self.reattach() {
                    Ok(()) => status(Status::Ok),
                    Err(what) => {
                        println!("net: {what}");
                        status(Status::Gone)
                    }
                }
            }
            DETACHED => {
                drop_caps();
                if badge != REATTACH_BADGE {
                    return status(Status::Denied);
                }
                // The driver was ended with its adapter: the ring is not
                // read again before a `REATTACH` lays it out.
                self.vnet_lost = true;
                if self.link_up {
                    self.link_up = false;
                    self.stack.link(false);
                }
                status(Status::Ok)
            }
            STOP => {
                drop_caps();
                // Only the capability `root` keeps for it: no grant, the
                // root grant included, is this badge.
                if badge == STOP_BADGE {
                    self.stopping = true;
                    status(Status::Ok)
                } else {
                    status(Status::Denied)
                }
            }
            CLOSE => {
                drop_caps();
                let Ok(n) = usize::try_from(m.words[0]) else { return status(Status::Denied) };
                match self.stack.close_session(n, m.words[1]) {
                    Ok(()) => {
                        self.release(n);
                        status(Status::Ok)
                    }
                    Err(s) => status(s),
                }
            }
            ADD_GRANT => {
                drop_caps();
                let Ok(n) = usize::try_from(m.words[0]) else { return status(Status::Denied) };
                match self.stack.add_grant(n, m.words[1], badge) {
                    Ok(()) => status(Status::Ok),
                    Err(s) => status(s),
                }
            }
            _ => {
                drop_caps();
                status(Status::Invalid)
            }
        }
    }

    /// `OPEN`: the client's memory and a signal for its notification came
    /// with the call; the answer carries the stack's doorbell for the session.
    fn open(&mut self, badge: u64, m: &Message) -> Message {
        let status = |s: Status| Message::new(s.code(), [0; 4]);
        let caps = [m.slots[0], m.slots[1]];
        let refuse = |s: Status| {
            for slot in caps.iter().filter(|&&c| c != NO_SLOT) {
                let _ = delete(u64::from(*slot));
            }
            status(s)
        };
        let pages = usize::try_from(m.words[0]).unwrap_or(0);
        if caps.contains(&NO_SLOT) || !(MIN_POOL_PAGES..=MAX_POOL_PAGES).contains(&pages) {
            return refuse(Status::Invalid);
        }
        if slots::free() < SLOTS_SPARE {
            return refuse(Status::Quota);
        }
        let [memory, client_signal] = caps.map(u64::from);
        let (n, token) = match self.stack.open_session(badge) {
            Ok(opened) => opened,
            Err(s) => return refuse(s),
        };
        let undo = |this: &mut Net, s: Status| {
            this.stack.drop_session(n);
            let _ = wait_until(this.note, unmap(n), 0);
            refuse(s)
        };
        let window = SESSION_AT.part(n * SESSION_SPAN, SESSION_WINDOW);
        let base = window.get();
        if map_with_notice(memory, window, self.note, unmap(n)).is_err() {
            return undo(self, Status::Invalid);
        }
        // SAFETY: after this session's window nothing is mapped but the rest of
        // this object, if it has one.
        if unsafe { guarded::reaches_past(base, SESSION_WINDOW) } {
            // Deleted first, so that its unmap notice is there to be taken.
            let _ = delete(memory);
            return undo(self, Status::Invalid);
        }
        let ring_bytes = SESSION_RING_PAGES * PAGE;
        // SAFETY: the client's memory was just mapped writable at `base`. The
        // client may unmap it at any moment (the notice says so) and rewrites
        // it freely: every access through these regions is a guarded copy or
        // a checked atomic, and a lost access ends the session (`kill`).
        let regions = unsafe {
            (
                Region::new(base as *mut u8, ring_bytes),
                Region::new((base + ring_bytes) as *mut u8, pages * PAGE),
            )
        };
        let (Ok(region), Ok(pool)) = regions else {
            let _ = delete(memory);
            return undo(self, Status::Invalid);
        };
        let Ok(server) = Server::attach(region, Wake(client_signal), 0) else {
            let _ = delete(memory);
            return undo(self, Status::Invalid);
        };
        let Ok(bell) = derive(self.note, SIGNAL, doorbell(n)) else {
            let _ = delete(memory);
            return undo(self, Status::Quota);
        };
        let session = Box::new(Session {
            server,
            region,
            pools: Pools::new(Some(pool), None),
            pool_bytes: pages * PAGE,
            memory,
            client_signal,
            backlog: [Descriptor::default(); BACKLOG],
            owed: 0,
            dead: false,
        });
        if let Some(slot) = self.sessions.get_mut(n) {
            *slot = Some(session);
        }
        println!("net: session {n} opened, {pages} pages of pool");
        let mut answer = Message::new(0, [n as u64, token, 0, 0]);
        answer.slots[0] = bell as u16;
        answer.flags |= user::flags::MOVE;
        answer
    }

    /// The stack has already dropped session `n` (the client asked to close
    /// it): release what this program holds for it.
    fn release(&mut self, n: usize) {
        let Some(session) = self.sessions.get_mut(n).and_then(Option::take) else { return };
        let _ = delete(session.memory);
        let _ = delete(session.client_signal);
        let _ = wait_until(self.note, unmap(n), 0);
        println!("net: session {n} closed");
    }

    // ---- the driver's ring ----

    fn driver(&mut self, now: u64) -> Result<bool, &'static str> {
        // Detached: the ring belongs to a driver that is gone. Nothing is
        // read from it until `REATTACH` lays it out again.
        if self.vnet_lost {
            return Ok(false);
        }
        let mut any = false;
        for _ in 0..FRAMES_PER_PASS {
            let d = match self.ring.try_complete() {
                Ok(Some(d)) => d,
                Ok(None) => break,
                // The driver's bell fails once its notification is gone: the
                // driver ended, and a new one is to be attached.
                Err(ring::Error::Bell(())) => {
                    self.vnet_lost = true;
                    break;
                }
                Err(_) => return Err("the driver ring broke"),
            };
            any = true;
            match d.opcode {
                RX_DONE => self.rx_done(now, &d)?,
                TX_DONE => {
                    let id = d.offset / BUFFER as u64;
                    if d.pool == 1 && d.offset % BUFFER as u64 == 0 && id < BUFFERS as u64 {
                        if let Some(word) = self.tx_free.get_mut((id / 64) as usize) {
                            *word |= 1 << (id % 64);
                        }
                    } else {
                        self.bad_frames += 1;
                    }
                }
                LINK => {
                    let up = d.inline[0] != 0;
                    let ours = self.mac.0.iter().rev().fold(0u64, |w, &b| w << 8 | u64::from(b));
                    if d.inline[1] != ours {
                        println!("net: LINK carries another MAC; ignored");
                    } else if up != self.link_up {
                        self.link_up = up;
                        self.stack.link(up);
                        println!("net: link {}", if up { "up" } else { "down" });
                    }
                }
                GONE => {
                    if !self.gone {
                        self.gone = true;
                        self.stack.gone();
                        println!("net: the device is retired; every request now fails with Gone");
                    }
                }
                _ => self.bad_frames += 1,
            }
        }
        Ok(any)
    }

    fn rx_done(&mut self, now: u64, d: &Descriptor) -> Result<(), &'static str> {
        let id = d.offset / BUFFER as u64;
        let length = d.length as usize;
        let sane = d.pool == 0
            && d.offset % BUFFER as u64 == 0
            && id < BUFFERS as u64
            && (nacre_net::ethernet::HEADER_LEN..=MAX_FRAME).contains(&length);
        if !sane {
            // The buffer is the driver's to take back; it is not ours to post.
            self.bad_frames += 1;
            return Ok(());
        }
        // Copy first, then parse and act (docs/ipc.md 4.8), then the buffer
        // goes straight back to the device.
        let mut frame = [0u8; MAX_FRAME];
        let source = Descriptor { offset: d.offset + FRAME_HEADER as u64, length: d.length, pool: 0, ..*d };
        let copied = self.pools.copy_out(&source, &mut frame);
        self.post_rx(id)?;
        let Ok(n) = copied else {
            self.bad_frames += 1;
            return Ok(());
        };
        let Some(bytes) = frame.get(..n) else { return Ok(()) };
        let delivery = self.stack.receive(now, bytes);
        Self::deliver(&mut self.sessions, delivery);
        Ok(())
    }

    /// A datagram for a client's buffer: copied into its pool, the receive
    /// completed.
    fn deliver(sessions: &mut [Option<Box<Session>>; SESSIONS], delivery: Option<Delivery<'_>>) {
        let Some(d) = delivery else { return };
        let Some(session) = sessions.get_mut(d.session).and_then(Option::as_mut) else { return };
        let (ip, port) = d.from;
        let from = u64::from(u32::from_be_bytes(ip.0)) | u64::from(port) << 32;
        // The offset and length were checked against the pool when the
        // buffer was posted; the pool says again.
        match session.pools.write(0, d.offset, d.payload) {
            Ok(()) => session.complete(op::RECV, d.tag, Status::Ok, d.handle, d.payload.len() as u32, from, u64::from(d.truncated)),
            Err(ring::ProtocolError::Lost) => session.dead = true,
            Err(_) => session.complete(op::RECV, d.tag, Status::Invalid, d.handle, 0, 0, 0),
        }
    }

    // ---- the sessions' rings ----

    fn sessions(&mut self, now: u64) -> bool {
        let mut any = false;
        for n in 0..SESSIONS {
            let Some(session) = self.sessions.get_mut(n).and_then(Option::as_mut) else { continue };
            session.flush();
            // A client that is not taking completions is not served more.
            if session.dead {
                self.kill(n, "its ring failed");
                continue;
            }
            if session.owed > BACKLOG / 2 {
                continue;
            }
            for _ in 0..PER_SESSION {
                let Some(session) = self.sessions.get_mut(n).and_then(Option::as_mut) else { break };
                let d = match session.server.try_receive() {
                    Ok(Some(d)) => d,
                    Ok(None) => break,
                    Err(_) => {
                        session.dead = true;
                        break;
                    }
                };
                any = true;
                self.request(now, n, &d);
            }
            if self.sessions.get(n).and_then(Option::as_ref).is_some_and(|s| s.dead) {
                self.kill(n, "its memory or ring failed");
            }
        }
        any
    }

    fn request(&mut self, now: u64, n: usize, d: &Descriptor) {
        let raw = raw_of(d);
        #[cfg(feature = "net-crash-test")]
        if self.test_crash(n, &raw) {
            return;
        }
        let Some(session) = self.sessions.get_mut(n).and_then(Option::as_mut) else { return };
        let opcode = d.opcode;
        let request = match proto::decode(&raw) {
            Ok(request) => request,
            Err(s) => {
                session.complete(opcode, d.tag, s, 0, 0, 0, 0);
                return;
            }
        };
        // A buffer must lie inside the session's pool: checked here, so a
        // `RECV` that names memory outside it is refused when posted.
        let pool_bytes = session.pool_bytes as u64;
        let inside = |offset: u64, length: u32| offset.checked_add(u64::from(length)).is_some_and(|end| end <= pool_bytes);
        match request {
            Op::Udp { grant, local_port, peer } => match self.stack.udp_open(n, grant, local_port, peer) {
                Ok(h) => session.complete(opcode, d.tag, Status::Ok, h, 0, 0, 0),
                Err(s) => session.complete(opcode, d.tag, s, 0, 0, 0, 0),
            },
            Op::SendTo { handle, to, offset, length } => {
                if !inside(offset, length) {
                    return session.complete(opcode, d.tag, Status::Invalid, handle, 0, 0, 0);
                }
                let mut data = [0u8; proto::MAX_PAYLOAD];
                let source = Descriptor { pool: 0, offset, length, ..Descriptor::default() };
                match session.pools.copy_out(&source, &mut data) {
                    Ok(len) => {
                        let payload = data.get(..len).unwrap_or(&[]);
                        match self.stack.send_to(now, n, handle, to, payload, d.tag) {
                            Ok(Sent::Done) => session.complete(opcode, d.tag, Status::Ok, handle, length, 0, 0),
                            Ok(Sent::Pending) => {}
                            Err(s) => session.complete(opcode, d.tag, s, handle, 0, 0, 0),
                        }
                    }
                    Err(ring::ProtocolError::Lost) => session.dead = true,
                    Err(_) => session.complete(opcode, d.tag, Status::Invalid, handle, 0, 0, 0),
                }
            }
            Op::Recv { handle, offset, length } => {
                if !inside(offset, length) {
                    return session.complete(opcode, d.tag, Status::Invalid, handle, 0, 0, 0);
                }
                if let Err(s) = self.stack.recv(n, handle, d.tag, offset, length) {
                    session.complete(opcode, d.tag, s, handle, 0, 0, 0);
                }
            }
            Op::Close { handle } => {
                let s = match self.stack.close(n, handle) {
                    Ok(()) => Status::Ok,
                    Err(s) => s,
                };
                session.complete(opcode, d.tag, s, handle, 0, 0, 0);
            }
            Op::Resolve { grant, offset, length } => {
                if !inside(offset, length) {
                    return session.complete(opcode, d.tag, Status::Invalid, 0, 0, 0, 0);
                }
                let mut name = [0u8; proto::MAX_NAME];
                let source = Descriptor { pool: 0, offset, length, ..Descriptor::default() };
                match session.pools.copy_out(&source, &mut name) {
                    Ok(len) => {
                        let name = name.get(..len).unwrap_or(&[]);
                        match self.stack.resolve(now, n, grant, name, d.tag) {
                            Ok(Resolved::Done(answer)) => Self::complete_resolve(session, d.tag, &answer),
                            Ok(Resolved::Pending) => {}
                            Err(s) => session.complete(opcode, d.tag, s, 0, 0, 0, 0),
                        }
                    }
                    Err(ring::ProtocolError::Lost) => session.dead = true,
                    Err(_) => session.complete(opcode, d.tag, Status::Invalid, 0, 0, 0, 0),
                }
            }
            Op::Connect { grant, peer } => {
                if let Err(s) = self.stack.tcp_connect(now, n, grant, peer, d.tag) {
                    session.complete(opcode, d.tag, s, 0, 0, 0, 0);
                }
            }
            Op::Listen { grant, port, backlog } => match self.stack.tcp_listen(n, grant, port, backlog) {
                Ok(h) => session.complete(opcode, d.tag, Status::Ok, h, 0, 0, 0),
                Err(s) => session.complete(opcode, d.tag, s, 0, 0, 0, 0),
            },
            Op::Accept { handle } => {
                if let Err(s) = self.stack.tcp_accept(now, n, handle, d.tag) {
                    session.complete(opcode, d.tag, s, handle, 0, 0, 0);
                }
            }
            Op::Send { handle, offset, length } => {
                if !inside(offset, length) {
                    return session.complete(opcode, d.tag, Status::Invalid, handle, 0, 0, 0);
                }
                let mut data = [0u8; proto::MAX_STREAM as usize];
                let source = Descriptor { pool: 0, offset, length, ..Descriptor::default() };
                match session.pools.copy_out(&source, &mut data) {
                    Ok(len) => {
                        let payload = data.get(..len).unwrap_or(&[]);
                        match self.stack.tcp_send(n, handle, payload) {
                            Ok(taken) => session.complete(opcode, d.tag, Status::Ok, handle, taken as u32, 0, 0),
                            Err(s) => session.complete(opcode, d.tag, s, handle, 0, 0, 0),
                        }
                    }
                    Err(ring::ProtocolError::Lost) => session.dead = true,
                    Err(_) => session.complete(opcode, d.tag, Status::Invalid, handle, 0, 0, 0),
                }
            }
            Op::Shutdown { handle } => {
                let s = self.stack.tcp_shutdown(n, handle).err().unwrap_or(Status::Ok);
                session.complete(opcode, d.tag, s, handle, 0, 0, 0);
            }
            Op::Lease { grant } => match self.stack.lease_for(now, n, grant) {
                Ok(l) => {
                    let word = |x: Ipv4Addr| u64::from(u32::from_be_bytes(x.0));
                    let router = l.router.map_or(0, word);
                    let dns = |k: usize| if k < usize::from(l.dns_count) { l.dns.get(k).map_or(0, |&x| word(x)) } else { 0 };
                    session.complete(
                        opcode,
                        d.tag,
                        Status::Ok,
                        u16::from(l.prefix),
                        l.remaining_secs,
                        word(l.address) | router << 32,
                        dns(0) | dns(1) << 32,
                    );
                }
                Err(s) => session.complete(opcode, d.tag, s, 0, 0, 0, 0),
            },
            Op::Ping { grant, dst, seq, offset, length } => {
                if !inside(offset, length) {
                    return session.complete(opcode, d.tag, Status::Invalid, 0, 0, 0, 0);
                }
                let mut data = [0u8; proto::MAX_PING];
                let source = Descriptor { pool: 0, offset, length, ..Descriptor::default() };
                match session.pools.copy_out(&source, &mut data) {
                    Ok(len) => {
                        let payload = data.get(..len).unwrap_or(&[]);
                        if let Err(s) = self.stack.ping(now, n, grant, dst, seq, payload, d.tag) {
                            session.complete(opcode, d.tag, s, 0, 0, 0, 0);
                        }
                    }
                    Err(ring::ProtocolError::Lost) => session.dead = true,
                    Err(_) => session.complete(opcode, d.tag, Status::Invalid, 0, 0, 0, 0),
                }
            }
        }
    }

    /// Test build only: a lookup of one of the reserved names arms a fault in
    /// `net`, or is passed on to `vnet`, and is answered with "no such name"
    /// without leaving the machine.
    #[cfg(feature = "net-crash-test")]
    fn test_crash(&mut self, n: usize, raw: &Raw) -> bool {
        use nacre_supervise::netkill::Target;
        let Ok(Op::Resolve { offset, length, .. }) = proto::decode(raw) else { return false };
        let Some(session) = self.sessions.get_mut(n).and_then(Option::as_mut) else { return false };
        let mut name = [0u8; proto::MAX_NAME];
        let source = Descriptor { pool: 0, offset, length, ..Descriptor::default() };
        let Ok(len) = session.pools.copy_out(&source, &mut name) else { return false };
        let Some((target, seconds)) = nacre_supervise::netcrash::parse(name.get(..len).unwrap_or(&[])) else { return false };
        session.complete(op::RESOLVE, raw.tag, Status::NoName, 0, 0, 0, 0);
        match target {
            Target::Net => self.alarm.set("net", seconds),
            Target::Vnet => {
                let d = Descriptor { opcode: user::link::vnet::TEST_CRASH, inline: [seconds, 0, 0, 0], ..Descriptor::default() };
                if !matches!(self.ring.try_submit(&d), Ok(true)) {
                    println!("net: WRONG, the test request did not reach vnet");
                }
            }
        }
        true
    }

    fn complete_resolve(s: &mut Session, tag: u64, answer: &nacre_net::dns::Answer) {
        let addresses = answer.addresses();
        let (a, b) = proto::pack_addrs(addresses);
        s.complete(op::RESOLVE, tag, Status::Ok, addresses.len() as u16, answer.ttl_secs, a, b);
    }

    /// The stack's completions: sends that waited for ARP, pings, buffers
    /// given back.
    fn events(&mut self) -> bool {
        let mut any = false;
        while let Some(Event { session, tag, kind }) = self.stack.event() {
            any = true;
            let Some(s) = self.sessions.get_mut(session).and_then(Option::as_mut) else { continue };
            match kind {
                Kind::Send(status) => s.complete(op::SENDTO, tag, status, 0, 0, 0, 0),
                Kind::Ping { status, rtt_ms } => s.complete(op::PING, tag, status, 0, 0, u64::from(rtt_ms), 0),
                Kind::Recv(status) => s.complete(op::RECV, tag, status, 0, 0, 0, 0),
                Kind::Resolve(Ok(answer)) => Self::complete_resolve(s, tag, &answer),
                Kind::Resolve(Err(status)) => s.complete(op::RESOLVE, tag, status, 0, 0, 0, 0),
                Kind::Connect { status, handle, local_port } => {
                    s.complete(op::CONNECT, tag, status, handle, 0, u64::from(local_port), 0);
                }
                Kind::Accept { status, handle, peer: (ip, port), local_port } => {
                    let from = u64::from(u32::from_be_bytes(ip.0)) | u64::from(port) << 32;
                    s.complete(op::ACCEPT, tag, status, handle, 0, from, u64::from(local_port));
                }
            }
        }
        any
    }

    /// Stream data for the buffers clients posted on their TCP sockets, and
    /// the ends of streams: copied into the client's pool (a guarded copy),
    /// the receive completed.
    fn tcp_deliveries(&mut self) -> bool {
        let mut any = false;
        let mut out = [0u8; proto::MAX_STREAM as usize];
        for _ in 0..FRAMES_PER_PASS {
            // The bytes leave the socket only once they are in the client's
            // pool: a failed write keeps them for the next `RECV`.
            let sessions = &mut self.sessions;
            let done = self.stack.tcp_deliver_with(&mut out, |d, data| {
                let Some(session) = sessions.get_mut(d.session).and_then(Option::as_mut) else { return false };
                let written = if data.is_empty() { Ok(()) } else { session.pools.write(0, d.offset, data) };
                match written {
                    Ok(()) => {
                        session.complete(op::RECV, d.tag, d.status, d.handle, d.length as u32, 0, 0);
                        true
                    }
                    Err(ring::ProtocolError::Lost) => {
                        session.dead = true;
                        false
                    }
                    Err(_) => {
                        session.complete(op::RECV, d.tag, Status::Invalid, d.handle, 0, 0, 0);
                        false
                    }
                }
            });
            if !done {
                break;
            }
            any = true;
        }
        any
    }

    /// Says on the console when the stack's address changes hands.
    fn say_lease(&mut self, now: u64) {
        let seen = (self.stack.stats().leases, self.stack.stats().leases_lost);
        if seen == self.leases {
            return;
        }
        self.leases = seen;
        match self.stack.lease_info(now) {
            Some(l) => {
                let [a, b, c, d] = l.address.0;
                let router = l.router.map_or([0; 4], |r| r.0);
                let dns = if l.dns_count > 0 { l.dns[0].0 } else { [0; 4] };
                println!(
                    "net: lease {a}.{b}.{c}.{d}/{}, router {}.{}.{}.{}, dns {}.{}.{}.{}, {} s",
                    l.prefix, router[0], router[1], router[2], router[3], dns[0], dns[1], dns[2], dns[3], l.remaining_secs
                );
            }
            _ => println!("net: the lease is gone; no address"),
        }
    }

    // ---- frames out ----

    fn pump_tx(&mut self, now: u64) -> bool {
        let mut any = false;
        for _ in 0..FRAMES_PER_PASS {
            // A frame that waited for a buffer goes first; otherwise the
            // next one the stack has. A frame to ourselves needs no buffer,
            // so one is looked for only once there is a frame for the device.
            let (buf, n) = if self.stash_len > 0 {
                (self.stash, self.stash_len)
            } else {
                let mut buf = [0u8; BUFFER];
                let Some(n) = self.stack.transmit(now, &mut buf) else { break };
                any = true;
                (buf, n)
            };
            self.stash_len = 0;
            // The header is the stack's, and checked again here: the driver
            // does not read it, and a nonzero flags or gso_type would ask
            // the device for an offload that was never negotiated (4.4).
            let (Some(header), Some(frame)) = (buf.get(..HEADER), buf.get(HEADER..n)) else { continue };
            if !tx_header_valid(header) {
                self.bad_frames += 1;
                continue;
            }
            // A frame to ourselves (a client talking to another on this
            // address) never reaches the device, and comes back in by the
            // loopback door, not the wire's.
            if frame.get(..6) == Some(&self.mac.0[..]) {
                let delivery = self.stack.receive_local(now, frame);
                Self::deliver(&mut self.sessions, delivery);
                continue;
            }
            // Detached: the frame is lost, as on a link that went away.
            if self.vnet_lost {
                self.dropped_detached += 1;
                continue;
            }
            let free = self
                .tx_free
                .iter()
                .enumerate()
                .find_map(|(w, bits)| (*bits != 0).then(|| w * 64 + bits.trailing_zeros() as usize));
            let Some(id) = free else {
                self.stash = buf;
                self.stash_len = n;
                break;
            };
            let offset = id as u64 * BUFFER as u64;
            if self.pools.write(1, offset, buf.get(..n).unwrap_or(&[])).is_err() {
                self.bad_frames += 1;
                continue;
            }
            let d = Descriptor { opcode: TX, tag: id as u64, pool: 1, length: n as u32, offset, ..Descriptor::default() };
            match self.ring.try_submit(&d) {
                Ok(true) => {
                    if let Some(word) = self.tx_free.get_mut(id / 64) {
                        *word &= !(1 << (id % 64));
                    }
                }
                // The frame is on the ring; the driver that would send it is
                // gone, and TCP and the lease timers cover the loss.
                Err(ring::Error::Bell(())) => {
                    self.vnet_lost = true;
                    if let Some(word) = self.tx_free.get_mut(id / 64) {
                        *word &= !(1 << (id % 64));
                    }
                    break;
                }
                _ => self.bad_frames += 1,
            }
        }
        any
    }
}

const _: () = assert!(user::mapping::apart(&[
    &[RING_AT, RX_POOL_AT, TX_POOL_AT, SESSION_AT],
]));
