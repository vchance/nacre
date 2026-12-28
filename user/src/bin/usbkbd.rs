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

use user::mapping::Spot;
use core::sync::atomic::{fence, Ordering::{Relaxed, SeqCst}};

use console::protocol::{Chunk, Reply, Request, DATA};
use nacre_usb::hid::{Codes, Keyboard, REPORT_BYTES, RESET};
use nacre_usb::request::Setup;
use ring::{Bell, Client, Descriptor, Region, Word};
use user::link::usb::{
    self as link, disk::{AGAIN, FAILED, READY}, keyboard::{ALIVE, CONSOLE, DOORBELL, REPORT, XHCI}, status, ATTACH, CLEAR,
    CLEAR_LEAST_NS, COMPLETE, CONTROL, DONE, GONE_NOW, IN, LIMIT_MOST_NS, PING, POOL_BYTES, POOL_PAGES, RING_PAGES,
    SUBMIT,
};
use user::rights::SIGNAL;
use user::terminal::{from_message, to_message};
use user::{allocate, call, clock, create_notification, derive, map, println, signal, slots, wait_until, Message, BUDGET};

user::program!(main);

const PAGE: usize = 4096;
const RING_AT: Spot = user::spot!(0x5000_0000, 16 << 20);
const IN_AT: Spot = user::spot!(0x5100_0000, 16 << 20);
const OUT_AT: Spot = user::spot!(0x5200_0000, 16 << 20);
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
/// Well below the time after which the root task takes a driver that says
/// nothing for hung.
const CONSOLE_NS: u64 = 1_800_000_000;
/// A key repeats only when `xhci` has answered a `PING` this soon: while it
/// hangs no report arrives, and the key may be up.
const PONG_NS: u64 = 100_000_000;
const REPORT_NS: u64 = 10_000_000_000;
/// Failed transfers in a row after which the keyboard is given up.
const ERRORS_MOST: u32 = 8;
/// The lamps of the one-byte output report. They are set as the driver starts
/// and when Caps Lock changes; Num Lock is lit, as the console takes the keypad
/// for digits.
const NUM_LAMP: u8 = 1;
const CAPS_LAMP: u8 = 2;
/// A kernel of the restart test: the key with this usage ends the driver, as a
/// fault would, and the next one hangs it.
#[cfg(feature = "usb-crash-test")]
const CRASH_USAGE: u8 = 0x45;
#[cfg(feature = "usb-crash-test")]
const HANG_USAGE: u8 = 0x44;
/// F8: the report that releases the next key pressed is lost, as to a
/// transaction error. F7 down with another key: `xhci` hangs a second later.
#[cfg(feature = "usb-crash-test")]
const LOSE_USAGE: u8 = 0x41;
#[cfg(feature = "usb-crash-test")]
const HANG_XHCI_USAGE: u8 = 0x40;
/// F6: `xhci` ends, as a fault would.
#[cfg(feature = "usb-crash-test")]
const END_XHCI_USAGE: u8 = 0x3f;
/// F5: `xhci` makes DMA faults, and ends for them.
#[cfg(feature = "usb-crash-test")]
const FAULT_XHCI_USAGE: u8 = 0x3e;
#[cfg(feature = "usb-crash-test")]
#[derive(Default)]
struct Drill {
    lose: u8,
    hang_at: Option<u64>,
}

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
        let _ = signal(ALIVE);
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
    #[cfg(feature = "usb-crash-test")]
    drill: Drill,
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
        unsafe { ((OUT_AT.here() + LAMPS_AT) as *mut u8).write_volatile(lamps) };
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
        // The `PING` under way and when it was asked; `proven`: one has just
        // been answered in time.
        let mut ping: Option<(u64, u64)> = None;
        let mut proven = false;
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
            // While a `PING` is out its answer is what is waited for.
            let mut until = repeat.filter(|_| ping.is_none()).unwrap_or(u64::MAX).min(now.saturating_add(BEAT_NS));
            #[cfg(feature = "usb-crash-test")]
            {
                until = until.min(self.drill.hang_at.unwrap_or(u64::MAX));
            }
            if reading.is_none() {
                until = until.min(next_read);
            }
            if let Some(done) = self.session.next(until)? {
                if ping.is_some_and(|(tag, _)| tag == done.tag) {
                    proven = ping.take().is_some_and(|(_, at)| clock() < at.saturating_add(PONG_NS));
                } else if Some(done.tag) == self.lamps {
                    self.lamps = None;
                    self.light()?;
                } else if Some(done.tag) == reading {
                    reading = None;
                    let flags = self.test_status(done.flags, (done.length as usize).min(self.session.length as usize));
                    match flags {
                        status::OK => {
                            errors = 0;
                            let mut report = [0; ASKED_MOST as usize];
                            let length = (done.length as usize).min(self.session.length as usize);
                            // SAFETY: `length` bytes of the pool the controller
                            // writes, after the transfer's `DONE`, to memory of
                            // this program's own.
                            unsafe {
                                core::ptr::copy_nonoverlapping(
                                    (IN_AT.here() + REPORT_AT) as *const u8,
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
                            // A release may be among what was lost, and an idle
                            // keyboard says nothing again: nothing repeats.
                            self.keys.stop_repeat();
                            unchanged = false;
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
            let due = self.keys.next_repeat().is_some_and(|at| at <= now)
                && (unchanged || (reading.is_some() && now >= asked.saturating_add(QUIET_NS)));
            if due && proven {
                let codes = self.keys.tick(now);
                if !codes.as_bytes().is_empty() {
                    self.type_codes(codes)?;
                }
            } else if due && ping.is_none() {
                let tag = self.session.submit(Descriptor { opcode: PING, ..Descriptor::default() })?;
                ping = Some((tag, now));
            }
            proven = false;
            #[cfg(feature = "usb-crash-test")]
            self.hang_xhci(now)?;
        }
    }

    #[cfg(not(feature = "usb-crash-test"))]
    fn test_hooks(&mut self, _report: &[u8]) {}

    #[cfg(not(feature = "usb-crash-test"))]
    fn test_status(&mut self, flags: u32, _length: usize) -> u32 {
        flags
    }

    /// The status the transfer is taken to have ended with.
    #[cfg(feature = "usb-crash-test")]
    fn test_status(&mut self, flags: u32, length: usize) -> u32 {
        if flags != status::OK || length < REPORT_BYTES {
            return flags;
        }
        let mut report = [0; REPORT_BYTES];
        // SAFETY: the report's bytes of the pool the controller writes, after
        // the transfer's `DONE`, to memory of this program's own.
        unsafe {
            core::ptr::copy_nonoverlapping((IN_AT.here() + REPORT_AT) as *const u8, report.as_mut_ptr(), REPORT_BYTES)
        };
        let other = report[2..].iter().any(|&usage| usage != 0 && usage != LOSE_USAGE);
        match self.drill.lose {
            0 if report[2..].contains(&LOSE_USAGE) => self.drill.lose = 1,
            1 if other => self.drill.lose = 2,
            2 if report == [0; REPORT_BYTES] => {
                self.drill.lose = 0;
                println!("usbkbd: a report is lost, as the test asks");
                return status::TRANSACTION;
            }
            _ => {}
        }
        flags
    }

    #[cfg(feature = "usb-crash-test")]
    fn hang_xhci(&mut self, now: u64) -> Result<(), Over> {
        if self.drill.hang_at.is_some_and(|at| at <= now) {
            self.drill.hang_at = None;
            self.session.submit(Descriptor { opcode: link::HANG_NOW, ..Descriptor::default() })?;
        }
        Ok(())
    }

    #[cfg(feature = "usb-crash-test")]
    fn test_hooks(&mut self, report: &[u8]) {
        let Some(array) = report.get(2..REPORT_BYTES) else {
            return;
        };
        if array.contains(&END_XHCI_USAGE) {
            let end = Descriptor { opcode: link::HANG_NOW, inline: [1, 0, 0, 0], ..Descriptor::default() };
            let _ = self.session.submit(end);
        }
        if array.contains(&FAULT_XHCI_USAGE) {
            let fault = Descriptor { opcode: link::HANG_NOW, inline: [2, 0, 0, 0], ..Descriptor::default() };
            let _ = self.session.submit(fault);
        }
        if array.contains(&CRASH_USAGE) {
            println!("usbkbd: ending, as the test asks");
            user::exit();
        }
        if array.contains(&HANG_XHCI_USAGE) && array.iter().any(|&u| u != 0 && u != HANG_XHCI_USAGE) {
            self.drill.hang_at = Some(clock().saturating_add(1_000_000_000));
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
fn memory(pages: usize, at: Spot) -> Result<u64, Stop> {
    let memory = allocate(pages).map_err(|_| Stop::Failed("no memory"))?;
    map(memory, at.at(pages * PAGE)).map_err(|_| Stop::Failed("could not map its memory"))?;
    Ok(memory)
}

/// Lays the ring out and attaches it: the session.
fn attach() -> Result<Session, Stop> {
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
    let said = send(&[RESET]).map_err(|_| Stop::Failed("the console does not answer"))?;
    let caps = said.unwrap_or(false);
    let mut served = Served {
        session,
        keys: Keyboard::new(),
        interface,
        caps,
        // Whatever the lamps show, they are set: the lock is the console's and
        // outlives a keyboard.
        lit: !caps,
        lamps: None,
        #[cfg(feature = "usb-crash-test")]
        drill: Drill::default(),
    };
    served.light().map_err(|_| Stop::Failed("the keyboard left as it was set up"))?;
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

const _: () = assert!(user::mapping::apart(&[
    &[RING_AT, IN_AT, OUT_AT],
]));
