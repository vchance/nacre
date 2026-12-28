//! The kernel `usb-save` (`docs/design-usb.md` 10.7): the look of `usblook.rs`
//! keeps its lines, and when it is over they are saved, through `usbfat`, as a
//! new file on the one stick that has `NACRE.RPT` in its root. Nothing is
//! written before that, no firmware variable at all, and nothing restarts.
//!
//! The last line says what happened, and after it this program only sleeps, so
//! that it stays on the screen.

use user::mapping::Spot;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use user::link::usb::At as Place;
use nacre_report::{marked, not_saved, send, Identity, Marked, Marks, Same};

use nacre_usb::about::About;
use user::link::usb::{ABOUT, OK};

use super::super::saver;
use super::*;

/// The revision the report says, set by the stick's build.
const REVISION: &str = match option_env!("NACRE_USB_SAVE_REV") {
    Some(revision) => revision,
    None => "unknown",
};
/// The report's name, or the next free one after it.
const NAME: &str = "USBSAVE.TXT";
/// The whole of the saving, and one call to `usbfat` (7.5).
const SAVE_NS: u64 = 200_000_000_000;
const CALL_NS_MOST: u64 = 150_000_000_000;
const TEXT_AT: Spot = Spot::new(0xd900_0000, 16 << 20);
const TEXT_PAGES: usize = 8;
const TEXT: usize = TEXT_PAGES * 4096;

/// Bytes of the text kept; `usize::MAX` while there is nowhere to keep it.
static USED: AtomicUsize = AtomicUsize::new(usize::MAX);

/// The text's memory, which only this program's one thread touches, and never
/// with two of these slices at once.
fn text() -> &'static mut [u8] {
    // SAFETY: `begin` mapped `TEXT` writable bytes there for the program's
    // life; every caller drops the slice before the next is made.
    unsafe { core::slice::from_raw_parts_mut(TEXT_AT.here() as *mut u8, TEXT) }
}

pub(super) fn begin() {
    if allocate(TEXT_PAGES).is_ok_and(|memory| map(memory, TEXT_AT.at()).is_ok()) {
        USED.store(0, Relaxed);
    }
    say!("nacre USB report, revision {REVISION}");
    say!("a look at the USB controllers and their sticks; nothing is written until it is over, and then only");
    say!("these lines, as a new file on the one stick that has NACRE.RPT in its root");
    say!("the kernel's lines are on the screen only: a program cannot read them. Of what a controller's driver");
    say!("says, its details of the controller are here, and the rest (why it gave up, a port) on the screen only");
}

/// Asks a controller's driver for the controller's details and keeps the
/// lines of them, which it has printed itself (10.7).
pub(super) fn details(xhci: &Xhci, registers: usize) {
    let answered = xhci.call3(ABOUT, [0; 3]);
    let about = answered.ok().filter(|a| a.label == OK).and_then(|a| About::from_words(a.words, registers));
    let Some(about) = about else {
        say!("the controller's details: its driver gave none that can be");
        return;
    };
    about.capability_lines(keep);
    about.firmware_line(keep);
    about.interrupt_line(keep);
}

pub(super) fn keep(line: core::fmt::Arguments<'_>) {
    let used = USED.load(Relaxed);
    if used != usize::MAX {
        USED.store(nacre_report::keep(text(), used, line), Relaxed);
    }
}

/// The controller of the marked stick, kept after its look.
#[derive(Clone, Copy)]
struct Kept {
    function: u64,
    memory: u64,
    pages: usize,
    address: u32,
    port: Place,
    /// What the marked stick is known again by.
    identity: Identity,
    /// The look's buffer, mapped at `BUFFER_AT`.
    buffer: u64,
}

/// What the look found for the saving.
#[derive(Default)]
pub(super) struct Saving {
    marks: Marks,
    /// The first marked stick, on the controller being looked at: its port,
    /// what it is known by, and the look's buffer.
    here: Option<(Place, Identity, u64)>,
    kept: Option<Kept>,
}

impl Saving {
    /// A stick has been looked at, and its disk is open.
    pub(super) fn looked(&mut self, port: Place, buffer: u64, disk: &mut Blocks) {
        let found = marked(disk);
        match found {
            Marked::Yes(identity) => {
                say!("port {port}: marked for reports (NACRE.RPT)");
                if self.marks.take(found) {
                    self.here = Some((port, identity, buffer));
                }
                return;
            }
            Marked::BootOnly => say!("port {port}: NACRE.RPT on an EFI system partition alone"),
            Marked::No => say!("port {port}: not marked for reports"),
            Marked::Unread => return self.unread(port),
        }
        self.marks.take(found);
    }

    /// A stick is there whose mark was not read: it may be a marked one.
    pub(super) fn unread(&mut self, port: Place) {
        say!("port {port}: could not be read for the mark (NACRE.RPT)");
        self.marks.take(Marked::Unread);
    }

    /// Whether the controller just looked at is the one to keep.
    pub(super) fn kept(&mut self, function: u64, memory: u64, pages: usize, address: u32) -> bool {
        let Some((port, identity, buffer)) = self.here.take() else {
            return false;
        };
        self.kept = Some(Kept { function, memory, pages, address, port, identity, buffer });
        true
    }

    /// Saves, says what happened as the last line, and sleeps for good.
    pub(super) fn save(self, boot: &Boot, control: u64) -> ! {
        // Nothing here uses these again, and the slots are few.
        for slot in [control, abi::boot::ENTROPY_SLOT as u64, abi::boot::CLOCK_SLOT as u64] {
            let _ = delete(slot);
        }
        match (self.marks.chosen(), self.kept) {
            (Err(why), _) => say!("{}", why.say()),
            (Ok(()), None) => say!("NOT SAVED: the marked stick's controller could not be kept"),
            (Ok(()), Some(kept)) => write(boot, kept),
        }
        loop {
            disk::sleep(3_600_000_000_000);
        }
    }
}

/// Starts the controller's driver again, the stick's and `usbfat`, sends the
/// text, ends them, and says the outcome.
fn write(boot: &Boot, kept: Kept) {
    let port = kept.port;
    let used = USED.load(Relaxed);
    if used == usize::MAX {
        say!("NOT SAVED: there was no memory to keep the report in");
        return;
    }
    // Into the room that was kept for it, and nothing is kept after it: the
    // text is the file now.
    let used = nacre_report::end(text(), used);
    USED.store(usize::MAX, Relaxed);
    println!("usbr: {}", nacre_report::END.trim_end());
    let cut = if nacre_report::left_out(&text()[..used]) {
        "; lines are missing from it, the report was full"
    } else {
        ""
    };
    let deadline = clock().saturating_add(SAVE_NS);
    say!("saving the report to the marked stick on port {port}");
    let at = At(kept.address);
    let running = match start(boot, kept.function, kept.memory, kept.pages) {
        Ok(running) => running,
        Err(what) => {
            say!("NOT SAVED: {what}");
            return;
        }
    };
    let sent = session(boot, &running, &kept, &text()[..used], deadline);
    // The outcome is said after everything else has ended, as the last line.
    finish(kept.function, &at, running);
    match sent {
        Ok(name) => say!(
            "SAVED as {} on the marked stick on port {port} ({used} bytes{cut}). Hold the power button, then take \
             the stick out.",
            name.as_str()
        ),
        Err(Unsaved::Before(what)) => say!("NOT SAVED: {what}. Hold the power button to stop."),
        Err(Unsaved::Exchanged) => say!(
            "NOT SAVED: the stick on port {port} is not the one that was looked at. Hold the power button to stop."
        ),
        Err(Unsaved::Unread) => say!(
            "NOT SAVED: the stick on port {port} could not be read, to see that it is the one that was looked at. \
             Hold the power button to stop."
        ),
        Err(Unsaved::Told(status)) => {
            say!("{}: {}{cut}. Hold the power button to stop.", not_saved(status), status.say());
        }
    }
}

enum Unsaved {
    /// Before anything was sent.
    Before(&'static str),
    /// The stick there now is not the one that was looked at.
    Exchanged,
    /// The stick there now could not be read, to see which it is.
    Unread,
    /// What `usbfat`, or the lack of its answer, says.
    Told(nacre_report::Status),
}

fn session(
    boot: &Boot,
    controller: &Controller,
    kept: &Kept,
    text: &[u8],
    deadline: u64,
) -> Result<nacre_report::Name, Unsaved> {
    let port = kept.port;
    const GONE: Unsaved = Unsaved::Before("the marked stick is not there any more");
    let before = Unsaved::Before;
    settled(controller, deadline).map_err(before)?;
    let mut reports = saver::Reports::new(boot).map_err(before)?.ok_or(before("this kernel writes nothing"))?;
    let mut badge = 0x5341_0000;
    for _ in 0..TRIES {
        badge += 1;
        let record = same_port(&controller.xhci, port).map_err(before)?.ok_or(GONE)?;
        let begun = disk::begin(boot, &controller.xhci, &record, badge, 0, disk::Clients::Checked).map_err(before)?;
        let mut starting = match begun {
            Begun::Starting(starting) => starting,
            Begun::Again => {
                disk::sleep(1_000_000_000);
                continue;
            }
            Begun::Gone => return Err(GONE),
            Begun::Failed => return Err(before("no driver could be started for the stick")),
        };
        let until = deadline.min(clock().saturating_add(START_NS));
        let mut running = loop {
            match starting.poll().map_err(before)? {
                Polled::Pending(still) if clock() < until => starting = still,
                Polled::Pending(still) | Polled::Empty(still) => {
                    let _ = disk::end(&controller.xhci, still.abandon().map_err(before)?);
                    return Err(before("the stick did not answer"));
                }
                Polled::Ready(running) => break Some(running),
                Polled::Again(running) => {
                    let _ = disk::end(&controller.xhci, running);
                    disk::sleep(1_000_000_000);
                    break None;
                }
                Polled::Refused(running) | Polled::Died(running) => {
                    let _ = disk::end(&controller.xhci, running);
                    return Err(before("the stick cannot be served: was it taken out?"));
                }
            }
            disk::sleep(5_000_000);
        };
        let Some(mut running) = running.take() else {
            continue;
        };
        // Before anything that can write has the disk: it may have been
        // exchanged since the look.
        let reader = running.take_reader();
        let same = same_stick(kept, reader, &running, deadline);
        let deleted = delete(reader);
        if let Err(unsaved) = same.and_then(|()| deleted.map_err(|_| before("could not delete"))) {
            let _ = disk::end(&controller.xhci, running);
            return Err(unsaved);
        }
        let joined = reports.join(boot, &mut running, controller.xhci.alive, controller.changed, BIT_SAVER);
        let sent = match joined {
            Ok(true) => send(&mut |label, words| reports.call(label, words, deadline, CALL_NS_MOST), NAME, text)
                .map_err(|refused| Unsaved::Told(refused.0)),
            Ok(false) => Err(before("the program that writes did not start")),
            Err(what) => Err(before(what)),
        };
        let _ = disk::end(&controller.xhci, running);
        return sent;
    }
    Err(before("the stick could not be bound"))
}

/// Whether the disk of `running`, read by `reader`, is the stick that was
/// looked at.
fn same_stick(kept: &Kept, reader: u64, running: &Running, deadline: u64) -> Result<(), Unsaved> {
    // A block size the look does not read is no size it kept.
    let block = match usize::try_from(running.block_size) {
        Ok(block @ (512 | 4096)) => block,
        _ => return Err(Unsaved::Exchanged),
    };
    if disk::open(reader, PAGES as u64, kept.buffer) != answer::OK {
        return Err(Unsaved::Unread);
    }
    let mut disk = Blocks {
        port: kept.port,
        client: reader,
        blocks: running.blocks,
        block,
        deadline,
        gone: false,
    };
    match kept.identity.check(&mut disk) {
        Same::Yes => Ok(()),
        Same::Other => Err(Unsaved::Exchanged),
        Same::Unread => Err(Unsaved::Unread),
    }
}
