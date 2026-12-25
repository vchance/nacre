//! A USB boot keyboard (`docs/design-usb.md` 7.4, stage U9): the reports of
//! its interrupt endpoint, over a pipe session to `xhci`, become scan codes
//! that the console takes. The logic of reports and repeats is
//! `nacre_usb::hid`.
//!
//! It holds no device and no DMA space, and of the console only the one
//! capability that may send `KEYS`: it types, and reads nothing
//! (`user::link::usb::keyboard`). The root task starts it only for the port the
//! owner named.
//!
//! One transfer is under way at a time, and no sooner than [`PACE_NS`] after
//! the one before: a device that floods is read at that rate. A keyboard that
//! leaves, and a driver that ends for any reason it can see, releases what was
//! held; for one that dies the root task tells the console.
#![no_std]
#![no_main]

use core::sync::atomic::{fence, Ordering::{Relaxed, SeqCst}};

use console::protocol::{Chunk, Reply, Request, DATA};
use nacre_usb::hid::{Codes, Keyboard, REPORT_BYTES, RESET};
use nacre_usb::request::Setup;
use ring::{Bell, Client, Descriptor, Region, Word};
use user::link::usb::{
    self as link, disk::{AGAIN, FAILED, READY}, keyboard::{ALIVE, CONSOLE, DOORBELL, REPORT, XHCI}, status, ATTACH, CLEAR,
    CLEAR_LEAST_NS, COMPLETE, CONTROL, DONE, GONE_NOW, IN, LIMIT_MOST_NS, POOL_BYTES, POOL_PAGES, RING_PAGES,
    SUBMIT,
};
use user::rights::SIGNAL;
use user::terminal::{from_message, to_message};
use user::{allocate, call, clock, create_notification, derive, map, println, signal, slots, wait_until, Message, BUDGET};

user::program!(main);

const PAGE: usize = 4096;
const RING_AT: usize = 0x4000_5000_0000;
const IN_AT: usize = 0x4000_5100_0000;
const OUT_AT: usize = 0x4000_5200_0000;
/// Where the reports arrive in the pool the controller writes, and where the
/// lamps' byte is in the other.
const REPORT_AT: usize = 0;
const LAMPS_AT: usize = 0;
/// The most asked of the interrupt endpoint: a boot report is 8 bytes, and a
/// device with larger packets may send more.
const ASKED_MOST: u16 = 64;
const _: () = assert!(ASKED_MOST as usize <= POOL_BYTES);
/// Between two transfers, at least.
const PACE_NS: u64 = 4_000_000;
/// A key repeats only when the keyboard has had this long to say that it is
/// up, or has just said that nothing changed: a release that is still on its
/// way (a slow console, a busy machine) types nothing more.
const QUIET_NS: u64 = 30_000_000;
/// The longest wait without a word that this program is alive.
const BEAT_NS: u64 = 500_000_000;
const ATTACH_NS: u64 = 10_000_000_000;
const CONTROL_NS: u64 = 3_000_000_000;
const CONSOLE_NS: u64 = 5_000_000_000;
const REPORT_NS: u64 = 10_000_000_000;
/// Failed transfers in a row after which the keyboard is given up.
const ERRORS_MOST: u32 = 8;
/// The lamps of the one-byte output report. They are set when Caps Lock
/// changes, and then Num Lock is lit: the console takes the keypad for digits.
const NUM_LAMP: u8 = 1;
const CAPS_LAMP: u8 = 2;
/// A kernel of the restart test: the key with this usage ends the driver, as a
/// fault would, and the next one hangs it.
#[cfg(feature = "usb-crash-test")]
const CRASH_USAGE: u8 = 0x45;
#[cfg(feature = "usb-crash-test")]
const HANG_USAGE: u8 = 0x44;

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

/// The keyboard is gone, or cannot be served: what was held is released.
struct Over;

struct Session {
    client: Client<Doorbell>,
    ring: Region,
    note: u64,
    /// The interrupt endpoint and what is asked of it.
    endpoint: u8,
    length: u32,
    tag: u64,
}

impl Session {
    fn submit(&mut self, mut d: Descriptor) -> Result<u64, Over> {
        self.tag += 1;
        d.tag = self.tag;
        match self.client.try_submit(&d) {
            Ok(true) => Ok(d.tag),
            _ => Err(Over),
        }
    }

    /// The next answer, waiting until `until` for one.
    fn next(&mut self, until: u64) -> Result<Option<Descriptor>, Over> {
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

    /// A control transfer with no data from the device, and its answer: the
    /// status.
    fn control(&mut self, setup: Setup) -> Result<u32, Over> {
        let tag = self.submit(Descriptor {
            opcode: CONTROL,
            pool: 1,
            offset: LAMPS_AT as u64,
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
}

/// The console, told of what was pressed. The answer says whether caps lock is
/// on; `Err`: the console does not take it.
fn send(codes: &[u8]) -> Result<Option<bool>, Over> {
    let mut caps = None;
    for part in codes.chunks(DATA) {
        let request = to_message(&Request::Keys(Chunk::take(part)).encode(), None);
        let answer = call(CONSOLE, &request, 0, clock().saturating_add(CONSOLE_NS)).map_err(|_| Over)?;
        match Reply::decode(&from_message(&answer).0) {
            Ok(Reply::Keys { caps_lock }) => caps = Some(caps_lock),
            _ => {
                println!("usbkbd: the console refused the keys");
                return Err(Over);
            }
        }
    }
    Ok(caps)
}

/// The keyboard as it is served.
struct Served {
    session: Session,
    keys: Keyboard,
    interface: u8,
    /// Caps lock as the console last said, and as the lamp was last set.
    caps: bool,
    lit: bool,
    /// The transfer under way for the lamps.
    lamps: Option<u64>,
}

impl Served {
    fn type_codes(&mut self, codes: Codes) -> Result<(), Over> {
        if let Some(caps) = send(codes.as_bytes())? {
            self.caps = caps;
        }
        self.light()
    }

    /// Sets the lamp if it is not as the lock is; one transfer at a time.
    fn light(&mut self) -> Result<(), Over> {
        if self.lamps.is_some() || self.lit == self.caps {
            return Ok(());
        }
        let lamps = NUM_LAMP | if self.caps { CAPS_LAMP } else { 0 };
        // SAFETY: the first byte of the pool only this program writes, mapped
        // at `OUT_AT` for its whole life; no transfer is reading it.
        unsafe { ((OUT_AT + LAMPS_AT) as *mut u8).write_volatile(lamps) };
        let setup = Setup::set_lamps(self.interface);
        self.lamps = Some(self.session.submit(Descriptor {
            opcode: CONTROL,
            pool: 1,
            offset: LAMPS_AT as u64,
            length: 1,
            inline: [u64::from_le_bytes(setup.to_bytes()), CONTROL_NS, 0, 0],
            ..Descriptor::default()
        })?);
        self.lit = self.caps;
        Ok(())
    }

    /// Reads reports until the keyboard is gone.
    fn serve(&mut self) -> Result<core::convert::Infallible, Over> {
        let mut reading = None;
        let mut next_read = 0;
        let mut errors = 0;
        let mut asked = 0;
        let mut unchanged = false;
        loop {
            let now = clock();
            if reading.is_none() && now >= next_read {
                next_read = now.saturating_add(PACE_NS);
                asked = now;
                reading = Some(self.session.submit(Descriptor {
                    opcode: IN,
                    offset: REPORT_AT as u64,
                    length: self.session.length,
                    inline: [u64::from(self.session.endpoint), LIMIT_MOST_NS, 0, 0],
                    ..Descriptor::default()
                })?);
            }
            let repeat = self.keys.next_repeat().map(|at| match reading {
                Some(_) if !unchanged => at.max(asked.saturating_add(QUIET_NS)),
                _ => at,
            });
            let mut until = repeat.unwrap_or(u64::MAX).min(now.saturating_add(BEAT_NS));
            if reading.is_none() {
                until = until.min(next_read);
            }
            if let Some(done) = self.session.next(until)? {
                if Some(done.tag) == self.lamps {
                    self.lamps = None;
                    self.light()?;
                } else if Some(done.tag) == reading {
                    reading = None;
                    match done.flags {
                        status::OK => {
                            errors = 0;
                            let mut report = [0; ASKED_MOST as usize];
                            let length = (done.length as usize).min(self.session.length as usize);
                            // SAFETY: `length` bytes of the pool the controller
                            // writes, after the transfer's `DONE`, to memory of
                            // this program's own.
                            unsafe {
                                core::ptr::copy_nonoverlapping(
                                    (IN_AT + REPORT_AT) as *const u8,
                                    report.as_mut_ptr(),
                                    length,
                                )
                            };
                            self.test_hooks(&report[..length]);
                            let codes = self.keys.report(&report[..length], clock());
                            unchanged = codes.as_bytes().is_empty();
                            if !unchanged {
                                self.type_codes(codes)?;
                            }
                        }
                        // Nothing was pressed for as long as a request may wait.
                        status::TIMEOUT => {}
                        status::GONE => return Err(Over),
                        how => {
                            errors += 1;
                            if errors > ERRORS_MOST {
                                println!("usbkbd: the keyboard's transfers keep failing");
                                return Err(Over);
                            }
                            if how == status::STALL || how == status::HALTED {
                                let endpoint = u64::from(self.session.endpoint);
                                self.session.submit(Descriptor {
                                    opcode: CLEAR,
                                    inline: [endpoint, CLEAR_LEAST_NS, 0, 0],
                                    ..Descriptor::default()
                                })?;
                                next_read = clock().saturating_add(100_000_000);
                            }
                        }
                    }
                }
            }
            let now = clock();
            if unchanged || (reading.is_some() && now >= asked.saturating_add(QUIET_NS)) {
                let codes = self.keys.tick(now);
                if !codes.as_bytes().is_empty() {
                    self.type_codes(codes)?;
                }
            }
        }
    }

    #[cfg(not(feature = "usb-crash-test"))]
    fn test_hooks(&mut self, _report: &[u8]) {}

    #[cfg(feature = "usb-crash-test")]
    fn test_hooks(&mut self, report: &[u8]) {
        let Some(array) = report.get(2..REPORT_BYTES) else {
            return;
        };
        if array.contains(&CRASH_USAGE) {
            println!("usbkbd: ending, as the test asks");
            user::exit();
        }
        if array.contains(&HANG_USAGE) {
            println!("usbkbd: hanging, as the test asks");
            loop {
                let _ = wait_until(self.session.note, u64::MAX, u64::MAX);
                // Its own signals wake it: it says nothing all the same.
                let _ = wait_until(self.session.note, u64::MAX, clock().saturating_add(BEAT_NS));
            }
        }
    }
}

enum Stop {
    Again,
    Failed(&'static str),
}

/// `pages` pages of this program's budget, mapped at `at`: the capability.
fn memory(pages: usize, at: usize) -> Result<u64, Stop> {
    let memory = allocate(pages).map_err(|_| Stop::Failed("no memory"))?;
    map(memory, at).map_err(|_| Stop::Failed("could not map its memory"))?;
    Ok(memory)
}

/// Lays the ring out and attaches it: the session.
fn attach() -> Result<Session, Stop> {
    let ring = memory(RING_PAGES, RING_AT)?;
    let note = create_notification(BUDGET).map_err(|_| Stop::Failed("no notification"))?;
    let wake = derive(note, SIGNAL, 1).map_err(|_| Stop::Failed("no signal"))?;
    // SAFETY: the ring's pages, mapped writable above for this program's whole
    // life and shared only with `xhci`, which the ring crate treats as hostile.
    let region = unsafe { Region::new(RING_AT as *mut u8, RING_PAGES * PAGE) }.map_err(|_| Stop::Failed("no ring"))?;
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
    for (slot, at) in answer.slots.into_iter().zip([IN_AT, OUT_AT]) {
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
        length: u32::from(packet.clamp(REPORT_BYTES as u16, ASKED_MOST)),
        tag: 0,
    })
}

fn report(label: u32) {
    let _ = call(REPORT, &Message::new(label, [0; 4]), 0, clock().saturating_add(REPORT_NS));
}

fn run(interface: u8) -> Result<(), Stop> {
    let mut session = attach()?;
    let gone = |_| Stop::Failed("the keyboard left as it was set up");
    // The boot protocol, which this driver is written for, or nothing.
    let how = session.control(Setup::set_boot_protocol(interface)).map_err(gone)?;
    if how != status::OK {
        return Err(Stop::Failed("the keyboard does not take the boot protocol"));
    }
    // A report on a change only. A keyboard may refuse this (a stall): its
    // repeated reports then say nothing new.
    session.control(Setup::set_idle(interface, 0)).map_err(gone)?;
    // What an earlier driver left down in the console is up.
    send(&[RESET]).map_err(|_| Stop::Failed("the console does not answer"))?;
    let mut served = Served { session, keys: Keyboard::new(), interface, caps: false, lit: false, lamps: None };
    report(READY);
    let Err(Over) = served.serve();
    let codes = served.keys.release_all();
    // Also when there are no codes: the console is told that nothing is held.
    let _ = send(codes.as_bytes());
    let _ = send(&[RESET]);
    println!("usbkbd: the keyboard is gone");
    Ok(())
}

fn main(argument: usize) {
    for slot in [CONSOLE, XHCI, DOORBELL, REPORT, ALIVE] {
        slots::reserve(slot);
    }
    match run(argument as u8) {
        Ok(()) => {}
        Err(Stop::Again) => report(AGAIN),
        Err(Stop::Failed(what)) => {
            println!("usbkbd: {what}");
            report(FAILED);
        }
    }
}
