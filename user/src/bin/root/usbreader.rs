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
//! In a kernel without the program, the USB test kernels, there is none of
//! this: [`Reports::new`] makes nothing.

use nacre_stick::Status;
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
/// The badge that client's session carries: it reads.
pub(super) const BADGE: u64 = nacre_blk::CLIENT_BADGE;
/// The longest `usbread` may be at one request.
const SILENT_NS: u64 = 150_000_000_000;
/// Its bit on the drivers' notification of life (`usbdisk` has bit 1).
const BIT_ALIVE: u64 = 2;
/// `usbread`'s budget: its image, stack, buffers and the FAT code's lists.
const PAGES: usize = 1024;
/// A call is answered this soon when there is no `usbread`, and most calls at
/// one look.
const LOOK_NS: u64 = 500_000_000;
const LOOKS: usize = 8;

/// A `usbread` that runs.
pub(super) struct Saver {
    domain: u64,
    budget: u64,
    /// When it last said it was alive.
    heard: u64,
}

impl Saver {
    pub(super) fn name(&self) -> &'static str {
        "usbread"
    }

    /// Takes what came on the drivers' notification of life: whether it has
    /// now been silent too long, which is said.
    pub(super) fn silent(&mut self, bits: u64) -> bool {
        if bits & BIT_ALIVE != 0 {
            self.heard = clock();
        }
        let silent = clock().saturating_sub(self.heard) > SILENT_NS;
        if silent {
            println!("root: usb: usbread did not finish in time");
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
        destroy(self.budget).map_err(|_| "could not destroy usbread's budget")?;
        for slot in [self.domain, self.budget] {
            delete(slot).map_err(|_| "could not delete")?;
        }
        Ok(())
    }
}

/// The stick endpoint, for the whole boot.
pub(super) struct Reports {
    answer: u64,
}

impl Reports {
    pub(super) fn new(boot: &Boot) -> Result<Option<Reports>, &'static str> {
        if boot.image("usbread").is_empty() {
            return Ok(None);
        }
        let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
        Ok(Some(Reports { answer }))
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
        let disk = running.take_writer();
        let gives: &[Give] = &[
            give(disk, 0, SEND | GRANT, 0),
            give(SUPERVISOR_STICK, 1, RECEIVE, 0),
            give(alive, 2, SIGNAL, BIT_ALIVE),
            give(note, 3, SIGNAL, BIT_UNREADABLE),
            #[cfg(feature = "usb-crash-test")]
            give(note, user::stick::wiring::TEST, SIGNAL, user::link::usb::BIT_TEST),
            #[cfg(feature = "usb-crash-test")]
            give(note, user::stick::wiring::TEST_CONTROLLER, SIGNAL, user::link::usb::BIT_TEST_XHCI),
        ];
        let started = start_on_kept(boot, "usbread", u64::from(running.place), gives, PAGES, DEEP_STACK_PAGES, &mut |_| {});
        // `usbread` has the only one now.
        delete(disk).map_err(|_| "could not delete")?;
        let Some((domain, budget)) = started else {
            return Ok(false);
        };
        let reader = Saver { domain, budget, heard: clock() };
        if domain_notify(domain, note, bit).is_err() {
            reader.stop()?;
            println!("root: usb: could not ask to be told of usbread's end");
            return Ok(false);
        }
        running.saver = Some(reader);
        Ok(true)
    }

    /// The reply object, which also answers the network's supervisor.
    pub(super) fn answer(&self) -> u64 {
        self.answer
    }

    /// Answers the calls that are waiting, while no `usbread` runs: every one,
    /// so that a call that was queued for one that ended ends too.
    pub(super) fn refuse(&mut self) {
        for _ in 0..LOOKS {
            // One capability is taken, the shell's buffer, or an `OPEN` would
            // be refused at the sender.
            let Ok(got) = receive(SUPERVISOR_STICK, self.answer, 1, clock()) else {
                break;
            };
            if got.message.slots[0] != NO_SLOT {
                let _ = delete(u64::from(got.message.slots[0]));
            }
            if got.message.called() {
                // A caller that has ended is not there to hear it.
                let _ = reply(self.answer, &Message::new(Status::NoStick as u32, [0; 4]));
            }
        }
    }

    /// When the root task has to look again. `reader`: whether one runs.
    pub(super) fn wake(&self, reader: bool) -> u64 {
        if reader { NEVER } else { clock().saturating_add(LOOK_NS) }
    }

    pub(super) fn tick(&mut self, _xhci: u64, _driver: Option<u64>, _reader: Option<u64>) {}
}
