//! `usbmouse`'s pipe session to `xhci` and its report to the root task, as
//! `usbkbd` has them (which keeps its own). The slots are
//! `user::link::usb::keyboard`'s.

use core::sync::atomic::{Ordering::{Relaxed, SeqCst}, fence};

use nacre_usb::request::Setup;
use ring::{Bell, Client, Descriptor, Region, Word};
use user::link::usb::{
    self as link, keyboard::{ALIVE, DOORBELL, REPORT, XHCI}, ATTACH, COMPLETE, CONTROL, DONE, GONE_NOW, POOL_BYTES,
    POOL_PAGES, RING_PAGES, SUBMIT,
};
use user::mapping::Spot;
use user::rights::SIGNAL;
use user::{allocate, call, clock, create_notification, derive, map, signal, wait_until, Message, BUDGET};

const PAGE: usize = 4096;
const RING_AT: Spot = user::spot!(0x5000_0000, 16 << 20);
const IN_AT: Spot = user::spot!(0x5100_0000, 16 << 20);
const OUT_AT: Spot = user::spot!(0x5200_0000, 16 << 20);
/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[Spot] = &[RING_AT, IN_AT, OUT_AT];
/// The most asked of the interrupt endpoint: a boot report is 3 bytes, and a
/// device with larger packets may send more.
const ASKED_MOST: u16 = 64;
const _: () = assert!(ASKED_MOST as usize <= POOL_BYTES);
/// The longest wait without a word that the program is alive.
pub const BEAT_NS: u64 = 500_000_000;
const ATTACH_NS: u64 = 10_000_000_000;
const CONTROL_NS: u64 = 3_000_000_000;
const REPORT_NS: u64 = 10_000_000_000;

pub struct Doorbell;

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

/// The mouse is gone, or cannot be served: what was held is released.
pub struct Over;

pub enum Stop {
    Again,
    Failed(&'static str),
}

pub struct Session {
    client: Client<Doorbell>,
    ring: Region,
    note: u64,
    /// The interrupt endpoint and what is asked of it.
    pub endpoint: u8,
    pub length: u32,
    tag: u64,
}

impl Session {
    pub fn submit(&mut self, mut d: Descriptor) -> Result<u64, Over> {
        self.tag += 1;
        d.tag = self.tag;
        match self.client.try_submit(&d) {
            Ok(true) => Ok(d.tag),
            _ => Err(Over),
        }
    }

    /// The next answer, waiting until `until` for one.
    pub fn next(&mut self, until: u64) -> Result<Option<Descriptor>, Over> {
        loop {
            for _ in 0..2 {
                match self.client.try_complete() {
                    Ok(Some(d)) if d.opcode == DONE => return Ok(Some(d)),
                    Ok(Some(d)) if d.opcode == GONE_NOW => return Err(Over),
                    Ok(Some(_)) => {}
                    Ok(None) => {}
                    Err(_) => return Err(Over),
                }
                // Say that a signal is wanted, then look once more.
                let _ = self.ring.store_at(Word::ClientWake.offset(), 1, Relaxed);
                fence(SeqCst);
            }
            let _ = signal(ALIVE);
            if clock() >= until {
                return Ok(None);
            }
            let _ = wait_until(self.note, u64::MAX, until.min(clock().saturating_add(BEAT_NS)));
        }
    }

    /// A control transfer with no data, and its answer: the status.
    pub fn control(&mut self, setup: Setup) -> Result<u32, Over> {
        let tag = self.submit(Descriptor {
            opcode: CONTROL,
            pool: 1,
            offset: 0,
            length: u32::from(setup.length),
            inline: [u64::from_le_bytes(setup.to_bytes()), CONTROL_NS, 0, 0],
            ..Descriptor::default()
        })?;
        let until = clock().saturating_add(CONTROL_NS * 2);
        loop {
            match self.next(until)? {
                Some(d) if d.tag == tag => return Ok(d.flags),
                Some(_) => {}
                None => return Err(Over),
            }
        }
    }

    /// The first bytes of the pool the controller writes, at most `into`'s: of
    /// a transfer that is done, before the next is submitted.
    pub fn report_bytes(&self, into: &mut [u8]) {
        let length = into.len().min(ASKED_MOST as usize);
        // SAFETY: `length` bytes of the pool mapped by `attach`, to memory of
        // this program's own.
        unsafe { core::ptr::copy_nonoverlapping(IN_AT.here() as *const u8, into.as_mut_ptr(), length) };
    }
}

/// `pages` pages of this program's budget, mapped at `at`: the capability.
fn memory(pages: usize, at: Spot) -> Result<u64, Stop> {
    let memory = allocate(pages).map_err(|_| Stop::Failed("no memory"))?;
    map(memory, at.at(pages * PAGE)).map_err(|_| Stop::Failed("could not map its memory"))?;
    Ok(memory)
}

/// Lays the ring out and attaches it: the session, which asks at least
/// `least` bytes of the endpoint.
pub fn attach(least: usize) -> Result<Session, Stop> {
    let ring = memory(RING_PAGES, RING_AT)?;
    let note = create_notification(BUDGET).map_err(|_| Stop::Failed("no notification"))?;
    let wake = derive(note, SIGNAL, 1).map_err(|_| Stop::Failed("no signal"))?;
    // SAFETY: the ring's pages, mapped writable above for this program's whole
    // life and shared only with `xhci`, which the ring crate treats as hostile.
    let region = unsafe { Region::new(RING_AT.here() as *mut u8, RING_PAGES * PAGE) }.map_err(|_| Stop::Failed("no ring"))?;
    ring::init(region, SUBMIT, COMPLETE).map_err(|_| Stop::Failed("the ring could not be laid out"))?;
    let message = Message::new(ATTACH, [RING_PAGES as u64, POOL_PAGES as u64, POOL_PAGES as u64, 0])
        .with_capabilities(&[ring as u16, wake as u16], false);
    signal(DOORBELL).map_err(|_| Stop::Failed("could not ring xhci"))?;
    let answer = call(XHCI, &message, 2, clock().saturating_add(ATTACH_NS))
        .map_err(|_| Stop::Failed("xhci does not answer"))?;
    match answer.label {
        link::OK => {}
        // Gone: the list it was bound from is older than a reset of the port.
        link::AGAIN | link::GONE => return Err(Stop::Again),
        _ => return Err(Stop::Failed("xhci refused the session")),
    }
    // The pools are `xhci`'s memory, lent with the answer.
    for (slot, at) in answer.slots.into_iter().zip([IN_AT.at(POOL_PAGES * PAGE), OUT_AT.at(POOL_PAGES * PAGE)]) {
        map(u64::from(slot), at).map_err(|_| Stop::Failed("could not map a pool"))?;
    }
    let endpoint = (answer.words[0] >> 8) as u8;
    let packet = answer.words[1] as u16;
    if endpoint & 0x80 == 0 {
        return Err(Stop::Failed("no interrupt endpoint"));
    }
    let client = Client::attach(region, Doorbell, 0).map_err(|_| Stop::Failed("the ring is not a ring"))?;
    Ok(Session {
        client,
        ring: region,
        note,
        endpoint,
        length: u32::from(packet.clamp(least as u16, ASKED_MOST)),
        tag: 0,
    })
}

pub fn report(label: u32) {
    let _ = call(REPORT, &Message::new(label, [0; 4]), 0, clock().saturating_add(REPORT_NS));
}
