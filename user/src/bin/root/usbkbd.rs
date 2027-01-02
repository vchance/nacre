//! The keyboard on the named port (`docs/design-usb.md`, stage U9): the root
//! task binds it, starts `usbkbd` on it with the capability that may send the
//! console `KEYS`, and supervises it as it does the stick's driver: started
//! again when it ends or says nothing, and after the limit the port is turned
//! off until the keyboard is taken out and put back.
//!
//! **What types:** one `usbkbd` at a time, only for the port
//! `usb-keyboard=` names or the one `usbask.rs` gives by the rule for the
//! others, only that port's record with a keyboard's verdict.
//! The capability that types is this program's and the running driver's, and
//! whenever a driver is gone this program tells the console that nothing is
//! held.

use console::protocol::{Chunk, Pointer, Reply, Request};
use nacre_supervise::usbstick::{Next, Stick};
use nacre_usb::hid::RESET;
use super::disk::Made;
use user::link::usb::{
    disk::{AGAIN, READY},
    doorbell_bit, keyboard, verdict, At, Record, AGAIN as BIND_AGAIN, BIND, FULL, GONE, OK, PORT_OFF, SESSIONS, UNBIND,
};
use user::rights::{GRANT, SEND, SIGNAL};
use user::spawn::DEEP_STACK_PAGES;
use user::terminal::{from_message, to_message};
use user::{
    call, clock, create_endpoint, create_notification, create_reply, delete, derive, destroy, domain_end, domain_info,
    domain_notify, println, receive, reply, wait_until, Message, BUDGET, NEVER,
};

use super::super::{give, start_on_kept, Boot};
use super::disk::sleep;
use super::Xhci;

/// `usbkbd`'s budget: its image, stack, ring and their tables.
const PAGES: usize = 256;
const START_NS: u64 = 30_000_000_000;
/// While it starts, its report is looked for this often.
const STARTING_NS: u64 = 10_000_000;
/// Its signs of life are looked for this often, and after this many looks in a
/// row without one it is hung.
const BEAT_NS: u64 = 2_000_000_000;
const MISSED: u32 = 2;
const RELEASE_NS: u64 = 30_000_000_000;
const LEFT_NS: u64 = 3_000_000_000;
const CONSOLE_NS: u64 = 2_000_000_000;
const AGAIN_NS: u64 = 100_000_000;
const AGAIN_MOST_NS: u64 = 5_000_000_000;
/// The keyboard's driver's bit in the notification of signs of life, which it
/// shares with the stick's (`Xhci::alive`), whose bits are low ones.
pub(super) const ALIVE_BIT: u64 = 1 << 32;

/// A `usbkbd` that was started.
struct Running {
    generation: u32,
    domain: u64,
    budget: u64,
    badge: u64,
    /// While it has not reported: the endpoint, the reply object and the time
    /// it has.
    starting: Option<(u64, u64, u64)>,
}

/// The mouse's driver's bit there.
pub(super) const MOUSE_ALIVE_BIT: u64 = 1 << 33;

/// The port of the keyboard or, with `mouse`, of the mouse: the two are bound
/// and supervised alike, and what is said of the keyboard below is said of the
/// mouse too (`usbmouse`, `usb-mouse=`, `POINTER`).
pub(super) struct KeyboardPort {
    /// The place of the device that is served, as a record names it: the one
    /// `usb-keyboard=` names, or one given without a name (`usbask.rs`); 0 for
    /// none.
    port: u32,
    named: u32,
    expect: Option<u32>,
    /// The console's endpoint with the badge that may send `KEYS`.
    console: u64,
    mouse: bool,
    /// What counts as a failure and when the record is clean again: the rule
    /// of the stick's port (`nacre_supervise::usbstick`).
    record: Stick,
    /// The connection the driver that serves or starts was bound on, and
    /// whether this instance of `xhci` has had one.
    connection: u32,
    typed: bool,
    running: Option<Running>,
    badge: u64,
    bind_at: u64,
    again: u64,
    /// The connection whose keyboard was last said to be one that cannot be
    /// served.
    told: Option<u32>,
    look_at: u64,
    missed: u32,
    /// A failure that is not yet made good.
    failed_at: Option<u64>,
    /// The test of a supervisor that ends (`usb.rs`).
    #[cfg(feature = "usb-crash-test")]
    pub(super) ends_when_typing: bool,
}

impl KeyboardPort {
    pub(super) fn new(port: u32, console: u64, mouse: bool) -> Result<KeyboardPort, &'static str> {
        Ok(KeyboardPort {
            port,
            named: port,
            expect: None,
            console,
            mouse,
            record: Stick::new().ok_or("no policy")?,
            connection: 0,
            typed: false,
            running: None,
            badge: if mouse { 0x4d00_0000 } else { 0x4b00_0000 },
            bind_at: 0,
            again: AGAIN_NS,
            told: None,
            look_at: 0,
            missed: 0,
            failed_at: None,
            #[cfg(feature = "usb-crash-test")]
            ends_when_typing: false,
        })
    }

    pub(super) fn port(&self) -> u32 {
        self.port
    }

    /// What is at the port, as it is said.
    fn what(&self) -> &'static str {
        if self.mouse { "mouse" } else { "keyboard" }
    }

    fn program(&self) -> &'static str {
        if self.mouse { "usbmouse" } else { "usbkbd" }
    }

    fn alive_bit(&self) -> u64 {
        if self.mouse { MOUSE_ALIVE_BIT } else { ALIVE_BIT }
    }

    /// The port the boot options name; 0 for none.
    pub(super) fn named(&self) -> u32 {
        self.named
    }

    /// The connection a port that is not named was given on, if the port is
    /// such a one now.
    pub(super) fn given(&self) -> Option<u32> {
        self.expect
    }

    /// Another port from now on (`usbask.rs`): `expect`, the connection it was
    /// given on, for one that is not named. The driver of the one there was is
    /// ended.
    pub(super) fn set(&mut self, xhci: &Xhci, port: u32, expect: Option<u32>) -> Result<(), &'static str> {
        self.end(xhci)?;
        (self.port, self.expect) = (port, expect);
        (self.bind_at, self.again, self.told, self.failed_at) = (0, AGAIN_NS, None, None);
        // Nothing of the port it had: the controller's faults from here on are
        // not its driver's.
        self.typed = false;
        Ok(())
    }

    /// The domain of the driver that runs or starts.
    pub(super) fn domain(&self) -> Option<u64> {
        self.running.as_ref().map(|r| r.domain)
    }

    /// A new controller's driver.
    pub(super) fn new_instance(&mut self) {
        self.record.new_instance();
        self.typed = false;
        self.bind_at = 0;
        // What was given without a name was given by that controller's
        // connections: it is decided again.
        (self.port, self.expect) = (self.named, None);
    }

    /// Whether a driver has been bound in this instance of `xhci`.
    pub(super) fn typed(&self) -> bool {
        self.typed
    }

    /// The port is to be off for the controller's DMA faults
    /// (`nacre_supervise::usbstick::Faults`).
    pub(super) fn turn_off(&mut self) {
        self.record.clear();
        println!(
            "root: usb: port {}: turned off: DMA faults of the controller's driver, again and again; take the {} \
             out, wait a few seconds and put it back to try again",
            At(self.port),
            self.what()
        );
        self.failed_at = None;
    }

    /// Whether a driver has been started and has not reported.
    pub(super) fn starting(&self) -> bool {
        self.running.as_ref().is_some_and(|r| r.starting.is_some())
    }

    pub(super) fn ended(&self) -> bool {
        self.running.as_ref().is_some_and(|r| r.starting.is_none() && ended(r.domain))
    }

    /// Tells the console that nothing is held down: what a driver that is gone
    /// could not.
    fn release_keys(&self) {
        let request = if self.mouse {
            Request::Pointer(Pointer { gone: true, ..Pointer::default() })
        } else {
            Request::Keys(Chunk::take(&[RESET]))
        };
        let request = to_message(&request.encode(), None);
        let answer = call(self.console, &request, 0, clock().saturating_add(CONSOLE_NS));
        let taken = |a: Message| matches!(Reply::decode(&from_message(&a).0), Ok(Reply::Keys { .. } | Reply::Pointed));
        if !answer.is_ok_and(taken) {
            println!("root: WRONG, usb: the console did not take the keys' release");
        }
    }

    /// The keyboard among `records` that is to be bound.
    pub(super) fn wanted(&self, records: &[[u64; 4]]) -> Option<Record> {
        records
            .iter()
            .map(|&w| Record::from_words(w))
            .find(|r| {
                r.place() == self.port
                    && r.verdict == if self.mouse { verdict::MOUSE } else { verdict::KEYBOARD }
                    && self.expect.is_none_or(|connection| r.connection == connection)
            })
    }

    /// Whether no keyboard is bound and none is in the list to be.
    pub(super) fn awaited(&self, records: &[[u64; 4]]) -> bool {
        self.port != 0 && self.running.is_none() && self.wanted(records).is_none()
    }

    /// When [`KeyboardPort::tick`] is next to be called. `may_start`: no other
    /// driver is being started.
    pub(super) fn deadline(&self, records: &[[u64; 4]], may_start: bool) -> u64 {
        match &self.running {
            Some(r) if r.starting.is_some() => clock().saturating_add(STARTING_NS),
            Some(_) => self.look_at,
            None if may_start && self.wanted(records).is_some() => self.bind_at,
            None => NEVER,
        }
    }

    /// Binds, takes the report, looks for signs of life. `true`: the port is
    /// to be turned off, as the driver failed too often (and this call did it).
    pub(super) fn tick(
        &mut self,
        boot: &Boot,
        xhci: &Xhci,
        records: &[[u64; 4]],
        changed: u64,
        bit: u64,
        may_start: bool,
    ) -> Result<bool, &'static str> {
        let now = clock();
        if let Some(record) = self.wanted(records)
            && self.record.listed(record.connection)
        {
            (self.failed_at, self.bind_at, self.again) = (None, 0, AGAIN_NS);
        }
        if self.running.is_none() {
            if let Some(record) = self.wanted(records)
                && may_start
                && now >= self.bind_at
            {
                return self.start(boot, xhci, &record, changed, bit);
            }
            return Ok(false);
        }
        let Some((report, answer, deadline)) = self.running.as_ref().and_then(|r| r.starting) else {
            if now >= self.look_at {
                self.look_at = now.saturating_add(BEAT_NS);
                let spoke = wait_until(xhci.alive, self.alive_bit(), clock()).is_ok_and(|bits| bits != 0);
                self.missed = if spoke { 0 } else { self.missed + 1 };
                if self.missed >= MISSED
                    && let Some(running) = &self.running
                {
                    println!("root: usb: port {}: the {}'s driver stopped answering", At(self.port), self.what());
                    self.failed_at.get_or_insert(now);
                    let _ = domain_end(running.domain);
                    self.missed = 0;
                }
            }
            return Ok(false);
        };
        // Looked at first: a report that a driver which has ended since sent is
        // taken all the same.
        let dead = self.running.as_ref().is_some_and(|r| ended(r.domain));
        let said = receive(report, answer, 0, clock()).ok().map(|got| got.message.label);
        if said.is_none() && !dead && now < deadline {
            return Ok(false);
        }
        if said.is_some() {
            let _ = reply(answer, &Message::new(OK, [0; 4]));
        }
        for slot in [report, answer] {
            delete(slot).map_err(|_| "could not delete")?;
        }
        if let Some(running) = &mut self.running {
            running.starting = None;
        }
        match said {
            Some(READY) => {
                self.again = AGAIN_NS;
                self.missed = 0;
                let _ = wait_until(xhci.alive, self.alive_bit(), clock());
                self.look_at = clock().saturating_add(BEAT_NS);
                self.record.ready(clock());
                let does = if self.mouse { "moves the pointer" } else { "types" };
                println!("root: usb: port {}: the {} {does}", At(self.port), self.what());
                // A driver was just started: this program's places at their
                // fewest so far (`docs/design-one-kernel.md` 4.2).
                println!(
                    "root: usb: {} slots are free, {} at the least so far",
                    user::slots::free(),
                    user::slots::lowest()
                );
                if let Some(at) = self.failed_at.take() {
                    println!("root: usb: typing again {} ms after the failure was noticed", (clock() - at) / 1_000_000);
                }
                #[cfg(feature = "usb-crash-test")]
                if self.ends_when_typing {
                    println!("root: usb: the supervisor ends, as the boot options ask");
                    user::exit();
                }
            }
            Some(AGAIN) => {
                self.end(xhci)?;
                self.later();
            }
            Some(_) => {
                if self.told != Some(self.connection) {
                    println!("root: usb: port {}: this {} cannot be served", At(self.port), self.what());
                    self.told = Some(self.connection);
                }
                self.end(xhci)?;
                return self.failed(xhci);
            }
            None => {
                println!("root: usb: port {}: the {}'s driver ended as it started", At(self.port), self.what());
                self.end(xhci)?;
                return self.failed(xhci);
            }
        }
        Ok(false)
    }

    /// The list was read whole: `records` is what there is. A driver that has
    /// ended, or whose keyboard is gone, is ended. `true` as for
    /// [`KeyboardPort::tick`].
    pub(super) fn listed(&mut self, xhci: &Xhci, records: &[[u64; 4]]) -> Result<bool, &'static str> {
        // One that is still starting says itself how it went.
        let Some(generation) = self.running.as_ref().filter(|r| r.starting.is_none()).map(|r| r.generation) else {
            return Ok(false);
        };
        let gone = !records.iter().any(|&w| Record::from_words(w).generation == generation);
        if !gone && !self.ended() {
            return Ok(false);
        }
        // Another connection's keyboard is there: the one that was bound was
        // taken out, and there is nothing to count.
        let taken = self.wanted(records).is_some_and(|r| r.connection != self.connection);
        if gone {
            // It releases what it held and ends by itself.
            let domain = self.domain().unwrap_or(0);
            let give_up = clock().saturating_add(LEFT_NS);
            while !ended(domain) && clock() < give_up {
                sleep(10_000_000);
            }
            println!("root: usb: port {}: the {} left", At(self.port), self.what());
        } else {
            println!("root: usb: port {}: the {}'s driver ended", At(self.port), self.what());
        }
        self.end(xhci)?;
        if taken {
            return Ok(false);
        }
        // Reset or taken out, it is one failure of its keyboard, which the
        // next connection does not inherit.
        self.failed(xhci)
    }

    fn later(&mut self) {
        self.bind_at = clock().saturating_add(self.again);
        self.again = (self.again * 2).min(AGAIN_MOST_NS);
    }

    /// Takes what the record says of a failure: `true` if the port is to be
    /// turned off.
    fn counted(&mut self, next: Next) -> bool {
        self.failed_at.get_or_insert(clock());
        if let Next::Retry(not_before_ns) = next {
            self.bind_at = not_before_ns;
            return false;
        }
        println!(
            "root: usb: port {0}: turned off: the {1}'s driver failed too often; take the {1} out, wait a few \
             seconds and put it back to try again",
            At(self.port),
            self.what()
        );
        self.failed_at = None;
        true
    }

    /// Counts a failure, and turns the port off at the limit: `true` then.
    fn failed(&mut self, xhci: &Xhci) -> Result<bool, &'static str> {
        let next = self.record.failed(clock());
        let off = self.counted(next);
        if off {
            xhci.call(PORT_OFF, u64::from(self.port))?;
        }
        Ok(off)
    }

    fn start(
        &mut self,
        boot: &Boot,
        xhci: &Xhci,
        record: &Record,
        changed: u64,
        bit: u64,
    ) -> Result<bool, &'static str> {
        self.badge += 1;
        let badge = self.badge;
        self.connection = record.connection;
        self.typed = true;
        let device = u64::from(record.place()) | u64::from(record.generation) << 32;
        let answered = xhci.call3(BIND, [badge, device, u64::from(record.interface)])?;
        let place = match answered.label {
            OK => usize::try_from(answered.words[0])
                .ok()
                .filter(|&n| n < SESSIONS)
                .ok_or("xhci named a place there is not")?,
            GONE => {
                self.bind_at = clock().saturating_add(AGAIN_NS);
                return Ok(false);
            }
            FULL | BIND_AGAIN => {
                self.later();
                return Ok(false);
            }
            _ => {
                println!("root: usb: port {}: xhci refused the BIND of the {}", At(self.port), self.what());
                return self.failed(xhci);
            }
        };
        let mut made = Made::default();
        let channels = (|| {
            let report = made.keep(create_endpoint(BUDGET))?;
            let session = made.keep(derive(xhci.service, SEND | GRANT, badge))?;
            let doorbell = made.keep(derive(xhci.bell, SIGNAL, doorbell_bit(place)))?;
            Some((report, session, doorbell))
        })();
        let Some((report, session, doorbell)) = channels else {
            made.delete()?;
            self.unbind(xhci, badge)?;
            println!("root: usb: port {}: no capability for {} could be made", At(self.port), self.program());
            return self.failed(xhci);
        };
        let gives = [
            // Send only: it cannot be passed on.
            give(self.console, keyboard::CONSOLE, SEND, 0),
            give(session, keyboard::XHCI, SEND | GRANT, 0),
            give(doorbell, keyboard::DOORBELL, SIGNAL, 0),
            give(report, keyboard::REPORT, SEND, 0),
            give(xhci.alive, keyboard::ALIVE, SIGNAL, self.alive_bit()),
        ];
        let argument = u64::from(record.interface);
        let started = start_on_kept(boot, self.program(), argument, &gives, PAGES, DEEP_STACK_PAGES, &mut |_| {});
        // Only the driver keeps what it was given.
        for slot in [session, doorbell] {
            delete(slot).map_err(|_| "could not delete")?;
        }
        let Some((domain, budget)) = started else {
            delete(report).map_err(|_| "could not delete")?;
            self.unbind(xhci, badge)?;
            println!("root: usb: port {}: {} did not start", At(self.port), self.program());
            return self.failed(xhci);
        };
        // Made once the start's own places are free again: with it, a start
        // beside a stick's waiting driver would fill this program's table.
        // Nor does one run on whose end this program would not be told of.
        let answer = create_reply(BUDGET).ok();
        let told = domain_notify(domain, changed, bit).is_ok();
        let (Some(answer), true) = (answer, told) else {
            // Deleted first: unbinding needs a place for its doorbell.
            destroy(budget).map_err(|_| "could not destroy usbkbd's budget")?;
            for slot in [Some(domain), Some(budget), Some(report), answer].into_iter().flatten() {
                delete(slot).map_err(|_| "could not delete")?;
            }
            self.unbind(xhci, badge)?;
            println!("root: usb: port {}: {} could not be watched", At(self.port), self.program());
            return self.failed(xhci);
        };
        self.record.started();
        self.running = Some(Running {
            generation: record.generation,
            domain,
            budget,
            badge,
            starting: Some((report, answer, clock().saturating_add(START_NS))),
        });
        Ok(false)
    }

    /// Unbinds `badge` and waits until the controller is done with the session.
    fn unbind(&self, xhci: &Xhci, badge: u64) -> Result<(), &'static str> {
        let give_up = clock().saturating_add(RELEASE_NS);
        loop {
            let label = xhci.call3(UNBIND, [badge, 0, 0])?.label;
            if label == OK {
                return Ok(());
            }
            if label != BIND_AGAIN {
                return Err("xhci refused the UNBIND of the keyboard");
            }
            if clock() >= give_up {
                println!("root: usb: the keyboard's session is not released yet; its driver is ended all the same");
                return Ok(());
            }
            sleep(1_000_000);
        }
    }

    /// Unbinds the driver, ends it and releases what it held.
    fn end(&mut self, xhci: &Xhci) -> Result<(), &'static str> {
        let Some(badge) = self.running.as_ref().map(|r| r.badge) else {
            return Ok(());
        };
        let unbound = self.unbind(xhci, badge);
        self.reap()?;
        unbound
    }

    /// Ends the driver with nothing to unbind (its `xhci` is gone), and
    /// releases what it held.
    pub(super) fn reap(&mut self) -> Result<(), &'static str> {
        let Some(running) = self.running.take() else {
            return Ok(());
        };
        destroy(running.budget).map_err(|_| "could not destroy usbkbd's budget")?;
        if let Some((report, answer, _)) = running.starting {
            for slot in [report, answer] {
                delete(slot).map_err(|_| "could not delete")?;
            }
        }
        for slot in [running.domain, running.budget] {
            delete(slot).map_err(|_| "could not delete")?;
        }
        // After it is gone: nothing of its comes after this.
        self.release_keys();
        Ok(())
    }
}

fn ended(domain: u64) -> bool {
    domain_info(domain).map_or(true, |i| i.state == abi::domain::state::ENDED)
}
