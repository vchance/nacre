//! The reader beside the stick's driver in the kernel `full`
//! (`docs/design-one-kernel.md` 3.1 and 8): one `usbread` for each `usbdisk`
//! that serves, with a badge that reads. Both end together, so a stick that is
//! put in has a new pair, and a new endpoint under `usbread`'s block session.
//!
//! The stick endpoint is one for the whole boot, so that the shell keeps its
//! capability from one stick to the next. While no `usbread` runs the root task
//! answers there itself, that there is no stick.
//!
//! `usbread` says between requests that it is alive, and once, at its start,
//! if the volume cannot be read. One that says nothing for [`SILENT_NS`] is
//! ended. It is ended with no call of the root task's: it holds nothing that
//! has to be said first.
//!
//! In the kernel `full-save` the reader makes way for `usbput` while files
//! are saved (`docs/design-stick-write.md`): the pair is ended, and `usbdisk` is
//! started with one client that may write, on the same stick as it was put in
//! or not at all. No capability that may write is made at any other time.
//! The shell calls `usbput` on an endpoint of its own, which no `usbread` has.
//!
//! In a kernel without the program, the USB test kernels, there is none of
//! this: [`Reports::new`] makes nothing.

use nacre_stick::Status;
#[cfg(feature = "stick-save")]
use user::link::usb::SUPERVISOR_SAVE;
use user::link::usb::{SUPERVISOR_STICK, BIT_UNREADABLE};
use user::rights::{GRANT, RECEIVE, SEND, SIGNAL};
use user::spawn::{Give, DEEP_STACK_PAGES};
use user::{
    clock, create_reply, delete, destroy, domain_end, domain_info, domain_notify, println, receive, reply, Message,
    BUDGET, NEVER, NO_SLOT,
};

use super::disk::{Clients, Running};
use super::Boot;
use super::super::{give, start_on_kept};

/// What a supervised driver's capabilities are made for: one client.
pub(super) const CLIENTS: Clients = Clients::One;
/// The badge of the session of `Clients::Saver`, which only a kernel that
/// saves ever asks for.
#[cfg(feature = "stick-save")]
pub(super) const BADGE: u64 = nacre_blk::WRITER_BADGE;
#[cfg(not(feature = "stick-save"))]
pub(super) const BADGE: u64 = nacre_blk::CLIENT_BADGE;
/// The longest `usbread` may be at one request.
const SILENT_NS: u64 = 150_000_000_000;
/// Its bit on the drivers' notification of life (`usbdisk` has bit 1).
const BIT_ALIVE: u64 = 2;
/// `usbread`'s budget: its image, stack, buffers and the FAT code's lists.
const PAGES: usize = 1024;
/// `usbput`'s: beside its image, stack and buffers, 1,024 pages for the file.
#[cfg(feature = "stick-save")]
const PUT_PAGES: usize = 2048;
/// The longest a `usbput` may run, whatever it says: the right to write does
/// not outlive a save by more. It begins no write that this would cut off
/// (`nacre_stick::SAVE_LAST_NS`).
#[cfg(feature = "stick-save")]
const PUT_NS: u64 = nacre_stick::SAVE_TOTAL_NS;
#[cfg(feature = "stick-save")]
const _: () = assert!(SILENT_NS <= nacre_stick::SAVE_SILENT_NS);
/// A call is answered this soon when there is no `usbread`, and most calls at
/// one look.
const LOOK_NS: u64 = 500_000_000;
const LOOKS: usize = 8;
/// The rules by which `xhci` turns off a port that lists its stick too often,
/// and resets no stick for now that it has reset often.
#[cfg(feature = "stick-save")]
const OFTEN: [nacre_supervise::usbstick::Often; 2] = [
    nacre_supervise::usbstick::Often { most: nacre_xhci::LISTINGS as usize, within: nacre_xhci::LISTINGS_NS, spare: 4 },
    nacre_supervise::usbstick::Often { most: nacre_xhci::REOPENS, within: nacre_xhci::REOPEN_NS, spare: 0 },
];
/// How long after a save the shell's calls to a `usbput` that is not there are
/// answered: longer than it goes on asking for one (`shell/stick.rs`).
#[cfg(feature = "stick-save")]
const HEAR_NS: u64 = 120_000_000_000;

/// A `usbread` that runs, or a `usbput`.
pub(super) struct Saver {
    name: &'static str,
    domain: u64,
    budget: u64,
    /// When it last said it was alive.
    heard: u64,
    /// When it is ended, whatever it says.
    until: u64,
}

impl Saver {
    pub(super) fn name(&self) -> &'static str {
        self.name
    }

    /// Takes what came on the drivers' notification of life: whether it has
    /// now been silent too long, which is said.
    pub(super) fn silent(&mut self, bits: u64) -> bool {
        if bits & BIT_ALIVE != 0 {
            self.heard = clock();
        }
        let silent = clock().saturating_sub(self.heard) > SILENT_NS || clock() > self.until;
        if silent {
            println!("root: usb: {} did not finish in time", self.name);
        }
        silent
    }

    pub(super) fn domain(&self) -> u64 {
        self.domain
    }

    pub(super) fn ended(&self) -> bool {
        domain_info(self.domain).map_or(true, |i| i.state == abi::domain::state::ENDED)
    }

    /// Ends it, after its driver.
    pub(super) fn stop(self) -> Result<(), &'static str> {
        let _ = domain_end(self.domain);
        destroy(self.budget).map_err(|_| "could not destroy the budget of the stick's reader")?;
        for slot in [self.domain, self.budget] {
            delete(slot).map_err(|_| "could not delete")?;
        }
        Ok(())
    }
}

/// Keeps `reader` beside `running` and has `note` told when it ends. One whose
/// end would not be told does not run on: `false`.
fn watched(running: &mut Running, reader: Saver, note: u64, bit: u64) -> Result<bool, &'static str> {
    if domain_notify(reader.domain, note, bit).is_err() {
        println!("root: usb: could not ask to be told of {}'s end", reader.name);
        reader.stop()?;
        return Ok(false);
    }
    running.saver = Some(reader);
    Ok(true)
}

/// The stick endpoint, for the whole boot.
pub(super) struct Reports {
    answer: u64,
    /// The save there is.
    #[cfg(feature = "stick-save")]
    pub switch: nacre_supervise::usbstick::Switch,
    /// How often each port listed a stick.
    #[cfg(feature = "stick-save")]
    pub listings: nacre_supervise::usbstick::Listings,
    /// Until when the save endpoint is looked at while no `usbput` runs.
    #[cfg(feature = "stick-save")]
    hear: u64,
}

impl Reports {
    pub(super) fn new(boot: &Boot) -> Result<Option<Reports>, &'static str> {
        if boot.image("usbread").is_empty() {
            return Ok(None);
        }
        let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
        Ok(Some(Reports {
            answer,
            #[cfg(feature = "stick-save")]
            switch: Default::default(),
            #[cfg(feature = "stick-save")]
            listings: Default::default(),
            #[cfg(feature = "stick-save")]
            hear: 0,
        }))
    }

    /// Whether a stick on any port but the keyboard's is served, one at a time
    /// (3.6), rather than the one on the port the tests name.
    pub(super) fn any_port(&self) -> bool {
        true
    }

    /// Starts a `usbread` on `running`'s disk and tells `note` when it ends,
    /// and if it cannot read the volume. `false`: it did not start.
    pub(super) fn join(
        &mut self,
        boot: &Boot,
        running: &mut Running,
        alive: u64,
        note: u64,
        bit: u64,
    ) -> Result<bool, &'static str> {
        #[cfg(feature = "stick-save")]
        if running.writes {
            return self.join_writer(boot, running, alive, note, bit);
        }
        let disk = running.take_writer();
        let gives: &[Give] = &[
            give(disk, 0, SEND | GRANT, 0),
            give(SUPERVISOR_STICK, 1, RECEIVE, 0),
            give(alive, 2, SIGNAL, BIT_ALIVE),
            give(note, 3, SIGNAL, BIT_UNREADABLE),
            #[cfg(feature = "stick-save")]
            give(note, user::stick::wiring::SWITCH, SIGNAL, user::link::usb::BIT_SWITCH),
            #[cfg(feature = "usb-crash-test")]
            give(note, user::stick::wiring::TEST, SIGNAL, user::link::usb::BIT_TEST),
            #[cfg(feature = "usb-crash-test")]
            give(note, user::stick::wiring::TEST_CONTROLLER, SIGNAL, user::link::usb::BIT_TEST_XHCI),
        ];
        let argument = u64::from(running.place);
        // In seconds, above the port. Between two drivers nothing is listed.
        #[cfg(feature = "stick-save")]
        let argument = {
            let now = clock();
            let closed = OFTEN.map(|often| self.listings.no_saves_before(running.place, often, now));
            argument | closed[0].max(closed[1]).div_ceil(1_000_000_000) << 32
        };
        let started = start_on_kept(boot, "usbread", argument, gives, PAGES, DEEP_STACK_PAGES, &mut |_| {});
        // `usbread` has the only one now.
        delete(disk).map_err(|_| "could not delete")?;
        let Some((domain, budget)) = started else {
            return Ok(false);
        };
        watched(running, Saver { name: "usbread", domain, budget, heard: clock(), until: NEVER }, note, bit)
    }

    /// Starts the `usbput` of the save there is, on a disk that may be written.
    #[cfg(feature = "stick-save")]
    fn join_writer(
        &mut self,
        boot: &Boot,
        running: &mut Running,
        alive: u64,
        note: u64,
        bit: u64,
    ) -> Result<bool, &'static str> {
        let disk = running.take_writer();
        let gives: &[Give] = &[
            give(disk, 0, SEND | GRANT, 0),
            give(SUPERVISOR_SAVE, 1, RECEIVE, 0),
            give(alive, 2, SIGNAL, BIT_ALIVE),
            give(note, user::stick::wiring::SWITCH, SIGNAL, user::link::usb::BIT_SWITCH),
            #[cfg(feature = "usb-crash-test")]
            give(note, user::stick::wiring::TEST, SIGNAL, user::link::usb::BIT_TEST),
            #[cfg(feature = "usb-crash-test")]
            give(note, user::stick::wiring::TEST_CONTROLLER, SIGNAL, user::link::usb::BIT_TEST_XHCI),
        ];
        let started = start_on_kept(boot, "usbput", 0, gives, PUT_PAGES, DEEP_STACK_PAGES, &mut |_| {});
        // `usbput` has the only one now.
        delete(disk).map_err(|_| "could not delete")?;
        let Some((domain, budget)) = started else {
            return Ok(false);
        };
        let until = clock().saturating_add(PUT_NS);
        watched(running, Saver { name: "usbput", domain, budget, heard: clock(), until }, note, bit)
    }

    /// The clients of the next driver.
    #[cfg(feature = "stick-save")]
    pub(super) fn clients(&self) -> Clients {
        if self.switch.only().is_some() { Clients::Saver } else { CLIENTS }
    }

    /// The reply object, which also answers the network's supervisor.
    pub(super) fn answer(&self) -> u64 {
        self.answer
    }

    /// Answers the calls that are waiting, while no `usbread` runs: every one,
    /// so that a call that was queued for one that ended ends too.
    pub(super) fn refuse(&mut self) {
        self.refuse_on(SUPERVISOR_STICK);
    }

    /// The shell may call for a `usbput` from now on, whether one comes or not.
    #[cfg(feature = "stick-save")]
    pub(super) fn hear(&mut self) {
        self.hear = clock().saturating_add(HEAR_NS);
    }

    /// The same for the save endpoint, while no `usbput` runs. When to look
    /// again.
    #[cfg(feature = "stick-save")]
    pub(super) fn refuse_saves(&mut self) -> u64 {
        if self.switch.switching() {
            self.hear();
        }
        if clock() >= self.hear {
            return NEVER;
        }
        self.refuse_on(SUPERVISOR_SAVE);
        clock().saturating_add(LOOK_NS)
    }

    fn refuse_on(&mut self, endpoint: u64) {
        for _ in 0..LOOKS {
            // One capability is taken, the shell's buffer, or an `OPEN` would
            // be refused at the sender.
            let Ok(got) = receive(endpoint, self.answer, 1, clock()) else {
                break;
            };
            if got.message.slots[0] != NO_SLOT {
                let _ = delete(u64::from(got.message.slots[0]));
            }
            if got.message.called() {
                let status = Status::NoStick;
                // The shell asks again. No program has a grant during a save.
                #[cfg(feature = "stick-save")]
                let status = if got.badge == 0 && self.switch.switching() { Status::Switching } else { status };
                // A caller that has ended is not there to hear it.
                let _ = reply(self.answer, &Message::new(status as u32, [0; 4]));
            }
        }
    }

    /// When the root task has to look again. `reader`: whether one runs.
    pub(super) fn wake(&self, reader: bool) -> u64 {
        if reader { NEVER } else { clock().saturating_add(LOOK_NS) }
    }

    pub(super) fn tick(&mut self, _xhci: u64, _driver: Option<u64>, _reader: Option<u64>) {}
}
