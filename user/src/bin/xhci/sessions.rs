//! The pipe sessions (`docs/design-usb.md` 4.2 (1), stage U5): what a class
//! driver asks through its ring, checked here and handed to `Bus`.
//!
//! The root task names each session's badge with `BIND`, for one interface of
//! one reading of one device. Only a call with that badge attaches it, and the
//! session's requests are those of its own ring: offsets are inside its own two
//! pools, endpoints those of its grant (`Bus` checks that), so one class driver
//! reaches no other's endpoints or memory.
//!
//! Everything a class driver lends is its own memory, which it may change or
//! take away at any time. The ring is read with guarded accesses and each
//! descriptor copied once; the pools are never read here.

use core::sync::atomic::{fence, Ordering::{Relaxed, SeqCst}};

use nacre_usb::request::Setup;
use nacre_xhci::{Bus, BusEvent, DeviceId, Hw, Refused, Region as Buffer, Request, SessionId, Status};
use ring::{Descriptor, Region, Server, Word};
use user::link::usb::{
    self as link, status, unmapped_bit, CANCEL, CLEAR, CLEAR_LEAST_NS, CONTROL, DONE, GONE_NOW, IN, LIMIT_MOST_NS,
    OUT, OUTSTANDING,
    POOL_BYTES, POOL_PAGES, RING_PAGES, SESSIONS,
};
use user::netserve::NoBell;
use user::{delete, dma_map, dma_unmap, guarded, map_with_notice, Message, NEVER, NO_SLOT};

use super::{Log, PAGE};

/// Where session `n`'s ring and pools are mapped here, each object in 2 MiB of
/// its own: a window's worth, which is the most `DMA_MAP` takes, so an object
/// larger than claimed lies over nothing else.
const RING_AT: usize = 0x4000_6000_0000;
const POOLS_AT: usize = 0x4000_6800_0000;
/// Where the controller sees session `n`'s pools: the one it writes, and 2 MiB
/// above it the one it reads.
const IOVA: u64 = 0x3000_0000;
/// Where a ring is put for a moment, to have the kernel refuse an object that is
/// larger than a window, or is not memory, before it is mapped here.
const PROBE_IOVA: u64 = 0x4000_0000;
const WINDOW: usize = abi::dma::WINDOW_PAGES * PAGE;
/// Between two sessions' objects.
const APART: usize = 2 * WINDOW;
/// How long a late `CONTROL` has to stop.
const GRACE_NS: u64 = 1_000_000_000;
const LIMIT_LEAST_NS: u64 = 1_000_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Plain,
    Control,
    Clear,
    /// This program's own cancel of a late control transfer: nothing is posted.
    Own,
}

/// A request that `Bus` has: its tag there is its place in this table.
#[derive(Clone, Copy)]
struct Pending {
    tag: u64,
    kind: Kind,
    deadline: u64,
    /// Its time passed and a cancel was asked.
    late: bool,
}

struct Open {
    session: SessionId,
    ring: Region,
    server: Server<NoBell>,
    /// The ring, the pool written, the pool read, the client's signal.
    caps: [u64; 4],
    /// The last is for this program's own cancel.
    pending: [Option<Pending>; OUTSTANDING + 1],
    /// The ring broke, or its memory went: to be closed.
    broken: bool,
    closing: bool,
    /// `SessionGone` has come: the client was told.
    gone: bool,
    /// The controller writes the pools no more.
    released: bool,
}

struct Place {
    badge: u64,
    device: DeviceId,
    interface: u8,
    /// An `ATTACH` was taken: no other follows.
    attached: bool,
    /// `UNBIND` came: the place is freed once the session's memory is.
    unbound: bool,
    open: Option<Open>,
}

pub struct Sessions {
    places: [Option<Place>; SESSIONS],
    /// The DMA space, and the notification the unmap notices go to.
    space: u64,
    note: u64,
}

impl Sessions {
    pub fn new(space: u64, note: u64) -> Sessions {
        Sessions { places: [const { None }; SESSIONS], space, note }
    }

    /// The place bound to `badge`.
    pub fn place_of(&self, badge: u64) -> Option<usize> {
        self.places.iter().position(|p| p.as_ref().is_some_and(|p| p.badge == badge && !p.unbound))
    }

    /// Whether place `n` is bound and was never attached: a signal of its
    /// doorbell announces its `ATTACH`.
    pub fn awaits(&self, n: usize) -> bool {
        self.places[n].as_ref().is_some_and(|p| !p.attached && !p.unbound)
    }

    pub fn bind(&mut self, bus: &Bus<'_>, words: [u64; 4]) -> Message {
        let [badge, device, interface, _] = words;
        let answer = |label, place: u64| Message::new(label, [place, 0, 0, 0]);
        let id = DeviceId { port: device as u8, generation: (device >> 32) as u32 };
        let Ok(interface) = u8::try_from(interface) else {
            return answer(link::BAD, 0);
        };
        if bus.device(id).is_none() {
            return answer(link::GONE, 0);
        }
        if bus.grant(id, interface).is_none_or(|g| g.kind() == nacre_usb::bind::Kind::Hub)
            || badge == 0
            || self.places.iter().flatten().any(|p| {
                p.badge == badge || (!p.unbound && p.device == id && p.interface == interface)
            })
        {
            return answer(link::BAD, 0);
        }
        let Some(n) = self.places.iter().position(Option::is_none) else {
            return answer(link::FULL, 0);
        };
        self.places[n] = Some(Place { badge, device: id, interface, attached: false, unbound: false, open: None });
        answer(link::OK, n as u64)
    }

    pub fn unbind(&mut self, bus: &mut Bus<'_>, badge: u64) -> Message {
        if let Some(n) = self.place_of(badge)
            && let Some(place) = &mut self.places[n]
        {
            place.unbound = true;
            match &mut place.open {
                Some(open) => close(bus, open),
                None => self.places[n] = None,
            }
        }
        Message::new(link::OK, [0; 4])
    }

    /// `ATTACH` for place `n`. The capabilities are kept, or deleted.
    pub fn attach(&mut self, bus: &mut Bus<'_>, n: usize, message: &Message) -> Message {
        let answer = |label| Message::new(label, [0; 4]);
        let lent = message.slots.map(u64::from);
        let drop_lent = || {
            for (slot, raw) in lent.into_iter().zip(message.slots) {
                if raw != NO_SLOT {
                    let _ = delete(slot);
                }
            }
        };
        let complete = message.slots.iter().all(|&s| s != NO_SLOT);
        let claimed = [RING_PAGES as u64, POOL_PAGES as u64, POOL_PAGES as u64, 0];
        let Some(place) = self.places[n].as_ref().filter(|p| !p.attached && complete && message.words == claimed)
        else {
            drop_lent();
            return answer(link::BAD);
        };
        let (id, interface) = (place.device, place.interface);
        let Some(grant) = bus.grant(id, interface).copied() else {
            drop_lent();
            return answer(link::GONE);
        };
        let [ring, pool_in, pool_out, bell] = lent;
        let iova = IOVA + (n * APART) as u64;
        let undo = |space| {
            let _ = dma_unmap(space, iova);
            let _ = dma_unmap(space, iova + WINDOW as u64);
            drop_lent();
        };
        let Some((region, server)) = self.map(n, ring, pool_in, pool_out, bell, iova) else {
            undo(self.space);
            return answer(link::BAD);
        };
        let Some(buffer) = Buffer::new(iova, (WINDOW + POOL_BYTES) as u32) else {
            undo(self.space);
            return answer(link::BAD);
        };
        let session = match bus.open(id, interface, buffer) {
            Ok(session) => session,
            Err((why, _)) => {
                undo(self.space);
                return answer(match why {
                    // The device is listed, so this is a grant that was used:
                    // its device is being reset.
                    Refused::NoSession | Refused::Busy => link::AGAIN,
                    Refused::Full => link::FULL,
                    _ => link::BAD,
                });
            }
        };
        let (Some(bulk_in), Some(bulk_out)) = (grant.bulk_in(), grant.bulk_out()) else {
            // No class driver of an interface without both yet.
            bus.close(session);
            // Its memory comes back through the events.
            self.opened(n, session, region, server, lent);
            return answer(link::BAD);
        };
        let speed = match grant.speed() {
            nacre_usb::Speed::Low => 1,
            nacre_usb::Speed::Full => 2,
            nacre_usb::Speed::High => 3,
            nacre_usb::Speed::Super => 4,
        };
        let what = u64::from(interface)
            | u64::from(bulk_in.address) << 8
            | u64::from(bulk_out.address) << 16
            | speed << 24;
        let sizes = u64::from(bulk_in.packet_size) | u64::from(bulk_out.packet_size) << 16;
        self.opened(n, session, region, server, lent);
        Message::new(link::OK, [what, sizes, 0, 0])
    }

    fn opened(&mut self, n: usize, session: SessionId, ring: Region, server: Server<NoBell>, caps: [u64; 4]) {
        if let Some(place) = &mut self.places[n] {
            place.attached = true;
            place.open = Some(Open {
                session,
                ring,
                server,
                caps,
                pending: [None; OUTSTANDING + 1],
                broken: false,
                closing: false,
                gone: false,
                released: false,
            });
        }
    }

    /// Maps what a class driver lent: the pools for the controller, all three
    /// here, each checked to hold what was claimed of it (a short pool would
    /// be a DMA fault of the controller). `None`: refuse it.
    fn map(&self, n: usize, ring: u64, pool_in: u64, pool_out: u64, bell: u64, iova: u64) -> Option<(Region, Server<NoBell>)> {
        // Only memory of a window's size at most passes this.
        dma_map(self.space, ring, PROBE_IOVA, false).ok()?;
        dma_unmap(self.space, PROBE_IOVA).ok()?;
        dma_map(self.space, pool_in, iova, true).ok()?;
        dma_map(self.space, pool_out, iova + WINDOW as u64, false).ok()?;
        let ring_at = RING_AT + n * APART;
        let pools_at = POOLS_AT + n * APART;
        let notice = unmapped_bit(n);
        map_with_notice(ring, ring_at, self.note, notice).ok()?;
        map_with_notice(pool_in, pools_at, self.note, notice).ok()?;
        map_with_notice(pool_out, pools_at + WINDOW, self.note, notice).ok()?;
        let last = RING_PAGES * PAGE - 1;
        let mut byte = [0];
        // SAFETY: each address is inside the 2 MiB kept for one object of this
        // place, which holds nothing else; the accesses are guarded, so a byte
        // that is not there is an answer. The ring's is written back as read:
        // the client's memory, which it may change anyway.
        let held = unsafe {
            guarded::copy_in((ring_at + last) as *const u8, &mut byte).is_ok()
                && guarded::copy_out(&byte, (ring_at + last) as *mut u8).is_ok()
                && guarded::copy_in((pools_at + POOL_BYTES - 1) as *const u8, &mut byte).is_ok()
                && guarded::copy_in((pools_at + WINDOW + POOL_BYTES - 1) as *const u8, &mut byte).is_ok()
        };
        if !held {
            return None;
        }
        // SAFETY: the ring's `RING_PAGES` pages, mapped writable above and kept
        // until the session is finished; if they go, the guarded accesses of
        // the ring crate say `Lost`.
        let region = unsafe { Region::new(ring_at as *mut u8, RING_PAGES * PAGE) }.ok()?;
        let server = Server::attach(region, NoBell(Some(bell)), 0).ok()?;
        Some((region, server))
    }

    /// An unmap notice of place `n`. The bit may be an old one, from this
    /// program's own end of an earlier session: the memory is looked at.
    pub fn unmapped(&mut self, bus: &mut Bus<'_>, n: usize) {
        let Some(open) = self.places[n].as_mut().and_then(|p| p.open.as_mut()) else {
            return;
        };
        let mut byte = [0];
        let gone = [RING_AT + n * APART, POOLS_AT + n * APART, POOLS_AT + n * APART + WINDOW].iter().any(|&at| {
            // SAFETY: the first byte of an object this place mapped; guarded.
            unsafe { guarded::copy_in(at as *const u8, &mut byte) }.is_err()
        });
        if gone {
            open.broken = true;
            close(bus, open);
        }
    }

    /// Takes what the rings hold. Whether anything came.
    pub fn serve(&mut self, bus: &mut Bus<'_>, hw: &mut impl Hw) -> bool {
        let mut took = false;
        for place in self.places.iter_mut().flatten() {
            let Some(open) = &mut place.open else {
                continue;
            };
            for _ in 0..link::SUBMIT {
                if open.broken || open.closing || open.gone {
                    break;
                }
                match open.server.try_receive() {
                    Ok(Some(d)) => {
                        took = true;
                        request(bus, hw, open, d);
                    }
                    Ok(None) => break,
                    // Closed at once: another pass is due.
                    Err(_) => {
                        open.broken = true;
                        took = true;
                    }
                }
            }
        }
        took
    }

    /// Before a sleep: tells each client that a signal is wanted.
    pub fn arm(&self) {
        for open in self.places.iter().flatten().filter_map(|p| p.open.as_ref()) {
            let _ = open.ring.store_at(Word::ServerWake.offset(), 1, Relaxed);
        }
        fence(SeqCst);
    }

    /// The next time limit of a `CONTROL` or a `CLEAR`.
    pub fn next_deadline(&self) -> u64 {
        let open = self.places.iter().flatten().filter_map(|p| p.open.as_ref());
        open.flat_map(|o| o.pending.iter().flatten()).map(|p| p.deadline).min().unwrap_or(NEVER)
    }

    /// The limits `Bus` does not keep: a late control transfer is cancelled; a
    /// cancel or a clear that does not end resets the device.
    pub fn expire(&mut self, bus: &mut Bus<'_>, hw: &mut impl Hw, log: &mut Log) {
        let now = hw.now();
        for place in self.places.iter_mut().flatten() {
            let device = place.device;
            let Some(open) = &mut place.open else {
                continue;
            };
            for index in 0..OUTSTANDING {
                let Some(mut entry) = open.pending[index].filter(|p| p.deadline <= now) else {
                    continue;
                };
                // One cancel of the session's own covers every late `CONTROL`.
                let cancel = entry.kind == Kind::Control && !entry.late && (open.pending[OUTSTANDING].is_some() || {
                    let asked = Request::Cancel { endpoint: 0 };
                    let sent = bus.submit(hw, open.session, OUTSTANDING as u64, asked).is_ok();
                    if sent {
                        open.pending[OUTSTANDING] =
                            Some(Pending { tag: 0, kind: Kind::Own, deadline: NEVER, late: false });
                    }
                    sent
                });
                if cancel {
                    entry.late = true;
                    entry.deadline = now.saturating_add(GRACE_NS);
                } else {
                    log.line(format_args!("port {}: a request did not end in its time; the device is reset", device.port));
                    bus.reset_device(device);
                    entry.deadline = NEVER;
                }
                open.pending[index] = Some(entry);
            }
        }
    }

    /// What `Bus` says of sessions.
    pub fn event(&mut self, event: BusEvent) {
        match event {
            BusEvent::Done { session, tag, status: how, bytes } => {
                let Some(open) = self.find(session) else {
                    return;
                };
                let Some(entry) = usize::try_from(tag).ok().and_then(|t| open.pending.get_mut(t)?.take()) else {
                    return;
                };
                if entry.kind == Kind::Own {
                    return;
                }
                let status = match how {
                    Status::Ok => status::OK,
                    Status::Stall => status::STALL,
                    Status::Babble => status::BABBLE,
                    Status::Transaction => status::TRANSACTION,
                    Status::Failed(_) => status::FAILED,
                    Status::Cancelled if entry.late => status::TIMEOUT,
                    Status::Cancelled => status::CANCELLED,
                    Status::Timeout => status::TIMEOUT,
                    Status::Gone => status::GONE,
                    Status::Lost => status::LOST,
                };
                post(open, entry.tag, status, bytes);
            }
            BusEvent::SessionGone(session) => {
                if let Some(open) = self.find(session) {
                    open.gone = true;
                    let gone = Descriptor { opcode: GONE_NOW, ..Descriptor::default() };
                    let _ = open.server.try_post(&gone);
                }
            }
            BusEvent::Released(buffer) => {
                let n = (buffer.base().wrapping_sub(IOVA) / APART as u64) as usize;
                if let Some(open) = self.places.get_mut(n).and_then(|p| p.as_mut()?.open.as_mut()) {
                    open.released = true;
                }
            }
            _ => {}
        }
    }

    fn find(&mut self, session: SessionId) -> Option<&mut Open> {
        self.places.iter_mut().flatten().filter_map(|p| p.open.as_mut()).find(|o| o.session == session)
    }

    /// Closes what broke and frees what has ended. Called after `Bus::poll`.
    pub fn settle(&mut self, bus: &mut Bus<'_>) {
        for (n, place) in self.places.iter_mut().enumerate() {
            let Some(held) = place else {
                continue;
            };
            if let Some(open) = &mut held.open {
                if open.broken {
                    close(bus, open);
                }
                // A session of a slot that cannot be disabled is gone and not
                // released: its memory stays the controller's, and its place
                // taken.
                if !(open.gone && open.released) {
                    continue;
                }
                let iova = IOVA + (n * APART) as u64;
                let _ = dma_unmap(self.space, iova);
                let _ = dma_unmap(self.space, iova + WINDOW as u64);
                for slot in open.caps {
                    let _ = delete(slot);
                }
                held.open = None;
            }
            if held.unbound {
                *place = None;
            }
        }
    }
}

fn close(bus: &mut Bus<'_>, open: &mut Open) {
    if !open.closing {
        open.closing = true;
        bus.close(open.session);
    }
}

/// Posts a `DONE`. A ring with no room is a client that does not take its
/// answers: it has at most `OUTSTANDING` to come.
fn post(open: &mut Open, tag: u64, status: u32, bytes: u32) {
    let done = Descriptor { opcode: DONE, flags: status, tag, length: bytes, ..Descriptor::default() };
    if !matches!(open.server.try_post(&done), Ok(true)) {
        open.broken = true;
    }
}

/// Where in the session's buffer `length` bytes at the descriptor's offset of
/// pool `pool` are, if they are inside that pool.
fn inside(d: &Descriptor, pool: u32, length: u32) -> Option<u32> {
    if length == 0 {
        return Some(pool * WINDOW as u32);
    }
    let end = d.offset.checked_add(u64::from(length))?;
    (d.pool == pool && end <= POOL_BYTES as u64).then(|| pool * WINDOW as u32 + d.offset as u32)
}

/// One request of a class driver, from its own copy of the descriptor.
fn request(bus: &mut Bus<'_>, hw: &mut impl Hw, open: &mut Open, d: Descriptor) {
    let Some(index) = open.pending[..OUTSTANDING].iter().position(Option::is_none) else {
        post(open, d.tag, status::BUSY, 0);
        return;
    };
    let limit = d.inline[1].clamp(LIMIT_LEAST_NS, LIMIT_MOST_NS);
    let endpoint = u8::try_from(d.inline[0]).ok();
    let mut kind = Kind::Plain;
    let asked = match d.opcode {
        IN => endpoint.zip(inside(&d, 0, d.length)).map(|(endpoint, offset)| Request::In {
            endpoint,
            offset,
            length: d.length,
            limit_ns: Some(limit),
        }),
        OUT => endpoint.zip(inside(&d, 1, d.length)).map(|(endpoint, offset)| Request::Out {
            endpoint,
            offset,
            length: d.length,
            limit_ns: limit,
        }),
        CONTROL => {
            kind = Kind::Control;
            let setup = Setup::from_bytes(d.inline[0].to_le_bytes());
            let pool = u32::from(!setup.is_in());
            inside(&d, pool, u32::from(setup.length)).map(|offset| Request::Control { setup, offset })
        }
        CANCEL => endpoint.map(|endpoint| Request::Cancel { endpoint }),
        CLEAR => {
            kind = Kind::Clear;
            endpoint.map(|endpoint| Request::Clear { endpoint })
        }
        _ => None,
    };
    let Some(asked) = asked else {
        post(open, d.tag, status::REFUSED, 0);
        return;
    };
    let deadline = match kind {
        Kind::Control => hw.now().saturating_add(limit),
        Kind::Clear => hw.now().saturating_add(limit.max(CLEAR_LEAST_NS)),
        _ => NEVER,
    };
    open.pending[index] = Some(Pending { tag: d.tag, kind, deadline, late: false });
    if let Err(why) = bus.submit(hw, open.session, index as u64, asked) {
        open.pending[index] = None;
        let status = match why {
            Refused::NoSession => status::GONE,
            Refused::NotAllowed | Refused::Range => status::REFUSED,
            Refused::Halted => status::HALTED,
            Refused::Busy | Refused::Full => status::BUSY,
            Refused::Dead => status::LOST,
        };
        post(open, d.tag, status, 0);
    }
}
