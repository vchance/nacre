//! The report saver beside the stick's driver (`docs/design-usb.md` 7.5 and
//! stage U8), in the write build: one `usbfat` for each `usbdisk`, with the one
//! badge that may write its stick. Both end together, so a stick that is put
//! in has a new pair, and a new endpoint under `usbfat`'s block session.
//!
//! `REPORT` has one endpoint for the whole boot, so that a sender keeps its
//! capability from one stick to the next: the root task badges it with a number
//! of the sender's own (only the test's sender yet, `usbsender.rs`). While no
//! `usbfat` runs the root task answers there itself, that there is no stick.
//!
//! `usbfat` says between requests that it is alive. One that says nothing for
//! [`SILENT_NS`], hung or at a request with no end, is ended.

use nacre_blk::WRITER_BADGE;
use nacre_report::{op, Status, SUPERVISOR_BADGE};
use user::rights::{GRANT, RECEIVE, SEND, SIGNAL};
use user::spawn::{Give, STACK_PAGES};
use user::{
    call, clock, create_endpoint, create_reply, delete, derive, destroy, domain_end, domain_info, domain_notify,
    println, receive, reply, Message, BUDGET, NEVER,
};

use super::disk::{Clients, Running};
use super::{Boot, Served};
use super::super::{give, start_on_kept};

/// What a supervised driver's capabilities are made for.
pub(super) const CLIENTS: Clients = Clients::Saver;
/// The badge `usbfat`'s session carries.
pub(super) const BADGE: u64 = WRITER_BADGE;
/// The longest `usbfat` may be at one request: what a sender is told to wait
/// for an answer.
const SILENT_NS: u64 = 150_000_000_000;
/// Its bit on the drivers' notification (`usbdisk` has bit 1).
const BIT_ALIVE: u64 = 2;
/// `usbfat`'s budget: its image, the report it holds, and the FAT code's lists.
const PAGES: usize = 2048;
/// How long a `usbfat` whose driver is gone is given to answer its sender.
const DRAIN_NS: u64 = 5_000_000_000;
/// A sender is answered this soon when there is no `usbfat`, and most
/// senders at one look.
const LOOK_NS: u64 = 500_000_000;
const LOOKS: usize = 8;

#[cfg(feature = "usb-report-test")]
#[path = "usbsender.rs"]
mod sender;
#[cfg(feature = "usb-report-test")]
pub use sender::{sender, SENDER};

/// A `usbfat` that runs.
pub(super) struct Saver {
    domain: u64,
    budget: u64,
    /// The root task's capability on `REPORT`, not this one's to delete.
    supervisor: u64,
    /// When it last said it was alive, and how long it may stay silent.
    heard: u64,
    limit: u64,
}

impl Saver {
    /// The program's name: in the kernels that have it only, for a script
    /// refuses any other that holds it.
    pub(super) fn name(&self) -> &'static str {
        "usbfat"
    }

    /// Takes what came on the drivers' notification: whether it has now been
    /// silent too long, which is said.
    pub(super) fn silent(&mut self, bits: u64) -> bool {
        if bits & BIT_ALIVE != 0 {
            self.heard = clock();
        }
        let silent = clock().saturating_sub(self.heard) > self.limit;
        if silent {
            println!("root: usb: usbfat did not finish in time");
        }
        silent
    }

    pub(super) fn domain(&self) -> u64 {
        self.domain
    }

    /// The shell has no way to it (`usbreader.rs` has).
    pub(super) fn calls(&self) -> Option<u64> {
        None
    }

    pub(super) fn ended(&self) -> bool {
        domain_info(self.domain).map_or(true, |i| i.state == abi::domain::state::ENDED)
    }

    /// Ends it, after its driver. One that is writing a report finds the disk
    /// gone and says so to its sender first: a `DROP` is queued behind that
    /// call, so that its answer means the other was answered.
    pub(super) fn stop(self) -> Result<(), &'static str> {
        if !self.ended() {
            let drop = Message::new(op::DROP, [0; 4]);
            let _ = call(self.supervisor, &drop, 0, clock().saturating_add(DRAIN_NS));
        }
        let _ = domain_end(self.domain);
        destroy(self.budget).map_err(|_| "could not destroy usbfat's budget")?;
        for slot in [self.domain, self.budget] {
            delete(slot).map_err(|_| "could not delete")?;
        }
        Ok(())
    }
}

/// `REPORT`, for the whole boot.
pub(super) struct Reports {
    endpoint: u64,
    supervisor: u64,
    answer: u64,
    #[cfg(feature = "usb-report-test")]
    harm: sender::Harm,
}

impl Reports {
    pub(super) fn new(boot: &Boot) -> Result<Option<Reports>, &'static str> {
        let endpoint = create_endpoint(BUDGET).map_err(|_| "no report endpoint")?;
        let supervisor = derive(endpoint, SEND | GRANT, SUPERVISOR_BADGE).map_err(|_| "could not badge REPORT")?;
        let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
        #[cfg(not(feature = "usb-report-test"))]
        let _ = boot;
        Ok(Some(Reports {
            endpoint,
            supervisor,
            answer,
            #[cfg(feature = "usb-report-test")]
            harm: sender::Harm::start(boot, endpoint)?,
        }))
    }

    /// The tests' port alone is driven.
    pub(super) fn any_port(&self) -> bool {
        false
    }

    /// Starts a `usbfat` on `running`'s disk and tells `note` when it ends.
    /// `false`: it did not start.
    pub(super) fn join(
        &mut self,
        boot: &Boot,
        running: &mut Running,
        alive: u64,
        note: u64,
        bit: u64,
    ) -> Result<bool, &'static str> {
        let writer = running.take_writer();
        let gives: [Give; 3] = [
            give(writer, 0, SEND | GRANT, 0),
            give(self.endpoint, 1, RECEIVE, 0),
            give(alive, 2, SIGNAL, BIT_ALIVE),
        ];
        let started = start_on_kept(boot, "usbfat", 0, &gives, PAGES, STACK_PAGES, &mut |_| {});
        // `usbfat` has the only one now.
        delete(writer).map_err(|_| "could not delete")?;
        let Some((domain, budget)) = started else {
            return Ok(false);
        };
        #[cfg(not(feature = "usb-report-test"))]
        let limit = SILENT_NS;
        #[cfg(feature = "usb-report-test")]
        let limit = self.harm.limit(SILENT_NS);
        let saver = Saver { domain, budget, supervisor: self.supervisor, heard: clock(), limit };
        if domain_notify(domain, note, bit).is_err() {
            saver.stop()?;
            println!("root: usb: could not ask to be told of usbfat's end");
            return Ok(false);
        }
        running.saver = Some(saver);
        Ok(true)
    }

    /// One call of the root task's own on `REPORT`, ended by `deadline` and
    /// after `most` at the latest.
    #[cfg(feature = "usb-save")]
    pub(super) fn call(&self, label: u32, words: [u64; 4], deadline: u64, most: u64) -> Option<(u32, [u64; 4])> {
        let until = deadline.min(clock().saturating_add(most));
        let answered = call(self.supervisor, &Message::new(label, words), 0, until).ok()?;
        Some((answered.label, answered.words))
    }

    /// The reply object, which also answers the network's supervisor.
    pub(super) fn answer(&self) -> u64 {
        self.answer
    }

    /// No Pearl partition is served in this kernel: `usbread` is not started here.
    pub(super) fn pearl(&mut self, _: &Boot, _: &mut Running, _: u64, _: u64, _: u64) -> Result<bool, &'static str> {
        Ok(false)
    }

    pub(super) fn eject(&mut self, _: &mut Running) -> bool {
        false
    }

    /// Nothing is asked of this program on a stick endpoint (`usbreader.rs`): this kernel has no shell that asks. What is looked at here is
    /// `REPORT`, whose senders are answered while there is no stick.
    pub(super) fn answer_stick(&mut self, served: Served, _: &[nacre_stick::list::Listed], _: bool, _: &[[u64; 4]]) {
        if matches!(served, Served::None) {
            self.refuse();
        }
    }

    /// Answers the senders that are waiting, while no `usbfat` runs.
    fn refuse(&mut self) {
        for _ in 0..LOOKS {
            let Ok(got) = receive(self.endpoint, self.answer, 0, clock()) else {
                break;
            };
            if got.message.called() {
                // A sender that has ended is not there to hear it.
                let _ = reply(self.answer, &Message::new(Status::NoStick as u32, [0; 4]));
            }
        }
    }

    /// When the root task has to look again. `saver`: whether a `usbfat` runs.
    pub(super) fn wake(&self, saver: bool) -> u64 {
        let at = if saver { NEVER } else { clock().saturating_add(LOOK_NS) };
        #[cfg(feature = "usb-report-test")]
        let at = at.min(self.harm.wake());
        at
    }

    /// The test's harm, to the driver or `usbfat` that runs.
    pub(super) fn tick(&mut self, xhci: u64, driver: Option<u64>, saver: Option<u64>) {
        #[cfg(feature = "usb-report-test")]
        self.harm.tick(xhci, driver, saver);
        #[cfg(not(feature = "usb-report-test"))]
        let _ = (xhci, driver, saver);
    }
}
