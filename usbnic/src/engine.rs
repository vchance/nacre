//! What `usbnet` does between `xhci` and `net` (`docs/design-usb.md` 7.4),
//! with no system call in it: the program supplies the two sides ([`Io`] and
//! [`Stack`]), this keeps the slots, the order, the recovery and the limits.
//!
//! An [`Engine`] is made of an [`Adapter`] that has started. The program posts
//! what [`Io::post`] is given on the session's ring, hands each answer to
//! [`Engine::done`], hands what `net` posts to [`Engine::rx_post`] and
//! [`Engine::send`], calls [`Engine::pump`] on every pass, and posts to `net`
//! what [`Engine::backlog`] owes it.

use nacre_usb::CONFIGURATION_MAX;
use nacre_usb::request::Setup;
use nacre_virtio::net::{BUFFER, Backlog, HEADER, Misuse};

use crate::{Adapter, Error, FRAME_MAX, FRAME_MIN, Inbound, Info, Pipe, PipeError, ncm, notify};

/// Receives that are posted, each in a slot of its own.
pub const RECEIVE_SLOTS: usize = 7;
/// Send slots.
pub const SEND_SLOTS: usize = 4;
/// Of them ECM uses, each with its packet of no bytes where one is needed, so
/// that no more than 14 requests of the session's 16 are under way.
pub const ECM_SENDS: usize = 3;
/// Bytes of a slot, in either pool: the largest block.
pub const SLOT_BYTES: usize = ncm::BLOCK_MAX;
/// Where a control request's data is, in either pool.
pub const CONTROL_AT: usize = RECEIVE_SLOTS * SLOT_BYTES;
/// Where the interrupt endpoint's packet arrives, in the pool the controller
/// writes.
pub const INTERRUPT_AT: usize = CONTROL_AT + CONFIGURATION_MAX;
/// The most asked of the interrupt endpoint: its largest packet.
pub const INTERRUPT_BYTES: usize = 1024;
/// Bytes of the pool the controller writes that are used.
pub const POOL_USED: usize = INTERRUPT_AT + INTERRUPT_BYTES;
/// The time limit of the whole start of an adapter.
pub const START_NS: u64 = 10_000_000_000;
/// The time limit of a transfer to the device.
pub const SEND_NS: u64 = 5_000_000_000;
/// The least time between two changes of the link that `net` is told of.
pub const LINK_EVERY_NS: u64 = 1_000_000_000;
/// Lines about the link, the speed and bad blocks in each [`NOTICE_NS`].
pub const NOTICES: u32 = 4;
/// See [`NOTICES`].
pub const NOTICE_NS: u64 = 60_000_000_000;
/// Buffers `net` has in each pool.
const BUFFERS: usize = 256;
/// Frames put into one block at most.
const GATHERED: usize = 8;
/// Requests that are unanswered at most.
const REQUESTS: usize = 16;

/// A request for the session's ring. Offsets are the slot's: slot `n` of
/// either pool is `n * SLOT_BYTES` into it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Post {
    /// Bulk IN into receive slot `slot`, with no time limit.
    Receive {
        /// Endpoint address.
        endpoint: u8,
        /// Slot.
        slot: usize,
        /// Bytes asked.
        length: usize,
    },
    /// Interrupt IN to [`INTERRUPT_AT`], with no time limit.
    Interrupt {
        /// Endpoint address.
        endpoint: u8,
        /// Bytes asked.
        length: usize,
    },
    /// Bulk OUT from send slot `slot`, within [`SEND_NS`]. A length of 0 is
    /// the packet of no bytes that ends a transfer.
    Send {
        /// Endpoint address.
        endpoint: u8,
        /// Slot.
        slot: usize,
        /// Bytes.
        length: usize,
    },
    /// Cancels what is queued on an endpoint.
    Cancel {
        /// Endpoint address.
        endpoint: u8,
    },
}

/// The side of `xhci`: the control requests of [`Pipe`], which wait, and the
/// transfers, which do not.
pub trait Io: Pipe {
    /// Posts a request: the tag its answer will have. `None`: the session is
    /// gone.
    fn post(&mut self, post: Post) -> Option<u64>;
    /// Copies the start of receive slot `slot` out of the pool.
    fn received(&mut self, slot: usize, into: &mut [u8]);
    /// Copies the start of the interrupt packet out of the pool.
    fn notified(&mut self, into: &mut [u8]);
    /// Puts `bytes` into send slot `slot`.
    fn fill(&mut self, slot: usize, bytes: &[u8]);
    /// The next answer that has come: its tag, how, and the bytes moved.
    fn answer(&mut self) -> Option<(u64, How, usize)>;
    /// Whether the session is gone.
    fn gone(&self) -> bool;
}

/// The side of `net`.
pub trait Stack {
    /// Copies the frame of TX buffer `id` into `into`, which has its length.
    /// False: the memory is gone.
    fn frame(&mut self, id: u16, into: &mut [u8]) -> bool;
    /// Puts a frame into RX buffer `id` and says so. False: `net` has no room
    /// to be told, and the buffer is still the driver's.
    fn deliver(&mut self, id: u16, frame: &[u8]) -> bool;
}

/// How a request was answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum How {
    /// Done.
    Ok,
    /// Cancelled, or its time ran out: no fault of the device's.
    Cut,
    /// Stalled, babbled or failed: the adapter is recovered.
    Failed,
    /// The device or the session is gone.
    Gone,
}

/// Why the engine is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// The adapter or the session is gone.
    Removed,
    /// The adapter is given up.
    Failed,
}

/// Something to say in the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    /// The link, as `net` was just told.
    Link(bool),
    /// The speed the adapter gave, in bits a second.
    Speed(u32, u32),
    /// Blocks and frames dropped as wrong since this was last said.
    Dropped(u64),
    /// A recovery was made.
    Recovered,
}

/// The memory an engine copies through: its own, which neither the controller
/// nor `net` can change.
pub struct Buffers {
    received: [[u8; SLOT_BYTES]; RECEIVE_SLOTS],
    block: [u8; SLOT_BYTES],
    staged: [[u8; FRAME_MAX]; GATHERED],
}

impl Buffers {
    /// Zeroes.
    pub const fn new() -> Buffers {
        Buffers {
            received: [[0; SLOT_BYTES]; RECEIVE_SLOTS],
            block: [0; SLOT_BYTES],
            staged: [[0; FRAME_MAX]; GATHERED],
        }
    }
}

impl Default for Buffers {
    fn default() -> Buffers {
        Buffers::new()
    }
}

/// A queue of at most `N`.
#[derive(Clone, Copy)]
struct Fifo<T: Copy + Default, const N: usize> {
    items: [T; N],
    head: usize,
    len: usize,
}

impl<T: Copy + Default, const N: usize> Fifo<T, N> {
    fn new() -> Self {
        Fifo {
            items: [T::default(); N],
            head: 0,
            len: 0,
        }
    }

    fn push(&mut self, item: T) {
        // Never more than `N`: each item is a slot or a buffer held once.
        if self.len < N {
            self.items[(self.head + self.len) % N] = item;
            self.len += 1;
        }
    }

    fn get(&self, n: usize) -> Option<T> {
        (n < self.len).then(|| self.items[(self.head + n) % N])
    }

    fn pop(&mut self) -> Option<T> {
        let item = self.get(0)?;
        self.head = (self.head + 1) % N;
        self.len -= 1;
        Some(item)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Asked {
    Receive(usize),
    Interrupt,
    /// The slot and the bytes asked.
    Send(usize, usize),
    Cancel,
}

#[derive(Clone, Copy)]
enum Slot {
    Free,
    Posted,
    /// Its frames wait for `net`'s buffers.
    Held(Inbound, usize),
}

/// A pipe whose requests all end by a time, while one is set.
pub struct Bounded<P> {
    /// The pipe.
    pub pipe: P,
    until: Option<u64>,
}

impl<P: Pipe> Bounded<P> {
    /// With no limit.
    pub fn new(pipe: P) -> Bounded<P> {
        Bounded { pipe, until: None }
    }

    fn within(&mut self, asked: u64) -> Result<u64, PipeError> {
        let Some(until) = self.until else {
            return Ok(asked);
        };
        match until.saturating_sub(self.pipe.now_ns()) {
            0 => Err(PipeError::Timeout),
            left => Ok(left.min(asked)),
        }
    }
}

impl<P: Pipe> Pipe for Bounded<P> {
    fn control(&mut self, setup: Setup, data: &mut [u8], timeout_ns: u64) -> Result<usize, PipeError> {
        let timeout = self.within(timeout_ns)?;
        self.pipe.control(setup, data, timeout)
    }

    fn clear_halt(&mut self, endpoint: u8, timeout_ns: u64) -> Result<(), PipeError> {
        let timeout = self.within(timeout_ns)?;
        self.pipe.clear_halt(endpoint, timeout)
    }

    fn now_ns(&mut self) -> u64 {
        self.pipe.now_ns()
    }
}

impl<P: Io> Io for Bounded<P> {
    fn post(&mut self, post: Post) -> Option<u64> {
        self.pipe.post(post)
    }

    fn received(&mut self, slot: usize, into: &mut [u8]) {
        self.pipe.received(slot, into)
    }

    fn notified(&mut self, into: &mut [u8]) {
        self.pipe.notified(into)
    }

    fn fill(&mut self, slot: usize, bytes: &[u8]) {
        self.pipe.fill(slot, bytes)
    }

    fn answer(&mut self) -> Option<(u64, How, usize)> {
        self.pipe.answer()
    }

    fn gone(&self) -> bool {
        self.pipe.gone()
    }
}

/// [`Adapter::start`] within [`START_NS`] for all its requests together.
pub fn start<P: Pipe>(
    adapter: &mut Adapter<Bounded<P>>,
    scratch: &mut [u8; CONFIGURATION_MAX],
) -> Result<Info, Error> {
    let now = adapter.pipe().now_ns();
    adapter.pipe().until = Some(now.saturating_add(START_NS));
    let started = adapter.start(scratch);
    adapter.pipe().until = None;
    started
}

/// See the module.
pub struct Engine<'b, P> {
    adapter: Adapter<P>,
    info: Info,
    buffers: &'b mut Buffers,
    requests: [Option<(u64, Asked)>; REQUESTS],
    slots: [Slot; RECEIVE_SLOTS],
    /// Held slots, in the order their transfers ended.
    ready: Fifo<usize, RECEIVE_SLOTS>,
    interrupt_posted: bool,
    /// Transfers of each send slot that are unanswered.
    sending: [u8; SEND_SLOTS],
    /// The slot's bytes went whole: what may still be out is the packet of no
    /// bytes that ends them.
    whole: [bool; SEND_SLOTS],
    /// `net`'s RX buffers, in the order it posted them.
    rx: Fifo<u16, BUFFERS>,
    rx_held: [u64; 4],
    /// `net`'s frames to send, and their lengths.
    tx: Fifo<(u16, u16), BUFFERS>,
    tx_held: [u64; 4],
    /// A recovery is under way: the next endpoint to cancel.
    cancelling: Option<usize>,
    /// The link as `net` was told, and when.
    told: bool,
    told_at: u64,
    backlog: Backlog,
    /// What is to be said.
    say_link: bool,
    say_speed: Option<(u32, u32)>,
    say_recovered: bool,
    dropped: u64,
    said_since: u64,
    said: u32,
}

fn bit(map: &[u64; 4], id: u16) -> bool {
    map[usize::from(id / 64)] & 1 << (id % 64) != 0
}

fn flip(map: &mut [u64; 4], id: u16) {
    map[usize::from(id / 64)] ^= 1 << (id % 64);
}

/// The buffer `offset` names in a pool of `pool_len` bytes.
fn buffer(pool_len: usize, offset: u64) -> Result<u16, Misuse> {
    if offset % BUFFER as u64 != 0 {
        return Err(Misuse::Offset);
    }
    let index = offset / BUFFER as u64;
    if index >= (pool_len / BUFFER) as u64 || index >= BUFFERS as u64 {
        return Err(Misuse::Offset);
    }
    Ok(index as u16)
}

impl<'b, P: Io> Engine<'b, P> {
    /// Over an adapter that has started; `None` if it has not. Nothing is
    /// posted yet.
    pub fn new(adapter: Adapter<P>, buffers: &'b mut Buffers) -> Option<Engine<'b, P>> {
        let info = *adapter.info()?;
        let told = adapter.link();
        Some(Engine {
            adapter,
            info,
            buffers,
            requests: [None; REQUESTS],
            slots: [Slot::Free; RECEIVE_SLOTS],
            ready: Fifo::new(),
            interrupt_posted: false,
            sending: [0; SEND_SLOTS],
            whole: [false; SEND_SLOTS],
            rx: Fifo::new(),
            rx_held: [0; 4],
            tx: Fifo::new(),
            tx_held: [0; 4],
            cancelling: None,
            told,
            told_at: 0,
            backlog: Backlog::default(),
            say_link: false,
            say_speed: None,
            say_recovered: false,
            dropped: 0,
            said_since: 0,
            said: 0,
        })
    }

    /// The adapter.
    pub fn adapter(&mut self) -> &mut Adapter<P> {
        &mut self.adapter
    }

    /// The MAC address.
    pub fn mac(&self) -> [u8; 6] {
        self.info.mac
    }

    /// The link as `net` is to be told.
    pub fn link(&self) -> bool {
        self.told
    }

    /// What `net` is owed.
    pub fn backlog(&mut self) -> &mut Backlog {
        &mut self.backlog
    }

    /// A stack attaches: it has posted nothing, and what arrived before is
    /// old.
    pub fn attach(&mut self) -> Result<(), End> {
        self.detach();
        // Also what is still in the session's ring: no one takes an answer
        // while there is no stack. No more than this, or a busy network keeps
        // the stack waiting.
        for _ in 0..2 * REQUESTS {
            if !self.take()? {
                break;
            }
        }
        while let Some(slot) = self.ready.pop() {
            self.slots[slot] = Slot::Free;
        }
        self.told = self.adapter.link();
        self.post_receives()
    }

    /// The stack is gone, with its buffers.
    pub fn detach(&mut self) {
        (self.rx, self.rx_held) = (Fifo::new(), [0; 4]);
        (self.tx, self.tx_held) = (Fifo::new(), [0; 4]);
        self.backlog = Backlog::default();
    }

    /// Posts every receive slot and the interrupt transfer.
    pub fn begin(&mut self) -> Result<(), End> {
        self.post_receives()
    }

    fn ask(&mut self, asked: Asked, post: Post) -> Result<(), End> {
        let free = self.requests.iter().position(Option::is_none).ok_or(End::Failed)?;
        let tag = self.adapter.pipe().post(post).ok_or_else(|| self.removed())?;
        self.requests[free] = Some((tag, asked));
        Ok(())
    }

    fn removed(&mut self) -> End {
        self.adapter.removed();
        End::Removed
    }

    fn post_receives(&mut self) -> Result<(), End> {
        if self.cancelling.is_some() {
            return Ok(());
        }
        if let Some((endpoint, packet)) = self.info.interrupt()
            && !self.interrupt_posted
        {
            let length = usize::from(packet).clamp(1, INTERRUPT_BYTES);
            self.ask(Asked::Interrupt, Post::Interrupt { endpoint, length })?;
            self.interrupt_posted = true;
        }
        let (endpoint, _) = self.info.bulk_in();
        let length = self.info.receive_bytes().min(SLOT_BYTES);
        for slot in 0..RECEIVE_SLOTS {
            if matches!(self.slots[slot], Slot::Free) {
                self.ask(
                    Asked::Receive(slot),
                    Post::Receive {
                        endpoint,
                        slot,
                        length,
                    },
                )?;
                self.slots[slot] = Slot::Posted;
            }
        }
        Ok(())
    }

    /// Takes the session's next answer. Whether there was one.
    pub fn take(&mut self) -> Result<bool, End> {
        let Some((tag, how, bytes)) = self.adapter.pipe().answer() else {
            return match self.adapter.pipe().gone() {
                true => Err(self.removed()),
                false => Ok(false),
            };
        };
        self.done(tag, how, bytes)?;
        Ok(true)
    }

    /// The answer to the request of `tag`, with the bytes it moved.
    pub fn done(&mut self, tag: u64, how: How, bytes: usize) -> Result<(), End> {
        let Some(at) = self.requests.iter().position(|r| r.is_some_and(|r| r.0 == tag)) else {
            return Ok(());
        };
        let Some((_, asked)) = self.requests[at].take() else {
            return Ok(());
        };
        if how == How::Gone {
            return Err(self.removed());
        }
        // A send that ran out of time part way left the adapter with the start
        // of a transfer: some of its bytes, or all of them and not the packet
        // of no bytes that ends them. One that moved nothing is not counted:
        // there may only be no cable.
        let mut part_way = false;
        match asked {
            Asked::Receive(slot) => {
                let bytes = bytes.min(self.info.receive_bytes()).min(SLOT_BYTES);
                if how == How::Ok {
                    let into = &mut self.buffers.received[slot][..bytes];
                    self.adapter.pipe().received(slot, into);
                    let inbound = self.adapter.receive(into);
                    self.slots[slot] = Slot::Held(inbound, bytes);
                    self.ready.push(slot);
                } else {
                    // Every receive that did not end well, in the order posted:
                    // else the rest of a cut frame is taken for a frame.
                    self.adapter.receive_cut(bytes);
                    self.slots[slot] = Slot::Free;
                }
            }
            Asked::Interrupt => {
                self.interrupt_posted = false;
                if how == How::Ok {
                    let mut packet = [0; INTERRUPT_BYTES];
                    let bytes = bytes.min(INTERRUPT_BYTES);
                    self.adapter.pipe().notified(&mut packet[..bytes]);
                    if let Some(notify::Event::Speed { down, up }) = self.adapter.notification(&packet[..bytes]) {
                        self.say_speed = Some((down, up));
                    }
                }
            }
            Asked::Send(slot, length) => {
                self.sending[slot] = self.sending[slot].saturating_sub(1);
                if length == 0 {
                    part_way = how == How::Cut && self.whole[slot];
                } else {
                    self.whole[slot] = how == How::Ok || bytes >= length;
                    part_way = how == How::Cut && bytes > 0 && bytes < length;
                }
            }
            Asked::Cancel => {
                if how == How::Failed {
                    return Err(End::Failed);
                }
            }
        }
        // A cancel that fails does not start another recovery.
        if (how == How::Failed || part_way) && self.cancelling.is_none() {
            self.cancelling = Some(0);
            self.cancel_next()?;
        } else if asked == Asked::Cancel {
            self.cancel_next()?;
        }
        self.finish_recovery()?;
        self.post_receives()
    }

    /// The cancels go one after another: a `CANCEL` is a request too.
    fn cancel_next(&mut self) -> Result<(), End> {
        let Some(mut next) = self.cancelling else {
            return Ok(());
        };
        let endpoints = [
            self.info.interrupt().map(|e| e.0),
            Some(self.info.bulk_in().0),
            Some(self.info.bulk_out().0),
        ];
        while let Some(endpoint) = endpoints.get(next) {
            next += 1;
            if let Some(endpoint) = *endpoint {
                self.cancelling = Some(next);
                return self.ask(Asked::Cancel, Post::Cancel { endpoint });
            }
        }
        self.cancelling = Some(endpoints.len());
        Ok(())
    }

    /// With every request answered, the adapter is brought back.
    fn finish_recovery(&mut self) -> Result<(), End> {
        if self.cancelling != Some(3) || self.requests.iter().any(Option::is_some) {
            return Ok(());
        }
        match self.adapter.recover() {
            Ok(()) => {
                self.cancelling = None;
                self.say_recovered = true;
                Ok(())
            }
            Err(Error::Removed) => Err(End::Removed),
            Err(_) => Err(End::Failed),
        }
    }

    /// `net` posts an RX buffer: its descriptor, checked.
    pub fn rx_post(&mut self, pool_len: usize, pool: u32, offset: u64, length: u32) -> Result<u16, Misuse> {
        if length != BUFFER as u32 {
            return Err(Misuse::Length);
        }
        let id = buffer(pool_len, offset)?;
        if pool != 0 {
            return Err(Misuse::Offset);
        }
        if bit(&self.rx_held, id) {
            return Err(Misuse::Held);
        }
        flip(&mut self.rx_held, id);
        self.rx.push(id);
        Ok(id)
    }

    /// `net` asks to send: its descriptor, checked. The header before the
    /// frame is the program's to check.
    pub fn send(&mut self, pool_len: usize, pool: u32, offset: u64, length: u32) -> Result<u16, Misuse> {
        let frame = (length as usize).checked_sub(HEADER).ok_or(Misuse::Length)?;
        if !(FRAME_MIN..=FRAME_MAX).contains(&frame) {
            return Err(Misuse::Length);
        }
        let id = buffer(pool_len, offset)?;
        if pool != 1 {
            return Err(Misuse::Offset);
        }
        if bit(&self.tx_held, id) {
            return Err(Misuse::Held);
        }
        flip(&mut self.tx_held, id);
        self.tx.push((id, frame as u16));
        Ok(id)
    }

    /// Gives `net` what has arrived, the adapter what `net` sends, and follows
    /// the link. Whether anything moved.
    pub fn pump(&mut self, stack: &mut impl Stack) -> Result<bool, End> {
        let mut moved = self.deliver(stack)?;
        moved |= self.transmit(stack)?;
        let link = self.adapter.link();
        let now = self.adapter.pipe().now_ns();
        if link != self.told && (self.told_at == 0 || now.saturating_sub(self.told_at) >= LINK_EVERY_NS) {
            self.told = link;
            self.told_at = now.max(1);
            self.backlog.link();
            self.say_link = true;
            moved = true;
        }
        Ok(moved)
    }

    fn deliver(&mut self, stack: &mut impl Stack) -> Result<bool, End> {
        let mut moved = false;
        while let Some(slot) = self.ready.get(0) {
            let Slot::Held(mut inbound, length) = self.slots[slot] else {
                self.ready.pop();
                continue;
            };
            if inbound.is_done() {
                self.dropped += inbound.dropped() as u64 + u64::from(inbound.fault().is_some());
                self.ready.pop();
                self.slots[slot] = Slot::Free;
                self.post_receives()?;
                moved = true;
                continue;
            }
            // With no buffer of `net`'s the frame waits, its slot is not
            // posted again, and the adapter drops.
            let Some(id) = self.rx.get(0) else {
                break;
            };
            if let Some(frame) = inbound.next(&self.buffers.received[slot][..length]) {
                if stack.deliver(id, frame) {
                    self.rx.pop();
                    flip(&mut self.rx_held, id);
                } else {
                    self.dropped += 1;
                }
                moved = true;
            }
            self.slots[slot] = Slot::Held(inbound, length);
        }
        Ok(moved)
    }

    /// TX buffer `id`, the oldest, is `net`'s again.
    fn pay(&mut self) {
        if let Some((id, _)) = self.tx.pop() {
            flip(&mut self.tx_held, id);
            self.backlog.tx_done(id);
        }
    }

    fn transmit(&mut self, stack: &mut impl Stack) -> Result<bool, End> {
        let mut moved = false;
        // A frame kept for a link that is down would be sent however old.
        if !self.adapter.link() {
            while self.tx.len > 0 {
                self.pay();
                moved = true;
            }
        }
        let ecm = self.info.ncm.is_none();
        let slots = if ecm { ECM_SENDS } else { SEND_SLOTS };
        while self.tx.len > 0 && self.cancelling.is_none() {
            let Some(slot) = self.sending[..slots].iter().position(|&n| n == 0) else {
                break;
            };
            let gather = if ecm { 1 } else { GATHERED };
            let mut lengths = [0; GATHERED];
            let mut count = 0;
            while count < gather
                && let Some((id, length)) = self.tx.get(count)
            {
                lengths[count] = usize::from(length);
                if !stack.frame(id, &mut self.buffers.staged[count][..lengths[count]]) {
                    // Its memory is gone: nothing of it is sent.
                    lengths[count] = 0;
                }
                count += 1;
            }
            let room = self.info.send_bytes().min(SLOT_BYTES);
            let frames = self.buffers.staged[..count].iter().zip(&lengths).map(|(f, &n)| &f[..n]);
            let Some(transfer) = self.adapter.send(&mut self.buffers.block[..room], frames) else {
                break;
            };
            for _ in 0..transfer.frames {
                self.pay();
            }
            moved = true;
            if transfer.length == 0 {
                if transfer.frames == 0 {
                    break;
                }
                continue;
            }
            let bytes = &self.buffers.block[..transfer.length];
            self.adapter.pipe().fill(slot, bytes);
            let (endpoint, _) = self.info.bulk_out();
            let send = |length| Post::Send {
                endpoint,
                slot,
                length,
            };
            self.ask(Asked::Send(slot, transfer.length), send(transfer.length))?;
            self.sending[slot] = 1;
            if transfer.zero_packet {
                self.ask(Asked::Send(slot, 0), send(0))?;
                self.sending[slot] = 2;
            }
        }
        Ok(moved)
    }

    /// The next thing to say, at most [`NOTICES`] in each [`NOTICE_NS`]: what
    /// a device can repeat at will is not a line each time.
    pub fn notice(&mut self) -> Option<Notice> {
        let waiting = self.say_link || self.say_speed.is_some() || self.say_recovered || self.dropped != 0;
        if !waiting {
            return None;
        }
        let now = self.adapter.pipe().now_ns();
        if self.said == 0 || now.saturating_sub(self.said_since) >= NOTICE_NS {
            self.said_since = now;
            self.said = 0;
        }
        if self.said >= NOTICES {
            return None;
        }
        self.said += 1;
        if core::mem::take(&mut self.say_recovered) {
            Some(Notice::Recovered)
        } else if core::mem::take(&mut self.say_link) {
            Some(Notice::Link(self.told))
        } else if let Some((down, up)) = self.say_speed.take() {
            Some(Notice::Speed(down, up))
        } else {
            Some(Notice::Dropped(core::mem::take(&mut self.dropped)))
        }
    }
}
