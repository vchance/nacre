//! The reader beside the stick's driver in the kernel `full`
//! (`docs/design-one-kernel.md` 3.1 and 8): one `usbread` for each `usbdisk`
//! that serves, with a badge that reads. Both end together, so a stick that is
//! put in has a new pair, and a new endpoint under `usbread`'s block session.
//!
//! The stick endpoint is one for the whole boot, so that the shell keeps its
//! capability from one stick to the next, and the USB supervisor alone receives
//! on it (`docs/plan-more-programs.md` 5.2): it says which sticks are there, gives
//! the way to the one that is served, and ejects. **Each `usbread` has an
//! endpoint of its own**, which ends with it, and so does the file service of a
//! Pearl stick: the shell is given a capability to it for the asking.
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
use user::link::usb::{SUPERVISOR_STICK, BIT_PEARL, BIT_UNREADABLE, PORT_ASK, PORT_END, PORT_RECORD};
use user::rights::{ALL, GRANT, READ, RECEIVE, SEND, SIGNAL, WRITE};
use user::spawn::{Give, DEEP_STACK_PAGES};
use user::{
    allocate, call, clock, create_endpoint, create_reply, delete, derive, destroy, domain_end, domain_info,
    domain_notify, println, receive, reply, Message, BUDGET, NEVER, NO_SLOT,
};

use super::disk::{Clients, Running};
use super::{Boot, Served};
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

/// The stick file services this boot has started (instances are counted from 1).
static STICK_SERVICES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// `usbread`'s budget: its image, stack, buffers and the FAT code's lists.
const PAGES: usize = 1024;
/// The file service of a stick's Pearl partition, in `usbread`'s place: a heap of 4 MiB (`STICK_HEAP_BYTES` in
/// `files.rs`), its sessions' buffers, its disk session's, its image and its stack.
const STICK_PAGES: usize = 2048;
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
/// How long the next question of the shell's list is waited for after an answer that was not the last: it asks at once.
const LIST_FOLLOW_NS: u64 = 60_000_000;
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

use nacre_stick::pearl::{after_busy, AfterBusy, QUIESCE_ROUND_NS};

/// Where an eject of the served stick stands.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Eject {
    Idle,
    /// Asked: the supervisor makes it, a pass after a pass. `started`: when the first pass began (0: not yet); `again`: this is the release of a
    /// stick that lost changes.
    Asked { started: u64, again: bool },
    /// Made: the answer the shell is given at its next ask.
    Done(Status, u64),
}

/// A `usbread` that runs, or a `usbput`.
pub(super) struct Saver {
    name: &'static str,
    domain: u64,
    budget: u64,
    /// When it last said it was alive.
    heard: u64,
    /// When it is ended, whatever it says.
    until: u64,
    /// For a `usbread`: the capability to call its endpoint, from which what the shell is given comes. `NO_SLOT`: none.
    calls: u64,
    /// The `usbread` has said that its stick is not a Pearl one, and answers for itself from now on.
    classified: bool,
}

impl Saver {
    pub(super) fn name(&self) -> &'static str {
        self.name
    }

    /// What the shell may be given a way to, once it is known what it reads.
    pub(super) fn calls(&self) -> Option<u64> {
        (self.classified && self.calls != u64::from(NO_SLOT)).then_some(self.calls)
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
        if self.calls != u64::from(NO_SLOT) {
            // With it go the shell's copy and what the shell made for programs: the endpoint ends with its reader.
            let _ = user::revoke(self.calls);
            delete(self.calls).map_err(|_| "could not delete")?;
        }
        Ok(())
    }
}

/// Keeps `reader` beside `running` and has `note` told when it ends. One whose
/// end would not be told does not run on: `false`.
#[inline(never)]
fn watched(running: &mut Running, reader: Saver, note: u64, bit: u64) -> Result<bool, &'static str> {
    if domain_notify(reader.domain, note, bit).is_err() {
        println!("root: usb: could not ask to be told of {}'s end", reader.name);
        reader.stop()?;
        return Ok(false);
    }
    running.saver = Some(reader);
    Ok(true)
}

/// Notes why a Pearl partition is not served, for the shell to be told: `false`.
#[inline(never)]
fn refused(running: &mut Running, why: Status) -> bool {
    running.refused = Some(why);
    false
}

/// The page `usbread` writes a Pearl partition's place in, read once: the words, and the page is given up.
#[inline(never)]
fn take_page(page: u64) -> Option<[u64; nacre_stick::pearl::WORDS]> {
    if page == u64::from(NO_SLOT) {
        return None;
    }
    let at = super::super::spots::PEARL_REPORT_AT.at(4096);
    let mapped = user::map(page, at).is_ok();
    let mut words = [0u64; nacre_stick::pearl::WORDS];
    if mapped {
        for (n, word) in words.iter_mut().enumerate() {
            // SAFETY: the page is 4,096 bytes, just mapped at `at`; `n` is below `WORDS`.
            *word = unsafe { (at.get() as *const u64).add(n).read_volatile() };
        }
    }
    // The mapping goes with the capability.
    let _ = delete(page);
    mapped.then_some(words)
}

/// The stick endpoint, for the whole boot.
pub(super) struct Reports {
    answer: u64,
    /// The shell's eject of the served Pearl stick, round by round (`docs/design-pearl-sticks.md` 7.1, (b)).
    eject: Eject,
    /// A first eject said that changes were lost and did not end the stick: the next ends it all the same.
    eject_lost: bool,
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
            eject: Eject::Idle,
            eject_lost: false,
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
    #[inline(never)]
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
        // A Pearl partition has a file service take this reader's place: it opens the next session on the
        // driver under a badge of its own (pinned to the partition's range), and is given the range that the root task makes. Kept beside the page
        // that says where the partition is.
        // Without a page this stick is not served now, as if `usbread` had not started: the caller ends its driver and tries again
        // later, and the other sticks and the rest of USB go on. (An error here would end the supervisor of every stick.) The
        // capability of the disk is deleted first: the driver's end unbinds, and `Xhci::ring` needs a free place for its doorbell.
        let Ok(page) = allocate(1) else {
            let _ = delete(disk);
            println!(
                "root: usb: port {}: no memory page for the report of a Pearl partition: this stick is not served now",
                user::link::usb::At(running.place)
            );
            return Ok(false);
        };
        running.place_page = page;
        // This reader's own endpoint: `usbread` receives on it, and the shell is given a capability to call it for the asking.
        let endpoint = create_endpoint(BUDGET).ok();
        let calls = endpoint.and_then(|made| derive(made, SEND | GRANT, 0).ok());
        let (Some(endpoint), Some(calls)) = (endpoint, calls) else {
            for held in [Some(disk), endpoint].into_iter().flatten() {
                let _ = delete(held);
            }
            println!("root: usb: port {}: no endpoint for the stick's reader: this stick is not served now", user::link::usb::At(running.place));
            return Ok(false);
        };
        let gives: &[Give] = &[
            give(disk, 0, SEND | GRANT, 0),
            give(endpoint, 1, RECEIVE, 0),
            give(alive, 2, SIGNAL, BIT_ALIVE),
            give(note, 3, SIGNAL, BIT_UNREADABLE),
            give(note, user::stick::wiring::PEARL, SIGNAL, BIT_PEARL),
            give(page, user::stick::wiring::REPORT, READ | WRITE, 0),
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
        // `usbread` has the only one now, and nothing but it receives on its endpoint.
        delete(disk).map_err(|_| "could not delete")?;
        delete(endpoint).map_err(|_| "could not delete")?;
        let Some((domain, budget)) = started else {
            delete(calls).map_err(|_| "could not delete")?;
            return Ok(false);
        };
        watched(running, Saver { name: "usbread", domain, budget, heard: clock(), until: clock().saturating_add(SILENT_NS), calls, classified: false }, note, bit)
    }

    /// `usbread` said that the stick holds one Pearl partition, and where (`nacre_stick::pearl`). The page is
    /// copied once and the copy is checked against what is known of the disk; `usbread` is ended, which is a
    /// planned end and counts against nobody; the driver is asked for a read-only range of exactly that
    /// partition; and a file service is started in `usbread`'s place, on nothing but that range. `false`: it
    /// is not served, and the stick makes way for another. `true` is also the answer of "not Pearl": `usbread` goes on.
    #[inline(never)]
    pub(super) fn pearl(&mut self, boot: &Boot, running: &mut Running, alive: u64, note: u64, bit: u64) -> Result<bool, &'static str> {
        let served = self.pearl_served(boot, running, alive, note, bit)?;
        if !served {
            // `usbread` is ended too, so that the shell is answered, and told why, and not left to wait for it.
            if let Some(reader) = running.saver.take() {
                reader.stop()?;
            }
            running.refused.get_or_insert(Status::PearlNoService);
        }
        Ok(served)
    }

    #[inline(never)]
    fn pearl_served(&mut self, boot: &Boot, running: &mut Running, alive: u64, note: u64, bit: u64) -> Result<bool, &'static str> {
        use nacre_stick::pearl::Report;
        let none = u64::from(NO_SLOT);
        let Some(words) = take_page(running.place_page) else {
            println!("root: usb: a Pearl partition was said, and its page could not be read");
            running.place_page = none;
            return Ok(refused(running, Status::PearlBad));
        };
        running.place_page = none;
        if words[0] == nacre_stick::pearl::NOT_PEARL {
            // From now on the shell may be given the way to this reader.
            if let Some(reader) = &mut running.saver {
                (reader.classified, reader.until) = (true, NEVER);
            }
            // A FAT stick (or one that is refused by `usbread` itself): what only a Pearl partition needs is given up, so that
            // an ordinary stick holds no more places than before once it is classified. While `usbread` starts and reads the peak is as
            // before this step (they are made with the driver: its clients endpoint is deleted when it has started, and only it derives badges).
            for held in [core::mem::replace(&mut running.handover, none), running.take_ranger()] {
                if held != none {
                    delete(held).map_err(|_| "could not delete")?;
                }
            }
            return Ok(true);
        }
        let checked = Report::from_words(&words).and_then(|report| report.check().map(|()| report));
        let Ok(report) = checked else {
            println!("root: usb: port {}: the Pearl partition's place is refused: {:?}", running.place, checked.err());
            return Ok(refused(running, Status::PearlBad));
        };
        // The disk's own size, as the driver said it, is what the partition has to lie in.
        if report.total != running.blocks || report.logical != running.block_size {
            println!("root: usb: port {}: the Pearl partition's report does not fit the disk", running.place);
            return Ok(refused(running, Status::PearlBad));
        }
        if running.handover == none || running.saver.as_ref().is_none_or(|s| s.name() != "usbread") {
            println!("root: usb: port {}: nothing to serve a Pearl partition with", running.place);
            return Ok(refused(running, Status::PearlNoService));
        }
        let ranger = running.take_ranger();
        if ranger == none {
            println!("root: usb: port {}: no way to ask the driver for a range", running.place);
            return Ok(refused(running, Status::PearlNoService));
        }
        // In the build of the Pearl stick's writes the range may write, and the pin with it, when the report passes the stricter check; what does not
        // is served read only, with the reason said (docs/design-pearl-sticks.md 7.1, (a) 3).
        #[cfg(feature = "pearl-writes")]
        let mut writes = match report.check_writable() {
            Ok(()) => true,
            Err(why) => {
                println!("root: usb: port {}: the Pearl partition is served read only: {why:?}", running.place);
                false
            }
        };
        #[cfg(not(feature = "pearl-writes"))]
        let writes = false;
        // The range first, while `usbread` still is; a refusal ends it, and the shell is told why.
        let ask_range = |write: bool| {
            let ask = Message::new(nacre_blk::op::RANGE, [report.start, report.blocks, u64::from(write), 0]);
            call(ranger, &ask, 1, clock().saturating_add(nacre_blk::DRIVER_CALL_WAIT_NS))
        };
        #[allow(unused_mut)]
        let mut answer = ask_range(writes);
        #[cfg(feature = "pearl-writes")]
        if writes && !matches!(&answer, Ok(a) if a.label == nacre_blk::answer::OK && a.slots[0] != NO_SLOT) {
            // A stick that takes no writes (write protected): the driver gave no writable range. Served read only.
            println!("root: usb: port {}: the driver gave no writable range: the Pearl partition is served read only", running.place);
            writes = false;
            answer = ask_range(false);
        }
        let range = match answer {
            Ok(a) if a.label == nacre_blk::answer::OK && a.slots[0] != NO_SLOT => u64::from(a.slots[0]),
            _ => {
                println!("root: usb: port {}: the driver gave no range for the Pearl partition", running.place);
                delete(ranger).map_err(|_| "could not delete")?;
                return Ok(refused(running, Status::PearlBad));
            }
        };
        // The driver binds the badge of the file service's session to this range alone before it opens: a session
        // of that badge with no pin is refused, and none gets past the pin (`nacre_blk::op::PIN`).
        let pin = Message::new(nacre_blk::op::PIN, [nacre_blk::PINNED_BADGE, report.start, report.blocks, u64::from(writes)]);
        let pinned = matches!(call(ranger, &pin, 0, clock().saturating_add(nacre_blk::DRIVER_CALL_WAIT_NS)), Ok(a) if a.label == nacre_blk::answer::OK);
        delete(ranger).map_err(|_| "could not delete")?;
        if !pinned {
            println!("root: usb: port {}: the driver would not bind the Pearl partition's session to its range", running.place);
            let _ = delete(range);
            return Ok(refused(running, Status::PearlNoService));
        }
        // The planned end of `usbread`.
        if let Some(reader) = running.saver.take() {
            reader.stop()?;
        }
        (self.eject, self.eject_lost) = (Eject::Idle, false);
        let started = self.start_service(boot, running, range, alive);
        delete(range).map_err(|_| "could not delete")?;
        let Some((domain, budget, grants)) = started else {
            return Ok(refused(running, Status::PearlNoService));
        };
        let service = Saver { name: "files", domain, budget, heard: clock(), until: NEVER, calls: u64::from(NO_SLOT), classified: false };
        if !watched(running, service, note, bit)? {
            let _ = user::revoke(grants);
            delete(grants).map_err(|_| "could not delete")?;
            return Ok(refused(running, Status::PearlNoService));
        }
        running.pearl = Some(grants);
        println!("root: usb: port {}: a Pearl partition, blocks {} to {}, {}, has a file service", running.place, report.start, report.start + report.blocks, if writes { "writable" } else { "read only" });
        Ok(true)
    }

    /// The file service of a stick's Pearl partition, with the driver's pinned capability and the range, and
    /// nothing else of the stick. The capability the shell's grants come from is made with it.
    #[inline(never)]
    fn start_service(&mut self, boot: &Boot, running: &mut Running, range: u64, alive: u64) -> Option<(u64, u64, u64)> {
        use user::files::wiring;
        // Each stick's service is its own instance in this boot: the numbers of the grants a service makes are made from it, and a service
        // that starts after a replug must not make the number that an older program may still hold (`docs/design-pearl-sticks.md`, PS2c part 3).
        let instance = STICK_SERVICES.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
        if instance > nacre_supervise::FILES_MAX_INSTANCE {
            println!("root: usb: this boot has started as many stick file services as it can number");
            return None;
        }
        running.pearl_instance = instance;
        let endpoint = create_endpoint(BUDGET).ok()?;
        let node = derive(endpoint, ALL, 0).ok();
        let grants = derive(endpoint, SEND | GRANT, 0).ok();
        let (Some(node), Some(grants)) = (node, grants) else {
            println!("root: usb: no capability for the stick's file service");
            for held in [Some(endpoint), node, grants].into_iter().flatten() {
                let _ = delete(held);
            }
            return None;
        };
        let gives = [
            give(node, wiring::SERVICE, ALL, 0),
            give(running.handover, 2, SEND | GRANT, 0),
            give(range, 3, READ, 0),
            give(alive, wiring::ALIVE, SIGNAL, BIT_ALIVE),
        ];
        let argument = wiring::argument(wiring::ROLE_DISK_STICK, instance);
        let started = start_on_kept(boot, "files", argument, &gives, STICK_PAGES, DEEP_STACK_PAGES, &mut |_| {});
        // Nothing but the service keeps a capability that receives on its endpoint.
        for held in [endpoint, node, running.handover] {
            let _ = delete(held);
        }
        running.handover = u64::from(NO_SLOT);
        match started {
            Some((domain, budget)) => Some((domain, budget, grants)),
            None => {
                println!("root: usb: the stick's file service did not start");
                let _ = delete(grants);
                None
            }
        }
    }

    /// One round of the shell's `EJECT`. `serving`: a Pearl stick is served now. `None`: there is nothing to say of it (the stick is gone, and
    /// the shell is told so as to any other call).
    fn eject_round(&mut self, serving: bool, repeat: bool) -> Option<(Status, u64)> {
        // A first ask of a command drops an answer that nobody fetched: it was of another eject.
        if !repeat && matches!(self.eject, Eject::Done(..)) {
            self.eject = Eject::Idle;
        }
        match self.eject {
            Eject::Done(status, words) => {
                self.eject = Eject::Idle;
                Some((status, words))
            }
            Eject::Asked { .. } if serving => Some((Status::Working, 0)),
            Eject::Idle if serving => {
                self.eject = Eject::Asked { started: 0, again: false };
                Some((Status::Working, 0))
            }
            _ => {
                self.eject = Eject::Idle;
                None
            }
        }
    }

    /// Answers an `EJECT` that is waiting. If the caller is not there to take the answer (it gave up waiting), a finished eject's answer stays for the
    /// ask that comes next.
    fn answer_eject(&mut self, serving: bool, repeat: bool) {
        let before = self.eject;
        let (status, words) = self.eject_round(serving, repeat).unwrap_or((Status::NoStick, 0));
        if reply(self.answer, &Message::new(status as u32, [words, 0, 0, 0])).is_err() && matches!(before, Eject::Done(..)) && repeat {
            self.eject = before;
        }
    }

    /// The supervisor's half of an eject that was asked for: the file service is made to make its stick safe. `true`: the stick is now to be
    /// ended (the driver first, then the port turned off), and the shell is told at its next ask that it can be removed.
    #[inline(never)]
    pub(super) fn eject(&mut self, running: &mut Running) -> bool {
        let Eject::Asked { mut started, mut again } = self.eject else {
            return false;
        };
        let place = running.place;
        let Some(grants) = running.pearl else {
            self.eject = Eject::Idle;
            return false;
        };
        let first = started == 0;
        if first {
            started = clock();
            again = core::mem::take(&mut self.eject_lost);
        }
        let generation = if again { 0 } else { nacre_files::attach::first_generation(running.pearl_instance) };
        let mut found = quiesce(grants, generation);
        if matches!(found, Quiesce::Busy) {
            match after_busy(started, clock(), first) {
                AfterBusy::Again { say } => {
                    if say {
                        println!("root: usb: port {place}: the stick's file service is still making its changes durable; the supervisor goes on meanwhile");
                    }
                    // The service is in a checkpoint: the supervisor goes on with the rest and asks again at its next pass.
                    self.eject = Eject::Asked { started, again };
                    return false;
                }
                AfterBusy::GiveUp => found = Quiesce::Failed,
            }
        }
        let (status, lost, end) = match found {
            Quiesce::Busy => unreachable!(),
            Quiesce::Safe(how) => {
                println!("root: usb: port {place}: the stick's file service is made safe: {how}");
                (Status::Ejected, u64::from(again), true)
            }
            // A second eject releases it, with the loss said.
            Quiesce::Lost if again => {
                println!("root: usb: port {place}: the stick's file service still says changes were lost: released all the same");
                (Status::Ejected, 1, true)
            }
            Quiesce::Lost => {
                println!("root: usb: port {place}: changes to the stick were lost: it is not safe; an eject again ends it all the same");
                self.eject_lost = true;
                (Status::EjectLost, 0, false)
            }
            Quiesce::Failed => {
                println!("root: usb: port {place}: the stick's file service could not be made safe; the stick is still served");
                self.eject_lost = again;
                (Status::NotEjected, 0, false)
            }
        };
        self.eject = Eject::Done(status, lost);
        end
    }

    /// Starts the `usbput` of the save there is, on a disk that may be written.
    #[cfg(feature = "stick-save")]
    #[inline(never)]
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
        watched(running, Saver { name: "usbput", domain, budget, heard: clock(), until, calls: u64::from(NO_SLOT), classified: false }, note, bit)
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
        for _ in 0..LOOKS {
            // One capability is taken, the shell's buffer, or a `BEGIN` would
            // be refused at the sender.
            let Ok(got) = receive(SUPERVISOR_SAVE, self.answer, 1, clock()) else {
                break;
            };
            if got.message.slots[0] != NO_SLOT {
                let _ = delete(u64::from(got.message.slots[0]));
            }
            if got.message.called() {
                let status = self.none(got.badge == 0);
                // A caller that has ended is not there to hear it.
                let _ = reply(self.answer, &Message::new(status as u32, [0; 4]));
            }
        }
        clock().saturating_add(LOOK_NS)
    }

    /// Answers the calls on the stick endpoint (`nacre_stick`): which sticks are there, from `sticks` (`nacre_stick::list`), the way to the one
    /// that is served, and an eject. They are the shell's, with badge 0. It asks nothing of any device; at most [`LOOKS`] calls a time. While
    /// the reader has not said what it holds (`Served::Later`) the list is answered and everything else is told to ask again.
    #[inline(never)]
    pub(super) fn answer_stick(&mut self, served: Served, sticks: &[nacre_stick::list::Listed], more: bool, records: &[[u64; 4]]) {
        use nacre_stick::{list, op};
        // The first call is taken if it is there; after an answer of the list that is not the last the next is waited for a moment, for the shell
        // asks at once, and a pass that found it gone would answer it only a pass later.
        let mut next = clock();
        for _ in 0..LOOKS {
            let Ok(got) = receive(SUPERVISOR_STICK, self.answer, 1, next) else {
                break;
            };
            next = clock();
            if got.message.slots[0] != NO_SLOT {
                let _ = delete(u64::from(got.message.slots[0]));
            }
            if !got.message.called() {
                continue;
            }
            let shell = got.badge == 0;
            match got.message.label {
                list::WHICH if shell => {
                    let asked = usize::try_from(got.message.words[0]).ok();
                    let answer = match asked.and_then(|at| sticks.get(at).map(|one| (at, one))) {
                        Some((at, one)) => {
                            if at + 1 < sticks.len().min(list::MOST) {
                                next = clock().saturating_add(LIST_FOLLOW_NS);
                            }
                            Message::new(list::OK, list::encode(sticks.len().min(list::MOST), at, one, more))
                        }
                        None => Message::new(list::NONE, [0; 4]),
                    };
                    // A caller that has ended is not there to hear it.
                    let _ = reply(self.answer, &answer);
                }
                // The shell's `usb`: a record of the list that is kept, by its number. Nothing is changed.
                PORT_ASK if shell => {
                    let record = usize::try_from(got.message.words[0]).ok().and_then(|at| records.get(at));
                    let answer = match record {
                        Some(&words) => {
                            next = clock().saturating_add(LIST_FOLLOW_NS);
                            Message::new(PORT_RECORD, words)
                        }
                        None => Message::new(PORT_END, [0; 4]),
                    };
                    let _ = reply(self.answer, &answer);
                }
                _ if matches!(served, Served::Later) => {
                    let _ = reply(self.answer, &Message::new(Status::Later as u32, [0; 4]));
                }
                op::EJECT if shell => self.answer_eject(matches!(served, Served::Pearl(_)), got.message.words[0] != 0),
                // The one stick that is served is number 0.
                op::TAKE if shell && got.message.words[0] == 0 => self.answer_take(served),
                _ => {
                    let status = match served {
                        Served::Pearl(_) | Served::Refused(_) => Status::NoSession,
                        _ => self.none(shell),
                    };
                    let _ = reply(self.answer, &Message::new(status as u32, [0; 4]));
                }
            }
        }
    }

    /// What is said where there is no stick to be had: one that is being switched is asked for again. No program has a grant during a save.
    fn none(&self, shell: bool) -> Status {
        #[cfg(feature = "stick-save")]
        if shell && self.switch.switching() {
            return Status::Switching;
        }
        let _ = shell;
        Status::NoStick
    }

    /// The answer to `TAKE`: with a capability to call the reader of the stick, or the grant on a Pearl volume's file service (badged for the
    /// shell, derived from what is revoked with the stick); or why there is neither.
    #[inline(never)]
    fn answer_take(&mut self, served: Served) {
        let (status, made) = match served {
            Served::Reader(calls) => (Status::Ok, derive(calls, SEND | GRANT, 0).ok()),
            Served::Pearl(grants) => (Status::Pearl, derive(grants, SEND | GRANT, super::super::SHELL_GRANT).ok()),
            Served::Refused(why) => (why, None),
            Served::None | Served::Later => (self.none(true), None),
        };
        let status = if made.is_none() && matches!(served, Served::Reader(_) | Served::Pearl(_)) { Status::NoStick } else { status };
        let mut message = Message::new(status as u32, [0; 4]);
        if let Some(slot) = made {
            message = message.with_capabilities(&[slot as u16], true);
        }
        if reply(self.answer, &message).is_err()
            && let Some(slot) = made
        {
            let _ = delete(slot);
        }
    }

    /// When the root task has to look again: the shell asks at any time, whether a reader runs or not.
    pub(super) fn wake(&self, _reader: bool) -> u64 {
        clock().saturating_add(LOOK_NS)
    }

    pub(super) fn tick(&mut self, _xhci: u64, _driver: Option<u64>, _reader: Option<u64>) {}
}

/// What [`quiesce`] found.
enum Quiesce {
    /// Made safe: what the service said, for the console.
    Safe(&'static str),
    /// Changes were lost.
    Lost,
    /// Nothing was made: the service did not answer or refused.
    Failed,
    /// The service did not answer within one round: it is making a checkpoint.
    Busy,
}

/// Asks the stick's file service, on the badge only root may derive, to make its pool durable (`nacre_files::proto::op::QUIESCE`).
fn quiesce(grants: u64, generation: u64) -> Quiesce {
    use nacre_files::proto;
    let Ok(cap) = derive(grants, SEND, proto::REWIRE_BADGE) else { return Quiesce::Failed };
    let asked = Message::new(proto::op::QUIESCE, [generation, 0, 0, 0]);
    let answer = call(cap, &asked, 0, clock().saturating_add(QUIESCE_ROUND_NS));
    let _ = delete(cap);
    match answer {
        Ok(a) if a.label == proto::status::OK => match a.words[0] {
            0 => Quiesce::Safe("durable"),
            1 => Quiesce::Safe("untouched"),
            2 => Quiesce::Safe("takes no writes"),
            _ => Quiesce::Failed,
        },
        Ok(a) if a.label == proto::status::LOST => Quiesce::Lost,
        Err(user::Error::TimedOut) => Quiesce::Busy,
        _ => Quiesce::Failed,
    }
}
