//! The keyboard on the named port (`docs/design-usb.md`, stage U9): the root
//! task binds it, starts `usbkbd` on it with the capability that may send the
//! console `KEYS`, and supervises it as it does the stick's driver: started
//! again when it ends or says nothing, and after the limit the port is turned
//! off until the keyboard is taken out and put back.
//!
//! **What types:** one `usbkbd` at a time, only for the port
//! `usb-keyboard=` names, only that port's record with a keyboard's verdict.
//! The capability that types is this program's and the running driver's, and
//! whenever a driver is gone this program tells the console that nothing is
//! held.

use console::protocol::{Chunk, Reply, Request};
use nacre_supervise::{Action, Supervisor};
use nacre_usb::hid::RESET;
use user::link::usb::{
    disk::{AGAIN, READY},
    doorbell_bit, keyboard, verdict, Record, AGAIN as BIND_AGAIN, BIND, FULL, GONE, OK, PORT_OFF, SESSIONS, UNBIND,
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

pub(super) struct KeyboardPort {
    /// The controller's port `usb-keyboard=` names.
    port: u8,
    /// The console's endpoint with the badge that may send `KEYS`.
    console: u64,
    alive: u64,
    policy: Supervisor<1>,
    running: Option<Running>,
    badge: u64,
    bind_at: u64,
    again: u64,
    /// The generation of a keyboard its driver cannot serve: left alone until
    /// it is listed anew.
    refused: Option<u32>,
    look_at: u64,
    missed: u32,
    /// A failure that is not yet made good.
    failed_at: Option<u64>,
}

impl KeyboardPort {
    pub(super) fn new(port: u8, console: u64) -> Result<KeyboardPort, &'static str> {
        Ok(KeyboardPort {
            port,
            console,
            alive: create_notification(BUDGET).map_err(|_| "no notification")?,
            policy: super::supervise::policy()?,
            running: None,
            badge: 0x4b00_0000,
            bind_at: 0,
            again: AGAIN_NS,
            refused: None,
            look_at: 0,
            missed: 0,
            failed_at: None,
        })
    }

    pub(super) fn port(&self) -> u8 {
        self.port
    }

    /// The domain of the driver that runs or starts.
    pub(super) fn domain(&self) -> Option<u64> {
        self.running.as_ref().map(|r| r.domain)
    }

    pub(super) fn ended(&self) -> bool {
        self.running.as_ref().is_some_and(|r| r.starting.is_none() && ended(r.domain))
    }

    /// Tells the console that nothing is held down: what a driver that is gone
    /// could not.
    fn release_keys(&self) {
        let request = to_message(&Request::Keys(Chunk::take(&[RESET])).encode(), None);
        let answer = call(self.console, &request, 0, clock().saturating_add(CONSOLE_NS));
        if !answer.is_ok_and(|a| matches!(Reply::decode(&from_message(&a).0), Ok(Reply::Keys { .. }))) {
            println!("root: WRONG, usb: the console did not take the keys' release");
        }
    }

    /// The keyboard among `records` that is to be bound.
    fn wanted(&self, records: &[[u64; 4]]) -> Option<Record> {
        records
            .iter()
            .map(|&w| Record::from_words(w))
            .find(|r| r.port == self.port && r.verdict == verdict::KEYBOARD)
            .filter(|r| self.refused != Some(r.generation))
    }

    /// When [`KeyboardPort::tick`] is next to be called.
    pub(super) fn deadline(&self, records: &[[u64; 4]]) -> u64 {
        match &self.running {
            Some(r) if r.starting.is_some() => clock().saturating_add(STARTING_NS),
            Some(_) => self.look_at,
            None if self.wanted(records).is_some() => self.bind_at,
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
    ) -> Result<bool, &'static str> {
        let now = clock();
        if self.running.is_none() {
            if let Some(record) = self.wanted(records)
                && now >= self.bind_at
            {
                self.start(boot, xhci, &record, changed, bit)?;
            }
            return Ok(false);
        }
        let Some((report, answer, deadline)) = self.running.as_ref().and_then(|r| r.starting) else {
            if now >= self.look_at {
                self.look_at = now.saturating_add(BEAT_NS);
                let spoke = wait_until(self.alive, 0, clock()).is_ok_and(|bits| bits != 0);
                self.missed = if spoke { 0 } else { self.missed + 1 };
                if self.missed >= MISSED
                    && let Some(running) = &self.running
                {
                    println!("root: usb: port {}: the keyboard's driver stopped answering", self.port);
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
                let _ = wait_until(self.alive, 0, clock());
                self.look_at = clock().saturating_add(BEAT_NS);
                self.policy.ready(0, clock());
                println!("root: usb: port {}: the keyboard types", self.port);
                if let Some(at) = self.failed_at.take() {
                    println!("root: usb: typing again {} ms after the failure was noticed", (clock() - at) / 1_000_000);
                }
            }
            Some(AGAIN) => {
                self.end(xhci)?;
                self.later();
            }
            Some(_) => {
                self.refused = self.running.as_ref().map(|r| r.generation);
                self.end(xhci)?;
                println!(
                    "root: usb: port {}: this keyboard cannot be served; it is left alone until it is taken out and \
                     put back",
                    self.port
                );
            }
            None => {
                println!("root: usb: port {}: the keyboard's driver ended as it started", self.port);
                self.end(xhci)?;
                return self.failed(xhci);
            }
        }
        Ok(false)
    }

    /// The list was read whole: `records` is what there is. `over`: the driver
    /// has ended. `true` as for [`KeyboardPort::tick`].
    pub(super) fn listed(&mut self, xhci: &Xhci, records: &[[u64; 4]]) -> Result<bool, &'static str> {
        // Only a keyboard that typed can have left. One that is still starting
        // may have been bound on a record of before the reset that follows a
        // driver's end: its report says how it went, and the failures stand.
        let Some(generation) = self.running.as_ref().filter(|r| r.starting.is_none()).map(|r| r.generation) else {
            return Ok(false);
        };
        let there = records.iter().any(|&w| Record::from_words(w).generation == generation);
        if !there {
            // Taken out: it releases what it held and ends by itself.
            let domain = self.domain().unwrap_or(0);
            let give_up = clock().saturating_add(LEFT_NS);
            while !ended(domain) && clock() < give_up {
                sleep(10_000_000);
            }
            self.end(xhci)?;
            println!("root: usb: port {}: the keyboard left", self.port);
            // The next one starts with a clean record.
            self.policy = super::supervise::policy()?;
            self.failed_at = None;
            self.again = AGAIN_NS;
            self.bind_at = 0;
            return Ok(false);
        }
        if self.ended() {
            println!("root: usb: port {}: the keyboard's driver ended", self.port);
            self.end(xhci)?;
            return self.failed(xhci);
        }
        Ok(false)
    }

    fn later(&mut self) {
        self.bind_at = clock().saturating_add(self.again);
        self.again = (self.again * 2).min(AGAIN_MOST_NS);
    }

    /// Counts a failure: when to start the next one. At the limit the port is
    /// turned off, and `true` said.
    fn failed(&mut self, xhci: &Xhci) -> Result<bool, &'static str> {
        self.failed_at.get_or_insert(clock());
        if let Action::Restart { not_before_ns, .. } = self.policy.died(0, clock())[0] {
            self.bind_at = not_before_ns;
            self.policy.started(0);
            return Ok(false);
        }
        println!(
            "root: usb: port {}: turned off: the keyboard's driver failed too often; take the keyboard out, wait a few \
             seconds and put it back to try again",
            self.port
        );
        xhci.call(PORT_OFF, u64::from(self.port))?;
        self.policy = super::supervise::policy()?;
        self.failed_at = None;
        Ok(true)
    }

    fn start(
        &mut self,
        boot: &Boot,
        xhci: &Xhci,
        record: &Record,
        changed: u64,
        bit: u64,
    ) -> Result<(), &'static str> {
        self.badge += 1;
        let badge = self.badge;
        let device = u64::from(record.port) | u64::from(record.generation) << 32;
        let answered = xhci.call3(BIND, [badge, device, u64::from(record.interface)])?;
        let place = match answered.label {
            OK => usize::try_from(answered.words[0])
                .ok()
                .filter(|&n| n < SESSIONS)
                .ok_or("xhci named a place there is not")?,
            GONE => {
                self.bind_at = clock().saturating_add(AGAIN_NS);
                return Ok(());
            }
            FULL | BIND_AGAIN => {
                self.later();
                return Ok(());
            }
            _ => return Err("xhci refused the BIND of the keyboard"),
        };
        let report = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
        let session = derive(xhci.service, SEND | GRANT, badge).map_err(|_| "no session endpoint")?;
        let doorbell = derive(xhci.bell, SIGNAL, doorbell_bit(place)).map_err(|_| "no doorbell")?;
        let gives = [
            // Send only: it cannot be passed on.
            give(self.console, keyboard::CONSOLE, SEND, 0),
            give(session, keyboard::XHCI, SEND | GRANT, 0),
            give(doorbell, keyboard::DOORBELL, SIGNAL, 0),
            give(report, keyboard::REPORT, SEND, 0),
            give(self.alive, keyboard::ALIVE, SIGNAL, 1),
        ];
        let argument = u64::from(record.interface);
        let started = start_on_kept(boot, "usbkbd", argument, &gives, PAGES, DEEP_STACK_PAGES, &mut |_| {});
        // Only the driver keeps what it was given.
        for slot in [session, doorbell] {
            delete(slot).map_err(|_| "could not delete")?;
        }
        let Some((domain, budget)) = started else {
            delete(report).map_err(|_| "could not delete")?;
            self.unbind(xhci, badge)?;
            return Err("usbkbd did not start");
        };
        let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
        domain_notify(domain, changed, bit).map_err(|_| "could not ask to be told of usbkbd's end")?;
        self.running = Some(Running {
            generation: record.generation,
            domain,
            budget,
            badge,
            starting: Some((report, answer, clock().saturating_add(START_NS))),
        });
        Ok(())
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
