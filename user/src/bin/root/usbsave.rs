//! The kernel `usb-save` (`docs/design-usb.md` 10.7): the look of `usblook.rs`
//! keeps its lines, and when it is over they are saved, through `usbfat`, as a
//! new file on the one stick that has `NACRE.RPT` in its root. Nothing is
//! written before that, no firmware variable at all, and nothing restarts.
//!
//! The last line says what happened, and after it this program only sleeps, so
//! that it stays on the screen.
//!
//! **The kernel `nvme-save`** (10.8) is this kernel with the read-only `nvme`
//! driver before the look: what is saved is that driver's report, made from the
//! lines the kernel kept, and of the look nothing. The driver has ended before
//! a controller is claimed. The outcome is the banner of the report's pages,
//! which then repeat.
//!
//! **The kernel `rt-report`** (`docs/realtime-measurement.md`) is the same with
//! the program `rtlat` in the driver's place, which touches no device.

use crate::spots::SAVE_TEXT_AT as TEXT_AT;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use user::link::usb::At as Place;
use nacre_report::{marked, not_saved, send, Identity, Marked, Marks, Same};

#[cfg(feature = "collected")]
use nacre_report::Lines;
#[cfg(feature = "nvme-save")]
use nacre_report::{nvme_report, Look};
#[cfg(feature = "rt-report")]
use nacre_report::rt_report;
#[cfg(feature = "collected")]
use user::spawn::DEEP_STACK_PAGES;
use nacre_usb::about::About;
use user::link::usb::{ABOUT, OK};

use super::super::saver;
use super::*;

/// The revision the report says, set by the stick's build.
const REVISION: &str = match REVISION_SET {
    Some(revision) => revision,
    None => "unknown",
};
#[cfg(not(feature = "collected"))]
const REVISION_SET: Option<&str> = option_env!("NACRE_USB_SAVE_REV");
#[cfg(feature = "rt-report")]
const REVISION_SET: Option<&str> = option_env!("NACRE_RT_REPORT_REV");
#[cfg(feature = "nvme-save")]
const REVISION_SET: Option<&str> = option_env!("NACRE_NVME_SAVE_REV");
/// The report's name, or the next free one after it: `usbfat` makes 8.3 names.
const NAME: &str = if cfg!(feature = "nvme-save") {
    "NVMEREP.TXT"
} else if cfg!(feature = "rt-report") {
    "RTREPORT.TXT"
} else {
    "USBSAVE.TXT"
};
/// What the last line of a report made before the look begins with. The image
/// check of `scripts/laptop-stick.py` looks for it in the kernel as written.
#[cfg(feature = "nvme-save")]
const SAYS: &str = "nvmesave: ";
#[cfg(feature = "rt-report")]
const SAYS: &str = "rtsave: ";
/// The whole of the saving, and one call to `usbfat` (7.5).
const SAVE_NS: u64 = 200_000_000_000;
const CALL_NS_MOST: u64 = 150_000_000_000;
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
    #[cfg(not(feature = "collected"))]
    {
        buffer_ready();
        header();
    }
}

fn buffer_ready() {
    if allocate(TEXT_PAGES).is_ok_and(|memory| map(memory, TEXT_AT.at(TEXT_PAGES * 4096)).is_ok()) {
        USED.store(0, Relaxed);
    }
}

#[cfg(not(feature = "collected"))]
fn header() {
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
    // The file of `nvme-save` and `rt-report` is made before the look.
    if cfg!(feature = "collected") {
        return;
    }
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
        let text_used = USED.load(Relaxed);
        let mut outcome = Outcome::new();
        match (self.marks.chosen(), self.kept) {
            (Err(why), _) => outcome.last(format_args!("{}", why.say())),
            (Ok(()), None) => outcome.last(format_args!("NOT SAVED: the marked stick's controller could not be kept")),
            (Ok(()), Some(kept)) => write(boot, kept, &mut outcome),
        }
        #[cfg(feature = "collected")]
        pages(text_used, &outcome);
        #[cfg(not(feature = "collected"))]
        let _ = text_used;
        loop {
            disk::sleep(3_600_000_000_000);
        }
    }
}

/// The last line: said, and in `nvme-save` kept for the pages' banner.
struct Outcome {
    bytes: [u8; 768],
    len: usize,
}

impl core::fmt::Write for Outcome {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let end = (self.len + s.len()).min(self.bytes.len());
        self.bytes[self.len..end].copy_from_slice(&s.as_bytes()[..end - self.len]);
        self.len = end;
        Ok(())
    }
}

impl Outcome {
    fn new() -> Self {
        Outcome { bytes: [0; 768], len: 0 }
    }

    fn last(&mut self, line: core::fmt::Arguments<'_>) {
        #[cfg(not(feature = "collected"))]
        say!("{line}");
        #[cfg(feature = "collected")]
        {
            println!("{SAYS}{line}");
            self.len = 0;
            let _ = core::fmt::Write::write_fmt(self, line);
        }
    }
}

/// Lines of one page of the report on the screen.
#[cfg(feature = "collected")]
const PAGE_LINES: usize = 24;

/// Says that nothing was saved, and shows the pages all the same.
#[cfg(feature = "collected")]
fn unsaved(what: &str) -> ! {
    let mut outcome = Outcome::new();
    outcome.last(format_args!("NOT SAVED: {what}. Hold the power button to stop."));
    let used = USED.load(Relaxed);
    pages(used, &outcome);
    loop {
        disk::sleep(3_600_000_000_000);
    }
}

/// The report's pages again and again, each on a clear screen with the outcome
/// at its top. Never returns if there is text.
#[cfg(feature = "collected")]
fn pages(used: usize, outcome: &Outcome) {
    if used == usize::MAX || used == 0 {
        return;
    }
    let banner = core::str::from_utf8(&outcome.bytes[..outcome.len]).unwrap_or("?");
    let report = core::str::from_utf8(&text()[..used]).unwrap_or("?");
    loop {
        let mut lines = report.lines().peekable();
        while lines.peek().is_some() {
            disk::sleep(PAGE_NS);
            // A form feed clears the screen in this kernel.
            println!("\x0c{SAYS}{banner}\n");
            for line in lines.by_ref().take(PAGE_LINES) {
                println!("{line}");
            }
        }
    }
}

#[cfg(feature = "collected")]
const PAGE_NS: u64 = 12_000_000_000;

/// What the report says of the drive, for the last line.
#[cfg(feature = "collected")]
static LOOK: AtomicUsize = AtomicUsize::new(2);

/// Runs what is reported on to its end (the read-only `nvme` driver, or the
/// measuring program), and makes the report of what the kernel kept of it.
/// Before any controller is claimed: that program has ended, or nothing goes
/// on.
#[cfg(feature = "collected")]
pub(super) fn collect(boot: &mut Boot) {
    buffer_ready();
    #[cfg(feature = "nvme-save")]
    let driven = drive(boot);
    #[cfg(feature = "rt-report")]
    let driven = measure(boot);
    let used = USED.load(Relaxed);
    match (used != usize::MAX, boot.log()) {
        (true, Some(view)) => {
            let (from, end) = (view.oldest(), view.head());
            let get = |i: usize| view.get(from + i as u64);
            let lines = Lines { get: &get, len: (end - from) as usize, lost: from != 0 };
            #[cfg(feature = "nvme-save")]
            {
                let (used, look) = nvme_report(&lines, REVISION, text());
                USED.store(used, Relaxed);
                LOOK.store(
                    match look {
                        Look::Complete => 0,
                        Look::NotRead => 1,
                        Look::Incomplete(_) => 2,
                        Look::Unusable(wrong) => 3 | usize::from(wrong.0) << 2,
                    },
                    Relaxed,
                );
            }
            #[cfg(feature = "rt-report")]
            {
                let (used, why) = rt_report(&lines, REVISION, text());
                USED.store(used, Relaxed);
                LOOK.store(usize::from(why.is_some()) * 2, Relaxed);
            }
        }
        // No memory, or no lines from the kernel: nothing to save.
        _ => USED.store(usize::MAX, Relaxed),
    }
    // A driver that could not be ended: nothing of USB is touched, and the
    // report is still shown.
    if let Err(what) = driven {
        unsaved(what);
    }
    let given_up: &[&str] =
        if cfg!(feature = "rt-report") { &["rtlat", "log"] } else { &["nvme", "report", "log"] };
    for &name in given_up {
        if boot.forget(name).is_err() {
            println!("{SAYS}could not delete the image {name}");
        }
    }
}

/// The driver alone, as the report stick runs it, to its end.
#[cfg(feature = "nvme-save")]
fn drive(boot: &Boot) -> Result<(), &'static str> {
    let unused = create_endpoint(BUDGET).map_err(|_| "could not make an endpoint")?;
    let gives = [
        give(abi::boot::CONTROL_SLOT as u64, 0, user::rights::CONTROL, 0),
        give(unused, 1, RECEIVE, 0),
    ];
    let started = crate::start_on(boot, "nvme", 2, &gives, 2 * crate::PAGES, DEEP_STACK_PAGES, &mut |_| {});
    let Some(driver) = started else {
        let _ = delete(unused);
        println!("nvr: status: STOPPED: the NVMe driver did not start");
        return Ok(());
    };
    let patience = 6 * crate::VIRTIO_PATIENCE;
    if crate::wait_ended_for(driver, "the NVMe report did not end", patience).is_err() {
        let _ = domain_end(driver);
        crate::wait_ended(driver, "the NVMe driver could not be ended")?;
        // The driver's status line, in its place: the report says why it is cut.
        println!("nvr: {} of {} s", nacre_report::AT_LIMIT, patience / 1_000_000_000);
    }
    let _ = (delete(driver), delete(unused));
    Ok(())
}

/// The measuring program's pages. Its ceiling is the highest level, and its
/// share a quarter of a core for each core it measures (`rtlat`).
#[cfg(feature = "rt-report")]
const RT_PAGES: usize = 8192;
#[cfg(feature = "rt-report")]
const RT_PATIENCE_NS: u64 = 900_000_000_000;
#[cfg(feature = "rt-report")]
const RT_SHARE_A_CORE: u64 = 250_000;

/// The program `rtlat`, to its end, before anything of USB is started.
#[cfg(feature = "rt-report")]
fn measure(boot: &Boot) -> Result<(), &'static str> {
    let mut ceiling = Ok(());
    let started = crate::start_on_kept(boot, "rtlat", 0, &[], RT_PAGES, DEEP_STACK_PAGES, &mut |child| {
        // The most this machine has for it, up to the sixteen cores it
        // measures: what the root task holds says how many there are.
        ceiling = (1..=16)
            .rev()
            .map(|cores| user::domain_share(child, abi::sched::LEVELS, cores * RT_SHARE_A_CORE))
            .find(Result::is_ok)
            .unwrap_or(Err(user::Error::NotAdmitted));
    });
    let Some((program, budget)) = started else {
        println!("rtsave: the measuring program did not start");
        return Ok(());
    };
    if ceiling.is_err() {
        println!("rtsave: the measuring program has no priority");
    }
    if crate::wait_ended_for(program, "the measurement did not end", RT_PATIENCE_NS).is_err() {
        let _ = domain_end(program);
        crate::wait_ended(program, "the measuring program could not be ended")?;
    }
    let _ = destroy(budget);
    let _ = (delete(program), delete(budget));
    Ok(())
}

/// What is wrong with the NVMe report that is saved, for the last line:
/// `LOOK`'s value.
#[cfg(feature = "collected")]
struct Cut(usize);

#[cfg(feature = "collected")]
impl core::fmt::Display for Cut {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 & 3 {
            0 => Ok(()),
            _ if cfg!(feature = "rt-report") => f.write_str("; BUT it is INCOMPLETE: start this stick again"),
            1 => f.write_str("; BUT it says that the drive was not read: write nothing to the drive"),
            2 => f.write_str("; BUT it is INCOMPLETE, and no stick is made from it: start this stick again"),
            _ => {
                f.write_str("; BUT DO NOT WRITE THE DRIVE ON IT")?;
                nacre_report::Wrong((self.0 >> 2) as u8).say().try_for_each(|why| write!(f, "; {why}"))
            }
        }
    }
}

/// Starts the controller's driver again, the stick's and `usbfat`, sends the
/// text, ends them, and says the outcome.
fn write(boot: &Boot, kept: Kept, outcome: &mut Outcome) {
    let port = kept.port;
    let used = USED.load(Relaxed);
    if used == usize::MAX {
        outcome.last(format_args!("NOT SAVED: there was no memory to keep the report in. Hold the power button to stop."));
        return;
    }
    // Into the room that was kept for it, and nothing is kept after it: the
    // text is the file now. The NVMe report has its own end, or none.
    #[cfg(not(feature = "collected"))]
    let used = {
        let used = nacre_report::end(text(), used);
        println!("usbr: {}", nacre_report::END.trim_end());
        used
    };
    USED.store(usize::MAX, Relaxed);
    #[cfg(not(feature = "collected"))]
    let cut = if nacre_report::left_out(&text()[..used]) {
        "; lines are missing from it, the report was full"
    } else {
        ""
    };
    #[cfg(feature = "collected")]
    let cut = Cut(LOOK.load(Relaxed));
    let deadline = clock().saturating_add(SAVE_NS);
    say!("saving the report to the marked stick on port {port}");
    let at = At(kept.address);
    let running = match start(boot, kept.function, kept.memory, kept.pages) {
        Ok(running) => running,
        Err(what) => {
            outcome.last(format_args!("NOT SAVED: {what}. Hold the power button to stop."));
            return;
        }
    };
    let sent = session(boot, &running, &kept, &text()[..used], deadline);
    // The outcome is said after everything else has ended, as the last line.
    finish(kept.function, &at, running);
    match sent {
        Ok(name) => outcome.last(format_args!(
            "SAVED as {} on the marked stick on port {port} ({used} bytes{cut}). Hold the power button, then take \
             the stick out.",
            name.as_str()
        )),
        Err(Unsaved::Before(what)) => outcome.last(format_args!("NOT SAVED: {what}. Hold the power button to stop.")),
        Err(Unsaved::Exchanged) => outcome.last(format_args!(
            "NOT SAVED: the stick on port {port} is not the one that was looked at. Hold the power button to stop."
        )),
        Err(Unsaved::Unread) => outcome.last(format_args!(
            "NOT SAVED: the stick on port {port} could not be read, to see that it is the one that was looked at. \
             Hold the power button to stop."
        )),
        Err(Unsaved::Told(status)) => {
            outcome.last(format_args!("{}: {}{cut}. Hold the power button to stop.", not_saved(status), status.say()));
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
