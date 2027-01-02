//! The requests in flight on the one queue of a virtio-blk function
//! (`docs/design-s4-queue-depth.md` section 5): up to [`DEPTH_WANT`] at once,
//! completed by the device in any order.
//!
//! Each request has a slot: three descriptors, a header and a status byte that
//! no other request uses while it is in flight. The used ring is the device's
//! word and is not believed: an element that names no request in flight, or one
//! whose status byte was never written, or says that more was read than the
//! device was given room for, retires the device. So does
//! a device that completes nothing for [`VIRTIO_PATIENCE_NS`] (a flush:
//! [`VIRTIO_FLUSH_PATIENCE_NS`]). [`Requests::run`]
//! returns only when nothing is in flight or the device has been reset, so a
//! flush, which is a call of its own, never runs beside a write, and no buffer is
//! given back while the device may use it.

use crate::service::Status;
use crate::call::{VECTOR_BUDGET_NS, VIRTIO_FLUSH_PATIENCE_NS, VIRTIO_PATIENCE_NS};
use crate::virtio::{queue_parts, request_chain, Virtqueue, AVAIL_IDX, AVAIL_RING, S_IOERR, S_OK, S_UNSUPP, T_FLUSH, USED_IDX};

/// The most requests in flight.
pub const DEPTH_WANT: usize = 16;
/// Descriptors of one request: header, data, status.
pub const SLOT_DESCRIPTORS: usize = 3;
/// First element of a split used ring, in bytes from the ring's start.
const USED_RING: usize = 4;
/// What a status byte holds until the device writes it. Virtio 1.2 has no such
/// status.
const UNTOUCHED: u8 = 0xff;

/// How many requests a queue of `size` entries holds. `None` when it is less
/// than one.
pub fn depth_of(size: u16) -> Option<usize> {
    match usize::from(size) / SLOT_DESCRIPTORS {
        0 => None,
        slots => Some(slots.min(DEPTH_WANT)),
    }
}

/// The queue's memory and the device's registers. Offsets are from the start
/// of the queue object.
pub trait Lane {
    /// Writes to the queue's memory. Not seen by the device before
    /// [`Lane::publish`].
    fn write(&mut self, at: usize, bytes: &[u8]);
    /// Reads one byte the device may write.
    fn read8(&mut self, at: usize) -> u8;
    /// Reads two bytes the device may write.
    fn read16(&mut self, at: usize) -> u16;
    /// Reads four bytes the device may write.
    fn read32(&mut self, at: usize) -> u32;
    /// Stores the available index at `at`, ordered after every write before it,
    /// and notifies the device once.
    fn publish(&mut self, at: usize, index: u16);
    /// Waits until the used index at `at` is not `seen`, no longer than until
    /// `deadline`. True: it moved, and what the device wrote before is visible.
    fn wait(&mut self, at: usize, seen: u16, deadline: u64) -> bool;
    /// Monotonic nanoseconds.
    fn now(&mut self) -> u64;
    /// Resets the device and returns once it has stopped. If it does not stop,
    /// this does not return: nothing may be answered then.
    fn retire(&mut self);
}

/// One request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    /// The request type (`T_IN`, ...).
    pub kind: u32,
    /// The 512-byte sector field.
    pub sector: u64,
    /// Device address and length of the data. `None` for a flush.
    pub data: Option<(u64, u32)>,
    /// The device writes the data.
    pub device_writes: bool,
}

/// Why a request did not succeed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// It cannot be posted. Nothing of the call was.
    Invalid,
    /// The device's status byte, not `S_OK`.
    Status(u8),
    /// The device says it succeeded and that it wrote less than was asked for.
    Short,
    /// The device is retired: it broke the protocol or completed nothing in time.
    Gone,
}

impl Why {
    /// What a client is told. `changes`: it was a write or a flush, and then
    /// whatever status the device gave is its failure: [`Status::Invalid`] is
    /// what a client takes for a replaced driver (`instance_lost`), so of one
    /// it is kept for what was never posted.
    pub fn status(self, changes: bool) -> Status {
        match self {
            Why::Gone => Status::Gone,
            Why::Status(S_UNSUPP) => Status::Unsupported,
            // Of a read, fewer bytes than asked for say nothing of the medium.
            Why::Short if !changes => Status::Failed,
            Why::Status(S_IOERR) | Why::Short => Status::Medium(0),
            Why::Status(_) if changes => Status::Medium(0),
            Why::Status(_) | Why::Invalid => Status::Invalid,
        }
    }
}

/// The first request of a call that did not succeed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Failed {
    /// Its place in the call. Those before it are done.
    pub index: usize,
    /// Why.
    pub why: Why,
}

#[derive(Clone, Copy, Debug)]
struct Busy {
    index: usize,
    /// Bytes the device may write, the status byte included.
    writable: u32,
    /// It changes the disk, or makes a change durable.
    changes: bool,
}

/// The requests of one queue.
#[derive(Debug)]
pub struct Requests {
    rings: Virtqueue,
    size: u16,
    iova: u64,
    depth: usize,
    /// The available index: how many were ever posted, wrapping.
    posted: u16,
    /// The used index up to which elements have been taken.
    seen: u16,
    busy: [Option<Busy>; DEPTH_WANT],
    gone: bool,
    /// How often a write or a flush was not reported done.
    doubts: u64,
}

impl Requests {
    /// For a queue of `size` entries laid out as `rings`, which the device
    /// reaches at `iova`. `None` when it cannot hold one request.
    pub fn new(rings: Virtqueue, size: u16, iova: u64) -> Option<Self> {
        let depth = depth_of(size)?;
        iova.checked_add(queue_parts(rings, depth)?.end as u64)?;
        Some(Self { rings, size, iova, depth, posted: 0, seen: 0, busy: [None; DEPTH_WANT], gone: false, doubts: 0 })
    }

    /// Whether the device was ever given a write or a flush that it did not report as
    /// done: with whatever status it failed, or because it was retired under it. What
    /// is on the disk is then in doubt for good, as a later flush that succeeds does
    /// not say that what came before the failure landed. A request that was not
    /// posted counts for nothing.
    pub fn in_doubt(&self) -> bool {
        self.doubts > 0
    }

    /// How often [`Self::in_doubt`] came to be so, or would have again: a call
    /// that moves it had a write or a flush that got to the device and failed.
    pub fn doubts(&self) -> u64 {
        self.doubts
    }

    /// The most requests in flight.
    pub fn depth(&self) -> usize {
        self.depth
    }

    /// Performs the `requests`, which must not depend on one another, and
    /// returns how many are done, counted from the first: all of them, or fewer
    /// if [`VECTOR_BUDGET_NS`] passed, after which none is begun (the first
    /// always is). After a failure none is begun either. Those begun are
    /// always waited for.
    pub fn run(&mut self, lane: &mut impl Lane, requests: &[Request]) -> Result<usize, Failed> {
        if self.gone {
            return Err(Failed { index: 0, why: Why::Gone });
        }
        for (index, request) in requests.iter().enumerate() {
            if !postable(request) {
                return Err(Failed { index, why: Why::Invalid });
            }
        }
        let flush = requests.iter().any(|request| request.kind == T_FLUSH);
        let patience = if flush { VIRTIO_FLUSH_PATIENCE_NS } else { VIRTIO_PATIENCE_NS };
        let began = lane.now();
        let mut progress = began;
        let mut wanted = requests.len();
        let mut next = 0;
        let mut failed: Option<Failed> = None;
        loop {
            if next > 0 && next < wanted && lane.now().saturating_sub(began) > VECTOR_BUDGET_NS {
                wanted = next;
            }
            let from = next;
            while failed.is_none() && next < wanted {
                let Some(slot) = self.busy[..self.depth].iter().position(Option::is_none) else { break };
                if !self.stage(lane, slot, next, &requests[next], (next - from) as u16) {
                    return Err(self.give_up(lane, failed, next));
                }
                next += 1;
            }
            if next > from {
                self.posted = self.posted.wrapping_add((next - from) as u16);
                lane.publish(self.rings.driver as usize + AVAIL_IDX, self.posted);
            }
            if self.in_flight() == 0 {
                return failed.map_or(Ok(next), Err);
            }
            let used = self.rings.device as usize + USED_IDX;
            if !lane.wait(used, self.seen, progress.saturating_add(patience)) {
                return Err(self.give_up(lane, failed, next));
            }
            if self.take(lane, used, &mut failed).is_none() {
                return Err(self.give_up(lane, failed, next));
            }
            progress = lane.now();
        }
    }

    fn in_flight(&self) -> usize {
        self.busy.iter().flatten().count()
    }

    /// Writes one request into `slot`, `ahead` places past the available index.
    fn stage(&mut self, lane: &mut impl Lane, slot: usize, index: usize, request: &Request, ahead: u16) -> bool {
        let Some(chain) = request_chain(self.rings, self.iova, (slot, self.depth), request) else {
            return false;
        };
        lane.write(chain.descriptors_at, &chain.descriptors[..chain.descriptor_bytes]);
        lane.write(chain.header_at, &chain.header);
        lane.write(chain.status_at, &[UNTOUCHED]);
        let place = usize::from(self.posted.wrapping_add(ahead) % self.size);
        lane.write(self.rings.driver as usize + AVAIL_RING + 2 * place, &chain.head.to_le_bytes());
        let data = request.data.map_or(0, |(_, bytes)| bytes);
        let writable = 1 + if request.device_writes { data } else { 0 };
        self.busy[slot] = Some(Busy { index, writable, changes: !request.device_writes });
        true
    }

    /// Takes every new element of the used ring. `None`: the device named what
    /// it was not given.
    fn take(&mut self, lane: &mut impl Lane, used: usize, failed: &mut Option<Failed>) -> Option<()> {
        // Read once: the device may go on writing.
        let fresh = lane.read16(used).wrapping_sub(self.seen);
        // None: the index moved, which ended the wait, and moved back. Taken for
        // progress, that could go on for ever.
        if fresh == 0 || usize::from(fresh) > self.in_flight() {
            return None;
        }
        for _ in 0..fresh {
            let at = self.rings.device as usize + USED_RING + 8 * usize::from(self.seen % self.size);
            let head = lane.read32(at) as usize;
            let written = lane.read32(at + 4);
            let slot = head / SLOT_DESCRIPTORS;
            if head % SLOT_DESCRIPTORS != 0 {
                return None;
            }
            let busy = (*self.busy.get(slot)?)?;
            // Of a write the length says nothing the driver uses, and kvmtool
            // reports the bytes written to the disk there.
            if busy.writable > 1 && written > busy.writable {
                return None;
            }
            self.busy[slot] = None;
            self.seen = self.seen.wrapping_add(1);
            let status = lane.read8(queue_parts(self.rings, self.depth)?.status_at + slot);
            if status == UNTOUCHED {
                // Said to be done, and it never was: the device may still work on it.
                self.busy[slot] = Some(busy);
                return None;
            }
            let why = match status {
                // Of a write this is never so: the status byte is not counted.
                S_OK if written < busy.writable - 1 => Why::Short,
                S_OK => continue,
                status => Why::Status(status),
            };
            self.doubts += u64::from(busy.changes);
            if failed.is_none_or(|first| busy.index < first.index) {
                *failed = Some(Failed { index: busy.index, why });
            }
        }
        Some(())
    }

    /// Retires the device. What was in flight is in doubt, from the first of it.
    fn give_up(&mut self, lane: &mut impl Lane, failed: Option<Failed>, next: usize) -> Failed {
        self.gone = true;
        self.doubts += u64::from(self.busy.iter().flatten().any(|busy| busy.changes));
        lane.retire();
        let first = self.busy.iter().flatten().map(|busy| busy.index).min().unwrap_or(next);
        self.busy = [None; DEPTH_WANT];
        Failed { index: failed.map_or(first, |failed| failed.index.min(first)), why: Why::Gone }
    }
}

fn postable(request: &Request) -> bool {
    request.data.is_none_or(|(at, bytes)| bytes != 0 && bytes < u32::MAX && at.checked_add(u64::from(bytes)).is_some())
}
