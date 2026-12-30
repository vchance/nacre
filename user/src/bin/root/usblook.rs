//! The look at an ordinary stick (`docs/design-usb.md` 10.5), in the kernel
//! `usb-report` in place of USB's supervision and its test: every USB
//! controller and whether the kernel hands it out, what is on the ports of
//! those it does, one after the other, and for every stick with a disk its
//! size, what is on it and how fast it reads. It writes nothing and expects
//! nothing of a stick's contents. No serial number, volume label or file name
//! is printed: the report may be shared.
//!
//! Every line begins with `usbr: `, which the kernel keeps for its report.
//! Whatever fails is said in a sentence, every wait is bounded, the whole
//! ends within [`WHOLE_NS`] and the last line is `usbr: done`; what there was
//! no time for is named. Nothing here is an error of the root task's.

use crate::spots::LOOK_BUFFER_AT as BUFFER_AT;
use abi::dma::{quality, reason};
use nacre_blk::{answer, op};
use nacre_fat::{Device, Error as FatError, Fault, Kind};
use user::link::usb::{At as Place, 
    verdict, Record, BAR, BELL, BIT_CHANGED, BIT_ENDED, BIT_STUCK, CHANGED, END, FUNCTION, GIVE_UP, LIST,
    OK, SERVICE,
};
use user::rights::{CONTROL, GRANT, READ, RECEIVE, SEND, SIGNAL, WAIT, WRITE};
use user::spawn::DEEP_STACK_PAGES;
use user::{
    allocate, call, clock, create_endpoint, create_notification, delete, derive, destroy, domain_end,
    domain_notify, map, println, wait_until, Message, BUDGET,
};

use nacre_usb::list::Answer;

use super::disk::{self, Begun, Polled, Running};
use super::{claim_next, confined, Boot, Claimed, Xhci, CLASS, XHCI_PAGES};
use super::super::{give, start_on_kept};

/// The whole look, from the first line to the last but for the ending of the
/// last two programs.
const WHOLE_NS: u64 = 110_000_000_000;
/// A controller or a stick is not started on with less than this left.
const CONTROLLER_LEAST_NS: u64 = 15_000_000_000;
const STICK_LEAST_NS: u64 = 10_000_000_000;
/// How long `xhci` is given to say that it is there.
const FIRST_SIGN_NS: u64 = 10_000_000_000;
/// The list is taken once `xhci` has nothing left to list and has said
/// nothing new for this long, and at the latest after [`SETTLE_MOST_NS`]. A
/// device that does not answer takes 5 to 10 s of each try.
const SETTLE_NS: u64 = 3_000_000_000;
const SETTLE_MOST_NS: u64 = 40_000_000_000;
const LOOK_AGAIN_NS: u64 = 500_000_000;
/// How long `usbdisk` is given to report, and one call to the disk.
const START_NS: u64 = 25_000_000_000;
/// The bit that says `usbfat` ended, which its calls say too.
#[cfg(feature = "usb-save")]
const BIT_SAVER: u64 = 1 << 8;
const CALL_MOST_NS: u64 = 20_000_000_000;
/// Times a stick whose driver is told to ask again is tried.
const TRIES: u32 = 4;
/// Interfaces of one controller that are listed, and how long one reading of
/// the list may take.
const LISTED: usize = 32;
const LIST_MOST_NS: u64 = 5_000_000_000;
/// What is read and timed, and for how long at most.
const TIMED: u64 = 64 << 20;
const TIMED_NS: u64 = 30_000_000_000;
/// What is read twice and compared.
const TWICE: u64 = 1 << 20;
/// Reads that fail before the timed read is given up.
const ERRORS: u32 = 3;
const PAGES: usize = 16;
const CHUNK: usize = PAGES * 4096;

macro_rules! say {
    ($($text:tt)*) => {
        note(format_args!($($text)*))
    };
}

/// The kernel `usb-save`: what is said is kept, and saved to a marked stick.
#[cfg(feature = "usb-save")]
#[path = "usbsave.rs"]
mod save;

/// One line of the look.
pub(super) fn note(line: core::fmt::Arguments<'_>) {
    println!("usbr: {line}");
    #[cfg(feature = "usb-save")]
    save::keep(line);
}

/// The kernels `nvme-save` and `rt-report`: their report is made before the
/// look.
#[cfg(feature = "collected")]
pub(super) fn collect_first(boot: &mut Boot) {
    save::collect(boot);
}

/// Looks, says `usbr: done`, and returns. Never an error.
pub(super) fn run(boot: &Boot, control: u64) {
    let deadline = clock().saturating_add(WHOLE_NS);
    #[cfg(not(feature = "usb-save"))]
    say!("a look at the USB controllers and their sticks; nothing is written to any USB device");
    #[cfg(feature = "usb-save")]
    save::begin();
    #[cfg(feature = "usb-save")]
    let mut saving = save::Saving::default();
    if nacre_usb::options::parse(boot.image("options")).off {
        say!("usb=off: no controller is taken");
    } else if let Err(what) = look(
        boot,
        control,
        deadline,
        #[cfg(feature = "usb-save")]
        &mut saving,
    ) {
        say!("stopped: {what}");
    }
    say!("done");
    #[cfg(feature = "usb-save")]
    {
        saving.save(boot, control);
        super::super::check_stack();
    }
}

/// A function's place, as `bb:dd.f`.
struct At(u32);

impl core::fmt::Display for At {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:02x}:{:02x}.{}", self.0 >> 8 & 0xff, self.0 >> 3 & 31, self.0 & 7)
    }
}

/// Why the kernel refuses a function, in words. A number with none here is
/// printed as it is.
fn refusal(why: u64) -> Option<&'static str> {
    Some(match why {
        reason::NOT_ENDPOINT => "a bridge, or a header the kernel does not know",
        reason::HOST_BRIDGE => "a host bridge",
        reason::BEHIND_BRIDGE => "behind a bridge whose isolation group is not known",
        reason::MULTI_FUNCTION => "it is one function of several in its device, which may reach each other",
        reason::NOT_TRUSTED => "no IOMMU confines it and no boot option names it",
        reason::RESERVED => "the firmware reserved memory for it (an RMRR)",
        reason::NOT_DRIVEN => "it is behind an IOMMU the kernel does not drive",
        reason::CONFLICT => "the firmware's tables contradict themselves about it",
        reason::SHARED_PORT => "its root port is one function of several",
        reason::SHARED_GROUP => "something else is behind its root port",
        reason::PORT_REFUSED => "its root port did not take the settings that isolate it",
        reason::HOT_PLUG => "its root port's slot is hot-plug capable and no boot option names it",
        reason::GROUP_UNSAFE => "it shares its device with something that may not be switched off, or its path to the memory is not known to be safe",
        reason::GROUP_CHANGED => "a function that shares its device changed, or did not stay switched off",
        reason::HELD_OFF => "it is switched off for this boot, because another function of its device is in use",
        _ => return None,
    })
}

/// Every USB controller there is, and what the kernel says of it.
fn controllers(control: u64) {
    let mut index = 0;
    let mut found = 0;
    while let Ok(Some(f)) = user::pci_info(control, index, 0) {
        index += 1;
        if f.class != CLASS {
            continue;
        }
        found += 1;
        let (at, vendor, device) = (At(f.address), f.vendor, f.device);
        if f.reason != 0 {
            match refusal(f.reason) {
                Some(why) => say!(
                    "USB controller {at} id {vendor:04x}:{device:04x}: REFUSED by the kernel: {why} (reason {})",
                    f.reason
                ),
                None => say!(
                    "USB controller {at} id {vendor:04x}:{device:04x}: REFUSED by the kernel: reason {}",
                    f.reason
                ),
            }
        } else if confined(f.quality) {
            let shared = if f.quality & quality::SHARED != 0 { "; what shares its device is switched off when it is claimed" } else { "" };
            say!("USB controller {at} id {vendor:04x}:{device:04x}: handed out, confined{shared}");
        } else {
            let what = if f.quality & quality::TRUSTED != 0 {
                "trusted by a boot option, with no IOMMU to confine it"
            } else {
                "not confined"
            };
            say!("USB controller {at} id {vendor:04x}:{device:04x}: {what}: not looked at");
        }
    }
    if found == 0 {
        say!("this machine has no xHCI USB controller that the kernel lists");
    }
}

/// The running `xhci`.
struct Controller {
    xhci: Xhci,
    domain: u64,
    budget: u64,
    changed: u64,
    /// The bytes its registers take.
    #[cfg(feature = "usb-save")]
    registers: usize,
}

fn start(boot: &Boot, function: u64, memory: u64, pages: usize) -> Result<Controller, &'static str> {
    let endpoint = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let bell = create_notification(BUDGET).map_err(|_| "no notification")?;
    let changed = create_notification(BUDGET).map_err(|_| "no notification")?;
    let alive = create_notification(BUDGET).map_err(|_| "no notification")?;
    let tell = derive(changed, SIGNAL, BIT_CHANGED).map_err(|_| "no signal")?;
    let stuck = derive(changed, SIGNAL, BIT_STUCK).map_err(|_| "no signal")?;
    let service = derive(endpoint, SEND | GRANT, 0).map_err(|_| "no capability to call xhci")?;
    let gives = [
        give(function, FUNCTION, CONTROL, 0),
        give(memory, BAR, READ | WRITE, 0),
        give(endpoint, SERVICE, RECEIVE, 0),
        give(bell, BELL, SIGNAL | WAIT, 0),
        give(tell, CHANGED, SIGNAL, 0),
        give(stuck, GIVE_UP, SIGNAL, 0),
    ];
    let started =
        start_on_kept(boot, "xhci", pages as u64, &gives, XHCI_PAGES, DEEP_STACK_PAGES, &mut |_| {});
    for slot in [endpoint, tell, stuck] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    let give_back = || {
        for slot in [bell, changed, alive, service] {
            let _ = delete(slot);
        }
    };
    let Some((domain, budget)) = started else {
        give_back();
        return Err("the controller's driver did not start");
    };
    if domain_notify(domain, changed, BIT_ENDED).is_err() {
        let _ = domain_end(domain);
        let _ = destroy(budget);
        let _ = (delete(domain), delete(budget));
        give_back();
        return Err("could not ask to be told of xhci's end");
    }
    Ok(Controller {
        xhci: Xhci { service, bell, alive },
        domain,
        budget,
        changed,
        #[cfg(feature = "usb-save")]
        registers: pages.saturating_mul(4096),
    })
}

/// What one look keeps from controller to controller.
struct Look<'a> {
    #[cfg(feature = "usb-save")]
    saving: &'a mut save::Saving,
    #[cfg(not(feature = "usb-save"))]
    none: core::marker::PhantomData<&'a ()>,
    deadline: u64,
    /// The buffer the disks read into, mapped at `BUFFER_AT`.
    buffer: u64,
    badge: u64,
}

fn look(
    boot: &Boot,
    control: u64,
    deadline: u64,
    #[cfg(feature = "usb-save")] saving: &mut save::Saving,
) -> Result<(), &'static str> {
    controllers(control);
    let buffer = allocate(PAGES).map_err(|_| "no buffer")?;
    map(buffer, BUFFER_AT.at(PAGES * 4096)).map_err(|_| "the buffer could not be mapped")?;
    let mut look = Look {
        #[cfg(feature = "usb-save")]
        saving,
        #[cfg(not(feature = "usb-save"))]
        none: core::marker::PhantomData,
        deadline,
        buffer,
        badge: 0x5544_0000,
    };
    let mut from = 0;
    let mut claimed = 0;
    loop {
        if clock().saturating_add(CONTROLLER_LEAST_NS) >= deadline {
            let mut index = from;
            while let Ok(Some(f)) = user::pci_info(control, index, 0) {
                index += 1;
                if f.class == CLASS && f.reason == 0 && confined(f.quality) {
                    say!("not looked at: controller {} (no time left)", At(f.address));
                }
            }
            break;
        }
        let before = from;
        match claim_next(control, &mut from) {
            Ok(Some(controller)) => {
                claimed += 1;
                one(boot, control, controller, &mut look);
                super::super::check_stack();
            }
            Ok(None) => break,
            // `claim_next` has named a controller it could not take.
            Err(what) => {
                if from == before {
                    say!("the controllers could not be read: {what}");
                    break;
                }
            }
        }
    }
    if claimed == 0 {
        say!("no controller was looked at, and so no stick: see the controllers above");
    }
    Ok(())
}

/// Says what is switched off, for this boot, for the controller at `address`
/// to be used.
fn held_off(control: u64, address: u32) {
    let mut index = 0;
    while let Ok(Some(f)) = user::pci_info(control, index, 0) {
        if f.address == address {
            if let Ok(Some(group)) = user::pci_group(control, index)
                && group.held_off != 0
            {
                for n in (0..8).filter(|n| group.held_off & 1 << n != 0) {
                    let other = At(address & !7 | n);
                    say!("controller {}: {other}, which shares its device, is switched off for this boot", At(address));
                }
            }
            return;
        }
        index += 1;
    }
}

/// Starts `xhci` on a controller, looks, and ends it again.
fn one(boot: &Boot, control: u64, controller: Claimed, look: &mut Look) {
    let Claimed { function, memory, pages, address } = controller;
    let at = At(address);
    say!("controller {at}: claimed, its registers take {} KiB", pages * 4);
    held_off(control, address);
    say!("stage: controller {at}: starting its driver: the hand-off from the firmware, then its reset");
    let running = match start(boot, function, memory, pages) {
        Ok(running) => running,
        Err(what) => {
            say!("controller {at}: {what}");
            let _ = (delete(function), delete(memory));
            return;
        }
    };
    if let Err(what) = devices(boot, &running, look) {
        say!("controller {at}: stopped: {what}");
    }
    say!("stage: controller {at}: ending the controller's driver");
    finish(function, &at, running);
    // The controller of the stick the report goes to is kept.
    #[cfg(feature = "usb-save")]
    if look.saving.kept(function, memory, pages, address) {
        return;
    }
    for slot in [function, memory] {
        let _ = delete(slot);
    }
}

/// A stick is there on `port` whose mark is not read: what saves must know.
fn unread(look: &mut Look, port: Place) {
    #[cfg(feature = "usb-save")]
    look.saving.unread(port);
    #[cfg(not(feature = "usb-save"))]
    let _ = (look, port);
}

/// Ends the controller's driver and says its DMA faults.
fn finish(function: u64, at: &At, running: Controller) {
    // The programs have to end, so that the kernel can save its report.
    let _ = domain_end(running.domain);
    let until = clock().saturating_add(2_000_000_000);
    while !super::ended(running.domain) && clock() < until {
        disk::sleep(1_000_000);
    }
    match user::dma_info(function) {
        Ok((_, faults, _)) => say!("controller {at}: {faults} DMA faults counted"),
        Err(_) => say!("controller {at}: its DMA faults cannot be read"),
    }
    let _ = destroy(running.budget);
    let Controller { xhci, domain, budget, changed, .. } = running;
    let Xhci { service, bell, alive } = xhci;
    for slot in [domain, budget, changed, service, bell, alive] {
        let _ = delete(slot);
    }
}

/// What `LIST` gave.
type Listed = nacre_usb::list::Listed<LISTED>;

fn read_list(xhci: &Xhci) -> Result<Listed, &'static str> {
    let until = clock().saturating_add(LIST_MOST_NS);
    nacre_usb::list::read(
        |index| {
            let answered = xhci.call(LIST, index)?;
            Ok(match answered.label {
                OK => Answer::Record(answered.words),
                END => Answer::End(answered.words[3]),
                _ => Answer::Other,
            })
        },
        // With the call that is under way, this much longer than the bound at
        // most: each call has its own.
        || (clock() >= until).then_some("the controller's driver is too slow with its list"),
    )
}

/// Waits for `xhci`'s first word and for its list to settle.
fn settled(running: &Controller, deadline: u64) -> Result<Listed, &'static str> {
    let note = running.changed;
    let first = clock().saturating_add(FIRST_SIGN_NS);
    let mut bits = 0;
    while bits == 0 {
        if clock() >= first {
            return Err("the controller's driver says nothing");
        }
        bits = wait_until(note, 0, first).unwrap_or(0);
    }
    let latest = deadline.min(clock().saturating_add(SETTLE_MOST_NS));
    let mut quiet_from = clock();
    loop {
        if bits & (BIT_ENDED | BIT_STUCK) != 0 {
            return Err("the controller's driver ended; what it said above is all there is");
        }
        let listed = read_list(&running.xhci)?;
        let now = clock();
        if (listed.busy == 0 && now.saturating_sub(quiet_from) >= SETTLE_NS) || now >= latest {
            return Ok(listed);
        }
        let more = wait_until(note, 0, now.saturating_add(LOOK_AGAIN_NS)).unwrap_or(0);
        if more != 0 {
            bits |= more;
            quiet_from = clock();
        }
    }
}

/// Says what is on the controller's ports, and looks at each stick.
fn devices(boot: &Boot, running: &Controller, look: &mut Look) -> Result<(), &'static str> {
    let listed = settled(running, look.deadline);
    // Asked whatever became of the list: they are of use then too.
    #[cfg(feature = "usb-save")]
    save::details(&running.xhci, running.registers);
    let listed = listed?;
    let records = listed.records[..listed.count].iter().map(|&w| Record::from_words(w));
    if listed.busy != 0 {
        say!("still being looked at: port {}; what is on it is not in this report", listed.busy);
    }
    let here = if listed.busy == 0 { "is connected to" } else { "is listed yet on" };
    if listed.count == 0 {
        say!("no stick and no other device {here} this controller");
        return Ok(());
    }
    let mut last = 0;
    for r in records.clone() {
        let speed = match r.speed {
            1 => "low",
            2 => "full",
            3 => "high",
            4 => "SuperSpeed",
            _ => "unknown",
        };
        if r.generation != last {
            last = r.generation;
            say!(
                "port {}: device {:04x}:{:04x}, class {:02x}/{:02x}/{:02x}, {speed} speed",
                r.path(), r.vendor, r.product, r.class[0], r.class[1], r.class[2]
            );
            if r.class[0] == 9 || r.verdict == verdict::HUB {
                say!("port {0}: a hub: what is plugged into it is listed as port {0}.1 and on", r.path());
            }
        }
        let what = match r.verdict {
            verdict::STORAGE => "mass storage",
            verdict::KEYBOARD => "a keyboard",
            verdict::ECM | verdict::NCM | verdict::PART => "a network adapter",
            verdict::HUB => continue,
            _ => "not served",
        };
        say!("port {}: interface {}: {what}", r.path(), r.interface);
    }
    if listed.more {
        say!("more than {LISTED} interfaces: the rest are not listed, and no stick among them is looked at");
    }
    let (mut sticks, mut read, mut stopped) = (0, false, None);
    let mut last = 0;
    for record in records.filter(|r| r.verdict == verdict::STORAGE) {
        // Once a device, whatever its interfaces.
        // A device's interfaces are next to each other in the list.
        if record.generation == last {
            continue;
        }
        last = record.generation;
        sticks += 1;
        if stopped.is_some() {
            say!("not looked at: the stick on port {} (the look at this controller stopped)", record.path());
            unread(look, record.path());
            continue;
        }
        if clock().saturating_add(STICK_LEAST_NS) >= look.deadline {
            say!("not looked at: the stick on port {} (no time left)", record.path());
            unread(look, record.path());
            continue;
        }
        say!("stage: port {}: looking at the stick", record.path());
        match stick(boot, &running.xhci, &record, look) {
            Ok(looked) => read |= looked,
            Err(what) => {
                say!("port {}: the look at this stick stopped: {what}", record.path());
                unread(look, record.path());
                stopped = Some(what);
            }
        }
    }
    if let Some(what) = stopped {
        return Err(what);
    }
    if sticks == 0 {
        say!("no stick (no mass storage device) {here} this controller");
    } else if !read {
        say!("no stick with a disk that can be read on this controller");
    }
    Ok(())
}

/// Starts `usbdisk` on `record`'s stick and looks at it. `true`: there was a
/// disk, and it was looked at.
fn stick(boot: &Boot, xhci: &Xhci, record: &Record, look: &mut Look) -> Result<bool, &'static str> {
    let port = record.path();
    let mut record = *record;
    for _ in 0..TRIES {
        look.badge += 1;
        let mut starting = match disk::begin(boot, xhci, &record, look.badge, 0, disk::Clients::One)? {
            Begun::Starting(starting) => starting,
            Begun::Again => {
                disk::sleep(1_000_000_000);
                let Some(again) = same_port(xhci, port)? else {
                    return Ok(left(port));
                };
                record = again;
                continue;
            }
            Begun::Gone => return Ok(left(port)),
            Begun::Failed => {
                say!("port {port}: no driver could be started for the stick");
                unread(look, port);
                return Ok(false);
            }
        };
        let until = look.deadline.min(clock().saturating_add(START_NS));
        loop {
            match starting.poll()? {
                Polled::Pending(still) if clock() < until => starting = still,
                Polled::Pending(still) => {
                    say!("port {port}: the stick did not answer in time");
                    unread(look, port);
                    disk::end(xhci, still.abandon()?)?;
                    return Ok(false);
                }
                Polled::Ready(running) => {
                    let looked = contents(port, &running, look);
                    disk::end(xhci, running)?;
                    looked?;
                    return Ok(true);
                }
                Polled::Again(running) => {
                    disk::end(xhci, running)?;
                    disk::sleep(1_000_000_000);
                    let Some(again) = same_port(xhci, port)? else {
                        return Ok(left(port));
                    };
                    record = again;
                    break;
                }
                Polled::Empty(still) => {
                    say!("port {port}: an empty drive (no medium)");
                    disk::end(xhci, still.abandon()?)?;
                    return Ok(false);
                }
                Polled::Refused(running) | Polled::Died(running) => {
                    disk::end(xhci, running)?;
                    say!("port {port}: this stick cannot be served (no disk, one that cannot be read, or taken out)");
                    unread(look, port);
                    return Ok(false);
                }
            }
            disk::sleep(5_000_000);
        }
    }
    say!("port {port}: the stick could not be bound after several tries");
    unread(look, port);
    Ok(false)
}

/// Says that the stick on `port` left, and that nothing was looked at.
fn left(port: Place) -> bool {
    say!("port {port}: the stick was taken out");
    false
}

fn same_port(xhci: &Xhci, port: Place) -> Result<Option<Record>, &'static str> {
    // Its port is being reset: it is listed again in a moment.
    let until = clock().saturating_add(5_000_000_000);
    loop {
        let listed = read_list(xhci)?;
        let found = listed.records[..listed.count]
            .iter()
            .map(|&w| Record::from_words(w))
            .find(|r| r.path() == port && r.verdict == verdict::STORAGE);
        if found.is_some() || clock() >= until {
            return Ok(found);
        }
        disk::sleep(100_000_000);
    }
}

/// Why a read did not give its blocks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unread {
    /// The stick said so of these blocks.
    Failed,
    /// The disk is gone: taken out, or given up by its driver.
    Gone,
    /// Out of time.
    Late,
}

/// The stick as blocks, through its block service: the one call in flight
/// ends by `deadline`.
struct Blocks {
    /// The stick's, for every line about it.
    port: Place,
    client: u64,
    blocks: u64,
    block: usize,
    deadline: u64,
    /// The disk is gone: nothing more is asked.
    gone: bool,
}

impl Blocks {
    /// Reads `count` blocks, a buffer's worth at most, into the buffer.
    fn fill(&mut self, at: u64, count: u64) -> Result<(), Unread> {
        if self.gone {
            return Err(Unread::Gone);
        }
        let now = clock();
        if now >= self.deadline {
            return Err(Unread::Late);
        }
        let until = self.deadline.min(now.saturating_add(CALL_MOST_NS));
        match call(self.client, &Message::new(op::READ, [at, count, 0, 0]), 0, until) {
            Ok(answered) if answered.label == answer::OK => Ok(()),
            Ok(answered) if answered.label == answer::GONE => {
                self.gone = true;
                Err(Unread::Gone)
            }
            Ok(_) => Err(Unread::Failed),
            Err(user::Error::TimedOut) => Err(Unread::Late),
            Err(_) => {
                self.gone = true;
                Err(Unread::Gone)
            }
        }
    }

    fn per_buffer(&self) -> u64 {
        (CHUNK / self.block) as u64
    }
}

/// The buffer's first `bytes`.
fn buffer(bytes: usize) -> &'static [u8] {
    // SAFETY: `CHUNK` bytes are mapped at `BUFFER_AT` before the first use and
    // stay so. The disk's driver writes them only while a call of this one
    // thread is under way, and no use of the slice spans a call.
    unsafe { core::slice::from_raw_parts(BUFFER_AT.here() as *const u8, bytes.min(CHUNK)) }
}

impl Device for Blocks {
    fn block_bytes(&self) -> usize {
        self.block
    }
    fn blocks(&self) -> u64 {
        self.blocks
    }
    fn read(&mut self, mut block: u64, into: &mut [u8]) -> Result<(), Fault> {
        for piece in into.chunks_mut(CHUNK) {
            let count = (piece.len() / self.block) as u64;
            self.fill(block, count).map_err(|_| Fault)?;
            piece.copy_from_slice(buffer(piece.len()));
            block += count;
        }
        Ok(())
    }
    /// There is no write: the block service refuses one, and none is sent.
    fn write(&mut self, _: u64, _: &[u8]) -> Result<(), Fault> {
        Err(Fault)
    }
    fn flush(&mut self) -> Result<(), Fault> {
        Err(Fault)
    }
}

fn contents(port: Place, running: &Running, look: &mut Look) -> Result<(), &'static str> {
    let deadline = look.deadline;
    let block = usize::try_from(running.block_size).map_err(|_| "a block size there is not")?;
    say!(
        "port {port}: a disk of {} blocks of {block} bytes ({} MiB)",
        running.blocks,
        running.blocks.saturating_mul(running.block_size) >> 20
    );
    if !matches!(block, 512 | 4096) {
        say!("port {port}: its block size is not one that is read");
        unread(look, port);
        return Ok(());
    }
    let until = deadline.min(clock().saturating_add(CALL_MOST_NS));
    let message = Message::new(op::OPEN, [PAGES as u64, 0, 0, 0]).with_capabilities(&[look.buffer as u16], false);
    if call(running.client, &message, 0, until).map_or(u32::MAX, |a| a.label) != answer::OK {
        say!("port {port}: the disk could not be opened: it may have been taken out");
        unread(look, port);
        return Ok(());
    }
    let mut disk = Blocks { port, client: running.client, blocks: running.blocks, block, deadline, gone: false };
    table(&mut disk);
    timed(&mut disk);
    twice(&mut disk);
    #[cfg(feature = "usb-save")]
    look.saving.looked(port, look.buffer, &mut disk);
    Ok(())
}

/// What the first blocks say the disk holds. No name or label is printed.
fn table(disk: &mut Blocks) {
    if let Err(why) = disk.fill(0, 1) {
        say!("port {}: the first block could not be read: {}", disk.port, say_why(why));
        return;
    }
    let first = buffer(512);
    let signed = first[510..512] == [0x55, 0xaa];
    // The four entries of an MBR, of 16 bytes: the type is the fifth.
    let types = [first[450], first[466], first[482], first[498]];
    let gpt = signed && types.contains(&0xee);
    if gpt {
        match nacre_gpt::partitions_capped(disk.blocks, disk.block, 256, &mut |lba, into| {
            disk.read(lba, into).map_err(|_| nacre_gpt::Error::Read)
        }) {
            Ok(found) => say!("port {}: partition table: GPT, {} partitions", disk.port, found.len()),
            Err(why) => say!("port {}: partition table: a GPT that is refused: {why:?}", disk.port),
        }
    }
    match nacre_fat::find_capped(disk, 256) {
        Ok(places) => {
            for place in places {
                let kind = match place.kind {
                    Kind::Whole => "the whole disk, without a partition table",
                    Kind::Mbr(_) => "an MBR partition",
                    Kind::Gpt(_) => "a GPT partition",
                };
                if !gpt && !matches!(place.kind, Kind::Whole) {
                    say!("port {}: partition table: MBR", disk.port);
                }
                say!(
                    "port {}: FAT32 volume: {kind}, {} MiB{}", disk.port,
                    place.blocks.saturating_mul(disk.block as u64) >> 20,
                    if place.kind.is_efi_system() { " (an EFI system partition)" } else { "" }
                );
            }
        }
        Err(why) => {
            if !gpt {
                let table = if signed { "MBR, or a volume's boot sector" } else { "none" };
                say!("port {}: partition table: {table}", disk.port);
            }
            say!("port {}: FAT32 volume: {}", disk.port, say_fat(why));
        }
    }
}

fn say_fat(why: FatError) -> &'static str {
    match why {
        FatError::NoVolume => "none found",
        FatError::ExFat => "none; there is an exFAT volume, which is not read",
        FatError::BitLocker => "none; there is a BitLocker volume, which is not read",
        FatError::Device => "not known: the disk did not give the blocks",
        FatError::Table => "not known: the partition table is refused",
        FatError::Ambiguous => "not known: the first block is both a volume and a table",
        _ => "none that is recognised",
    }
}

fn say_why(why: Unread) -> &'static str {
    match why {
        Unread::Failed => "the stick reported an error",
        Unread::Gone => "the disk is gone (taken out, or given up by its driver)",
        Unread::Late => "out of time",
    }
}

/// Reads the first [`TIMED`] bytes, or as many as there are and there is time
/// for, and says how fast.
fn timed(disk: &mut Blocks) {
    let per = disk.per_buffer();
    let total = disk.blocks.min(TIMED / disk.block as u64);
    let from = clock();
    let (mut at, mut read, mut errors) = (0, 0, 0);
    let mut stopped = None;
    while at < total {
        if clock().saturating_sub(from) >= TIMED_NS {
            stopped = Some(Unread::Late);
            break;
        }
        let count = per.min(total - at);
        match disk.fill(at, count) {
            Ok(()) => read += count * disk.block as u64,
            Err(Unread::Failed) => {
                errors += 1;
                let last = at + count - 1;
                say!("port {}: reading failed: the stick reported an error in blocks {at} to {last}", disk.port);
                if errors == ERRORS {
                    stopped = Some(Unread::Failed);
                    break;
                }
            }
            Err(why) => {
                stopped = Some(why);
                break;
            }
        }
        at += count;
    }
    let ms = (clock().saturating_sub(from) / 1_000_000).max(1);
    let rate = read / ms;
    say!(
        "port {}: read {} KiB of the first {} KiB in {ms} ms: {}.{} MB/s, {errors} errors", disk.port,
        read >> 10,
        (total * disk.block as u64) >> 10,
        rate / 1000,
        rate % 1000 / 100
    );
    if let Some(why) = stopped {
        say!("port {}: the timed read stopped: {}", disk.port, say_why(why));
    }
}

/// A checksum of the first [`TWICE`] bytes, read twice.
fn twice(disk: &mut Blocks) {
    let per = disk.per_buffer();
    let total = disk.blocks.min(TWICE / disk.block as u64);
    let mut sums = [[0u8; 64]; 2];
    for pass in &mut sums {
        let mut at = 0;
        let mut n = 0;
        while at < total {
            let count = per.min(total - at);
            if let Err(why) = disk.fill(at, count) {
                say!("port {}: the second reading was not compared: {}", disk.port, say_why(why));
                return;
            }
            let crc = nacre_gpt::crc32(buffer(count as usize * disk.block));
            pass[n * 4..n * 4 + 4].copy_from_slice(&crc.to_le_bytes());
            at += count;
            n += 1;
        }
    }
    let kib = (total * disk.block as u64) >> 10;
    if sums[0] == sums[1] {
        let sum = nacre_gpt::crc32(&sums[0]);
        say!("port {}: the first {kib} KiB read twice are the same, checksum {sum:08x}", disk.port);
    } else {
        say!("port {}: THE FIRST {kib} KiB READ TWICE DIFFER: the stick or the way to it gives wrong data", disk.port);
    }
}
