//! USB (`docs/design-usb.md` 3.2 and 4.2 (2), stages U4 and U5): the root task
//! claims a controller, starts `xhci` on it and reads the device list. A stick
//! on the port it names is bound and read (`usbdisk`); nothing on another port
//! is driven. A restart comes with stage U6.

use abi::dma::quality::{CONFINED, TRUSTED, WEAKER};
use user::link::usb::{
    verdict, Record, BAR, BELL, BIT_CALL, BIT_CHANGED, BIT_ENDED, CHANGED, END, FUNCTION, LIST, OK, SERVICE, STATS,
};
use user::rights::{CONTROL, READ, RECEIVE, SIGNAL, WAIT, WRITE};
use user::spawn::DEEP_STACK_PAGES;
use user::sync::Mutex;
use user::{
    call, clock, create_endpoint, create_notification, delete, derive, device_memory, domain_end, domain_notify, println, signal,
    wait_until, Message, BUDGET, NEVER,
};

use super::{give, start_on, Boot};

#[path = "usbdisk.rs"]
mod disk;

/// A serial bus controller for USB with the xHCI programming interface.
const CLASS: u32 = 0x0c_0330;
/// The most pages of a controller's BAR: 1 MiB.
const BAR_PAGES_MOST: usize = 256;
/// `xhci`'s budget: its image, its stack, 672 KiB of rings and contexts, up to
/// 4 MiB of scratchpads and the tables for all of it.
const XHCI_PAGES: usize = 2048;
/// How long a call to `xhci` may take (6.3).
const CALL_NS: u64 = 2_000_000_000;
/// The list has settled when it has not changed for this long, and `xhci`'s
/// idleness is then measured for as long again.
const QUIET_NS: u64 = 1_000_000_000;
/// A list that has never been signalled is asked for after this long, so that
/// no device is told from no answer.
const FIRST_NS: u64 = 10_000_000_000;
/// Records kept of the list: 16 devices of 8 interfaces.
const RECORDS: usize = 16 * 8;
/// Lines of the list, in each minute: a device that comes and goes is turned
/// off by `xhci`, but every port may have one.
const LINES: u32 = 64;
const LINES_NS: u64 = 60_000_000_000;

/// The list as it was last printed and the one being read, as `LIST` answers
/// them: 8 KiB, not on the stack.
static LISTS: Mutex<Lists> = Mutex::new(Lists { printed: [[0; 4]; RECORDS], read: [[0; 4]; RECORDS] });

struct Lists {
    printed: [[u64; 4]; RECORDS],
    read: [[u64; 4]; RECORDS],
}

/// The first controller that the rule hands out, confined.
fn claim(control: u64) -> Result<(u64, u64, usize), &'static str> {
    let mut index = 0;
    loop {
        let function = user::pci_info(control, index, 0)
            .map_err(|_| "no device control")?
            .ok_or("no USB controller that may be handed out")?;
        let at = index;
        index += 1;
        if function.class != CLASS {
            continue;
        }
        let a = function.address;
        let (bus, device, number) = (a >> 8 & 0xff, a >> 3 & 31, a & 7);
        let mark = function.quality & (CONFINED | WEAKER | TRUSTED);
        if mark & TRUSTED != 0 || mark & CONFINED == 0 {
            println!("root: usb: controller {bus:02x}:{device:02x}.{number} is not confined; left alone");
            continue;
        }
        let Ok((function_cap, claimed)) = user::pci_claim(control, a) else {
            println!("root: usb: controller {bus:02x}:{device:02x}.{number} could not be claimed");
            continue;
        };
        // From here the function is spent if anything fails: say so and stop.
        let handed = (|| {
            if claimed & (CONFINED | WEAKER | TRUSTED) != mark {
                return Err("the controller's mark changed at the claim");
            }
            let (base, pages) = match user::pci_info(control, at, 0) {
                Ok(Some(info)) => info.bar,
                _ => return Err("the controller lost its function"),
            };
            if base == 0 || pages == 0 || pages > BAR_PAGES_MOST {
                return Err("the controller's first BAR is not memory of 1 MiB at most");
            }
            let memory = device_memory(control, base, pages).map_err(|_| "the controller's BAR could not be taken")?;
            println!(
                "root: usb: controller {bus:02x}:{device:02x}.{number} {:04x}:{:04x} claimed, BAR {} KiB",
                function.vendor,
                function.device,
                pages * 4
            );
            Ok((function_cap, memory, pages))
        })();
        if handed.is_err() {
            let _ = delete(function_cap);
        }
        return handed;
    }
}

/// Starts `xhci` and follows its device list until it ends.
pub fn run(boot: &Boot, control: u64) -> Result<(), &'static str> {
    // The function and its BAR stay with the root task for the whole boot
    // (design 3.2).
    let (function, memory, pages) = claim(control)?;
    let service = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let bell = create_notification(BUDGET).map_err(|_| "no notification")?;
    let changed = create_notification(BUDGET).map_err(|_| "no notification")?;
    let doorbell = derive(bell, SIGNAL, BIT_CALL).map_err(|_| "no doorbell")?;
    let tell = derive(changed, SIGNAL, BIT_CHANGED).map_err(|_| "no signal")?;
    let gives = [
        give(function, FUNCTION, CONTROL, 0),
        give(memory, BAR, READ | WRITE, 0),
        give(service, SERVICE, RECEIVE, 0),
        give(bell, BELL, SIGNAL | WAIT, 0),
        give(tell, CHANGED, SIGNAL, 0),
    ];
    let wake = create_notification(BUDGET).map_err(|_| "no notification")?;
    let child = start_on(boot, "xhci", pages as u64, &gives, XHCI_PAGES, DEEP_STACK_PAGES, &mut |_| {})
        .ok_or("xhci did not start")?;
    let _ = delete(tell);
    let xhci = Xhci { service, doorbell, bell };
    let result = domain_notify(child, changed, BIT_ENDED)
        .map_err(|_| "could not ask to be told of xhci's end")
        .and_then(|()| LISTS.with(wake, |lists| follow(boot, &xhci, changed, lists)));
    // Given up: `xhci` does not keep the controller. A restart comes with U6.
    let _ = domain_end(child);
    result
}

/// Follows the device list; returns only when `xhci` is given up.
fn follow(boot: &Boot, xhci: &Xhci, changed: u64, lists: &mut Lists) -> Result<(), &'static str> {
    let mut listed = List { lists, count: 0, since: clock(), lines: 0 };
    let mut deadline = clock().saturating_add(FIRST_NS);
    // Whether the last reading was of one list; and, while the idleness of
    // `xhci` is measured, what it said when the measurement began.
    let mut whole = false;
    let mut before: Option<([u64; 4], u64)> = None;
    // The stick that is served, and whether one has been.
    let mut served: Option<disk::Running> = None;
    let mut tested = false;
    loop {
        let bits = match wait_until(changed, 0, deadline) {
            Ok(bits) => Some(bits),
            Err(user::Error::TimedOut) => None,
            Err(_) => return Err("could not wait for the list"),
        };
        if bits.is_some_and(|bits| bits & BIT_ENDED != 0) {
            return Err("xhci ended");
        }
        if bits.is_none() && whole {
            // Nothing changed for a while: how idle is `xhci`?
            let Some((then, from)) = before.take() else {
                before = Some((xhci.call(STATS, 0)?.words, clock()));
                deadline = clock().saturating_add(QUIET_NS);
                continue;
            };
            let [wakes, busy, faults, left_out] = xhci.call(STATS, 0)?.words;
            println!(
                "root: usb: {} devices; xhci idle: woke {} times, {} us awake in {} ms; {faults} DMA faults, \
                 {left_out} lines left out",
                listed.devices(),
                wakes.wrapping_sub(then[0]),
                busy.wrapping_sub(then[1]) / 1000,
                (clock() - from) / 1_000_000
            );
            deadline = NEVER;
            continue;
        }
        before = None;
        whole = listed.refresh(xhci)?;
        if whole {
            let records = &listed.lists.printed[..listed.count];
            if let Some(running) = served.take_if(|r| !has(records, r.generation)) {
                disk::left(xhci, running)?;
            }
            let there = records.iter().map(|&w| Record::from_words(w));
            if !tested && there.into_iter().any(|r| r.port == disk::DISK_PORT && r.verdict == verdict::STORAGE) {
                tested = true;
                served = disk::test(boot, xhci)?;
            }
        }
        deadline = clock().saturating_add(QUIET_NS);
    }
}

/// The calls to `xhci`.
struct Xhci {
    service: u64,
    doorbell: u64,
    /// `xhci`'s notification, to make a class driver's doorbell from.
    bell: u64,
}

impl Xhci {
    /// `xhci` sleeps on a notification: it is told that a call follows.
    fn call(&self, label: u32, word: u64) -> Result<Message, &'static str> {
        let answer = self.call3(label, [word, 0, 0])?;
        if answer.label == OK || (label == LIST && answer.label == END) {
            Ok(answer)
        } else {
            Err("xhci refused a call")
        }
    }

    /// A call with up to three words, whatever it is answered with.
    fn call3(&self, label: u32, words: [u64; 3]) -> Result<Message, &'static str> {
        let ask = || {
            signal(self.doorbell).map_err(|_| "could not ring xhci")?;
            Ok::<_, &'static str>(call(
                self.service,
                &Message::new(label, [words[0], words[1], words[2], 0]),
                0,
                clock().saturating_add(CALL_NS),
            ))
        };
        // Once more after a time-out: this program may have been the slow one.
        let answer = match ask()? {
            Err(user::Error::TimedOut) => ask()?,
            answer => answer,
        }
        .map_err(|_| "xhci does not answer")?;
        Ok(answer)
    }
}

/// The list as it was last printed.
struct List<'a> {
    lists: &'a mut Lists,
    count: usize,
    since: u64,
    lines: u32,
}

/// Whether no record before the `n`-th is of its device.
fn first(records: &[[u64; 4]], n: usize) -> bool {
    let generation = Record::from_words(records[n]).generation;
    records[..n].iter().all(|&words| Record::from_words(words).generation != generation)
}

/// Whether a record of the device `generation` is among `records`.
fn has(records: &[[u64; 4]], generation: u32) -> bool {
    records.iter().any(|&words| Record::from_words(words).generation == generation)
}

impl List<'_> {
    fn devices(&self) -> usize {
        let records = &self.lists.printed[..self.count];
        (0..records.len()).filter(|&n| first(records, n)).count()
    }

    /// Whether another line may be printed.
    fn line(&mut self) -> bool {
        if clock().saturating_sub(self.since) >= LINES_NS {
            self.since = clock();
            self.lines = 0;
        }
        self.lines += 1;
        if self.lines == LINES + 1 {
            println!("root: usb: the list changes too often; some of it is not printed");
        }
        self.lines <= LINES
    }

    /// Reads the list again and prints what came and went. `false`: it
    /// changed under every reading, and what was printed stays.
    fn refresh(&mut self, xhci: &Xhci) -> Result<bool, &'static str> {
        let mut count = 0;
        let mut whole = false;
        // A list that changes under the reading is read again, a few times.
        for _ in 0..4 {
            count = 0;
            let mut sequence = None;
            whole = loop {
                let answer = xhci.call(LIST, count as u64)?;
                let at = answer.words[2];
                if *sequence.get_or_insert(at) != at {
                    break false;
                }
                if answer.label == END || count == RECORDS {
                    break true;
                }
                self.lists.read[count] = answer.words;
                count += 1;
            };
            if whole {
                break;
            }
        }
        if !whole {
            return Ok(false);
        }
        if count == RECORDS && self.line() {
            println!("root: usb: the list may be longer than the {RECORDS} records read; the rest is not shown");
        }
        for n in 0..self.count {
            let old = Record::from_words(self.lists.printed[n]);
            if first(&self.lists.printed, n) && !has(&self.lists.read[..count], old.generation) && self.line() {
                println!("root: usb: port {} device {}: gone", old.port, old.generation);
            }
        }
        for n in 0..count {
            let record = Record::from_words(self.lists.read[n]);
            if !has(&self.lists.printed[..self.count], record.generation) && self.line() {
                print(&record);
                if record.verdict == verdict::STORAGE && record.port != disk::DISK_PORT {
                    println!("root: usb: port {}: a stick on a port that is not named; never driven", record.port);
                }
            }
        }
        if count == 0 && self.line() {
            println!("root: usb: no devices");
        }
        self.lists.printed[..count].copy_from_slice(&self.lists.read[..count]);
        self.count = count;
        Ok(true)
    }
}

/// One line for one interface. Everything in it is a number or a text of this
/// program's.
fn print(r: &Record) {
    let speed = match r.speed {
        1 => "low",
        2 => "full",
        3 => "high",
        4 => "SuperSpeed",
        _ => "unknown",
    };
    let what = match r.verdict {
        verdict::NONE => "no interface, listed only",
        verdict::STORAGE => "storage, bound",
        verdict::KEYBOARD => "keyboard, bound",
        verdict::ECM => "CDC-ECM adapter, bound",
        verdict::NCM => "CDC-NCM adapter, bound",
        verdict::HUB => "hub, bound",
        verdict::NOT_SERVED => "not served, listed only",
        verdict::PORT_NOT_NAMED => "port not named, listed only",
        verdict::SECOND => "second of its kind, listed only",
        verdict::PART => "part of the adapter",
        _ => "unknown verdict",
    };
    println!(
        "root: usb: port {} device {}: {speed} speed, {:04x}:{:04x} class {:02x}/{:02x}/{:02x} configuration {} \
         interface {}: {what} ({} descriptor faults)",
        r.port, r.generation, r.vendor, r.product, r.class[0], r.class[1], r.class[2], r.configuration, r.interface,
        r.faults
    );
}
