//! USB (`docs/design-usb.md` 3.2 and 4.2 (2), stages U4 and U5): the root task
//! claims a controller, starts `xhci` on it and reads the device list. A stick
//! on the port it names is bound and read (`usbdisk`); nothing on another port
//! is driven. Both programs are supervised (stage U6, `usbsupervise.rs`).
//!
//! A keyboard on the port the boot options name (`usb-keyboard=`, stage U9)
//! is bound to `usbkbd`, which types into the console (`usbkbd.rs`).
//!
//! The claim and the supervision are apart: in the USB kernels one root task
//! does both ([`run`]); in the kernel `full` the root task claims ([`claim`])
//! and a second copy of its program supervises ([`serve`]), so that the root
//! task is free for the disk (`docs/design-one-kernel.md` 2).

// The `usb-report` kernel has the claim and the calls, and not the list that
// the supervision prints.
#![cfg_attr(feature = "usb-report", allow(dead_code, unused_imports))]

use abi::dma::quality::{CONFINED, TRUSTED, WEAKER};
use nacre_supervise::usbstick::LostSlots;
use user::link::usb::{verdict, Record, BIT_CALL, END, LIST, OK};
use user::rights::SIGNAL;
use user::sync::Mutex;
use user::{call, clock, create_notification, delete, derive, device_memory, println, signal, Message, BUDGET};

use super::Boot;

// The `usb-report` kernel looks at an ordinary stick (`usblook.rs`) and has
// no supervision and no test of the disk.
#[cfg_attr(feature = "usb-report", allow(dead_code))]
#[path = "usbdisk.rs"]
mod disk;
#[cfg(feature = "usb-report")]
#[path = "usblook.rs"]
mod report;
// `usbdisk.rs` names it; the look starts no `usbfat`.
#[cfg_attr(feature = "usb-report", allow(dead_code))]
#[cfg_attr(all(feature = "usb-write", not(feature = "usb-write-test")), path = "usbsaver.rs")]
#[cfg_attr(not(all(feature = "usb-write", not(feature = "usb-write-test"))), path = "usbreader.rs")]
mod saver;
#[cfg(not(feature = "usb-report"))]
#[path = "usbask.rs"]
mod ask;
#[path = "usbkbd.rs"]
mod kbd;
#[cfg(not(feature = "usb-report"))]
#[path = "usbnetlink.rs"]
mod netlink;
#[cfg(not(feature = "usb-report"))]
#[path = "usbsupervise.rs"]
mod supervise;
#[cfg(not(feature = "usb-report"))]
#[cfg_attr(feature = "usb-crash-test", path = "usbtest.rs")]
#[cfg_attr(not(feature = "usb-crash-test"), path = "usbnotest.rs")]
mod test;

#[cfg(feature = "usb-report-test")]
pub(super) use saver::{sender, SENDER};

/// A serial bus controller for USB with the xHCI programming interface.
const CLASS: u32 = 0x0c_0330;
/// The most pages of a controller's BAR: 1 MiB.
const BAR_PAGES_MOST: usize = 256;
/// What the shell is told of the stick that is served, when it asks for the way to it (`docs/plan-more-programs.md` 5.2).
#[cfg_attr(feature = "usb-report", allow(dead_code))]
#[derive(Clone, Copy)]
pub(super) enum Served {
    /// There is none, or none that is read now.
    None,
    /// Its reader has not said yet what it holds: the question waits.
    Later,
    /// Its reader, with the capability to call it.
    Reader(u64),
    /// A Pearl volume, with the capability the shell's grants on its file service come from.
    Pearl(u64),
    /// A Pearl partition that is not served, and why.
    Refused(nacre_stick::Status),
}

/// `xhci`'s budget: its image, its stack, 672 KiB of rings and contexts, up to
/// 4 MiB of scratchpads, the sessions' pools (256 KiB each, and those of an
/// ended one that its class driver still holds) and the tables for all of it.
const XHCI_PAGES: usize = 2560;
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
static LISTS: Mutex<Store> =
    Mutex::new(Store { lists: Lists { printed: [[0; 4]; RECORDS], read: [[0; 4]; RECORDS] }, lost: LostSlots::NEW });

/// What the supervisor keeps that is too large for the stack.
struct Store {
    lists: Lists,
    /// Slots that could not be disabled, by port.
    lost: LostSlots,
}

struct Lists {
    printed: [[u64; 4]; RECORDS],
    read: [[u64; 4]; RECORDS],
}

/// Whether a controller with this mark is one to drive: confined, and not
/// trusted in place of that.
fn confined(quality: u64) -> bool {
    quality & TRUSTED == 0 && quality & CONFINED != 0
}

/// A controller this task has claimed.
struct Claimed {
    function: u64,
    memory: u64,
    pages: usize,
    #[cfg_attr(not(feature = "usb-report"), allow(dead_code))]
    address: u32,
}

/// The first controller that the rule hands out, confined.
#[cfg(not(feature = "usb-report"))]
pub fn claim(control: u64) -> Result<(u64, u64, usize), &'static str> {
    let c = claim_next(control, &mut 0)?.ok_or("no USB controller that may be handed out")?;
    Ok((c.function, c.memory, c.pages))
}

/// The next controller to claim at or after the `from`-th function, and
/// `from` moved past it; `None` if there is none.
fn claim_next(control: u64, from: &mut usize) -> Result<Option<Claimed>, &'static str> {
    loop {
        let at = *from;
        let Some(function) = user::pci_info(control, at, 0).map_err(|_| "no device control")? else {
            return Ok(None);
        };
        *from += 1;
        if function.class != CLASS {
            continue;
        }
        let a = function.address;
        let (bus, device, number) = (a >> 8 & 0xff, a >> 3 & 31, a & 7);
        let mark = function.quality & (CONFINED | WEAKER | TRUSTED);
        // The report keeps the lines that start `usbr:`.
        let lead = if cfg!(feature = "usb-report") { "usbr:" } else { "root: usb:" };
        if function.reason == abi::dma::reason::HELD_OFF {
            // In `full` the network's card is claimed first
            // (`docs/design-shared-groups.md` 5.5).
            println!(
                "root: usb: controller {bus:02x}:{device:02x}.{number} is switched off: it shares its group with a \
                 function claimed before, as the network's card is; left alone"
            );
            continue;
        }
        if function.reason != 0 {
            println!("root: usb: controller {bus:02x}:{device:02x}.{number} is refused by the kernel; left alone");
            continue;
        }
        if !confined(mark) {
            println!("root: usb: controller {bus:02x}:{device:02x}.{number} is not confined; left alone");
            continue;
        }
        // `xhci` may take a controller that shares its group (`SHARED`): the
        // functions that share it are switched off for the boot.
        if cfg!(feature = "usb-report") {
            println!("usbr: stage: controller {bus:02x}:{device:02x}.{number}: claiming it");
        }
        let Ok((function_cap, claimed)) = user::pci_claim_shared(control, a) else {
            #[cfg(feature = "usb-report")]
            report::note(format_args!("controller {bus:02x}:{device:02x}.{number} could not be claimed"));
            #[cfg(not(feature = "usb-report"))]
            println!("{lead} controller {bus:02x}:{device:02x}.{number} could not be claimed");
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
            Ok(Claimed { function: function_cap, memory, pages, address: a })
        })();
        if let Err(what) = &handed {
            #[cfg(feature = "usb-report")]
            report::note(format_args!("controller {bus:02x}:{device:02x}.{number} could not be looked at: {what}"));
            let _ = delete(function_cap);
        }
        return handed.map(Some);
    }
}

/// Whether a program has ended.
#[cfg(feature = "usb-report")]
fn ended(domain: u64) -> bool {
    user::domain_info(domain).map_or(true, |i| i.state == abi::domain::state::ENDED)
}

/// Looks at the controller and the first stick, and says what it saw.
/// The kernels `nvme-save` and `rt-report`: their report is made before the
/// look.
#[cfg(feature = "collected")]
pub fn collect_first(boot: &mut Boot) {
    report::collect_first(boot);
}

#[cfg(feature = "usb-report")]
pub fn run(boot: &Boot, control: u64) -> Result<(), &'static str> {
    report::run(boot, control);
    Ok(())
}

/// Whether the boot options leave the controller alone, and says so: then
/// nothing is claimed.
#[cfg(not(feature = "usb-report"))]
pub fn off(boot: &Boot) -> bool {
    let off = nacre_usb::options::parse(boot.image("options")).off;
    if off {
        println!("root: usb: off, as the boot options say");
    }
    off
}

/// Whether there is a controller that [`claim`] would take.
pub fn there(control: u64) -> bool {
    (0..)
        .map_while(|at| user::pci_info(control, at, 0).ok().flatten())
        .any(|f| f.class == CLASS && f.reason == 0 && confined(f.quality & (CONFINED | WEAKER | TRUSTED)))
}

/// Claims a controller and supervises it, with no console to type into;
/// returns when USB is given up.
#[cfg(not(feature = "usb-report"))]
pub fn run(boot: &Boot, control: u64) -> Result<(), &'static str> {
    if off(boot) {
        return Ok(());
    }
    // The function and its BAR stay with the root task for the whole boot
    // (design 3.2).
    let (function, memory, pages) = claim(control)?;
    // Nothing here uses these again, and the root task's slots are few:
    // a kernel with a `usbfat` needs the places.
    #[cfg(all(feature = "usb-write", not(feature = "usb-write-test")))]
    for slot in [control, abi::boot::ENTROPY_SLOT as u64, abi::boot::CLOCK_SLOT as u64] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    serve(boot, function, memory, pages, None, None, false, false)
}

/// Starts `xhci` on a controller that was claimed and supervises it and the
/// class drivers; returns when USB is given up. `console`: the console's
/// endpoint with the badge that may send `KEYS`, if a keyboard may type.
/// `typing`: there is a shell to type into, so that a keyboard which types
/// nothing is said. `network`: the network's supervisor is at the other end of
/// the link, for the adapter `usb-net=` names. `pointer`: the console's
/// endpoint with the badge that may send `POINTER`, if a mouse may move it.
#[cfg(not(feature = "usb-report"))]
#[allow(clippy::too_many_arguments)]
pub fn serve(
    boot: &Boot,
    function: u64,
    memory: u64,
    pages: usize,
    console: Option<u64>,
    pointer: Option<u64>,
    typing: bool,
    network: bool,
) -> Result<(), &'static str> {
    let options = nacre_usb::options::parse(boot.image("options"));
    #[cfg_attr(not(feature = "usb-crash-test"), allow(unused_mut))]
    let mut keyboard = match (options.keyboard, console) {
        (Ok(Some(port)), Some(console)) => Some(kbd::KeyboardPort::new(port.word(), console, false)?),
        (Err(refused), console) => {
            println!("root: usb: {}", refused.sentence());
            console.map(|console| kbd::KeyboardPort::new(0, console, false)).transpose()?
        }
        (Ok(Some(_)), None) => {
            println!("root: usb: usb-keyboard= is given, but there is no shell here to type into");
            None
        }
        // None is named: one on any port may still be taken (`usbask.rs`).
        (Ok(None), console) => console.map(|console| kbd::KeyboardPort::new(0, console, false)).transpose()?,
    };
    // Test only: this program ends once the keyboard types, and what it
    // started is to run on.
    #[cfg(feature = "usb-crash-test")]
    if let Some(keyboard) = &mut keyboard {
        keyboard.ends_when_typing =
            boot.image("options").split(u8::is_ascii_whitespace).any(|word| word == b"usbroot-ends");
    }
    // The mouse's port, by the same rule; a kernel with no `usbmouse` says
    // nothing of one.
    let mouse = match (options.mouse, pointer) {
        (Ok(Some(port)), Some(console)) => Some(kbd::KeyboardPort::new(port.word(), console, true)?),
        (Err(refused), Some(console)) => {
            println!("root: usb: {}", refused.sentence());
            Some(kbd::KeyboardPort::new(0, console, true)?)
        }
        (Ok(Some(_)), None) if typing => {
            println!("root: usb: usb-mouse= is given, but this kernel has no USB mouse");
            None
        }
        (Ok(None), Some(console)) => Some(kbd::KeyboardPort::new(0, console, true)?),
        _ => None,
    };
    let adapter = match options.net {
        Ok(Some(port)) if network => netlink::NetLink::new(port.word()),
        _ => None,
    };
    #[cfg(feature = "usb-crash-test")]
    let adapter = adapter.map(|mut adapter| {
        adapter.slow = boot.image("options").split(u8::is_ascii_whitespace).any(|word| word == b"usbroot-slow-bind");
        adapter
    });
    let wake = create_notification(BUDGET).map_err(|_| "no notification")?;
    LISTS.with(wake, |Store { lists, lost }| {
        supervise::run(boot, function, memory, pages, lists, lost, keyboard, mouse, typing, adapter)
    })
}

/// The calls to `xhci`.
struct Xhci {
    service: u64,
    /// `xhci`'s notification, to make a doorbell from: a class driver's, and
    /// this program's own for the length of each call, which keeps a place of
    /// its table free (`docs/design-one-kernel.md` 10.4).
    bell: u64,
    /// Where `usbdisk` and `usbkbd` say that they are alive, a bit each.
    alive: u64,
}

impl Xhci {
    /// Rings `xhci` for the unbadged calls.
    fn ring(&self) -> Result<(), &'static str> {
        let doorbell = derive(self.bell, SIGNAL, BIT_CALL).map_err(|_| "no doorbell")?;
        let rung = signal(doorbell).map_err(|_| "could not ring xhci");
        delete(doorbell).map_err(|_| "could not delete")?;
        rung
    }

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
            self.ring()?;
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
    /// The ports that are off, as `xhci` said with the end of the list.
    off: u64,
    /// The ports whose slot could not be disabled, said with the end of the
    /// list by an `xhci` that is about to end.
    lost: u64,
    /// There is a console: a keyboard that types nothing is said.
    typing: bool,
    /// The kernel carries `usbmouse`.
    mice: bool,
    /// The kernel carries `usbdisk`.
    disks: bool,
    /// A stick on any port is served, one at a time, but for this one, the
    /// keyboard's (0: none is named). `None`: the named port's alone.
    any: Option<u32>,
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
                    if answer.label == END {
                        self.off = answer.words[0];
                        self.lost = answer.words[1];
                    }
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
                println!("root: usb: port {} device {}: gone", old.path(), old.generation);
            }
        }
        for n in 0..count {
            let record = Record::from_words(self.lists.read[n]);
            if !has(&self.lists.printed[..self.count], record.generation) && self.line() {
                print(&record);
                if record.verdict == verdict::STORAGE && !self.disks {
                    println!("root: usb: port {}: a stick; this kernel serves none", record.path());
                } else if record.verdict == verdict::STORAGE {
                    let at = record.place();
                    match self.any {
                        None if at != u32::from(disk::DISK_PORT) => println!(
                            "root: usb: port {}: a stick on a port that is not named; never driven",
                            record.path()
                        ),
                        Some(keyboard) if at == keyboard => {
                            println!("root: usb: port {}: a stick on the keyboard's port; never driven", record.path())
                        }
                        Some(keyboard)
                            if (self.lists.read[..count].iter().map(|&w| Record::from_words(w)).enumerate().any(
                                |(m, other)| {
                                    other.verdict == verdict::STORAGE
                                        && other.place() != keyboard
                                        && other.generation != record.generation
                                        && (has(&self.lists.printed[..self.count], other.generation) || m < n)
                                },
                            )) =>
                        {
                            println!(
                                "root: usb: port {}: a second stick; it waits until the first is taken out",
                                record.path()
                            );
                        }
                        _ => {}
                    }
                }
                let unnamed = matches!(
                    record.verdict,
                    verdict::PORT_NOT_NAMED | verdict::UNNAMED_KEYBOARD | verdict::UNNAMED_MOUSE
                );
                if self.typing && matches!(record.verdict, verdict::UNNAMED_ECM | verdict::UNNAMED_NCM) {
                    println!(
                        "root: usb: port {0}: a network adapter on a port that is not named \
                         (usb-net={0} in the boot options names it)",
                        record.path()
                    );
                } else if unnamed && self.typing && self.mice {
                    // Short, and said last: the strip under the screen is all a person has to read it from.
                    println!(
                        "root: usb: port {0} is not named (usb-mouse={0} or usb-keyboard={0} would name it)",
                        record.path()
                    );
                } else if unnamed && self.typing {
                    println!(
                        "root: usb: port {0}: a keyboard or adapter on a port that is not named \
                         (usb-keyboard={0} in the boot options names a keyboard's port)",
                        record.path()
                    );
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
        verdict::PORT_NOT_NAMED | verdict::UNNAMED_KEYBOARD | verdict::UNNAMED_MOUSE => "port not named, listed only",
        verdict::MOUSE => "mouse, bound",
        verdict::SECOND => "second of its kind, listed only",
        verdict::PART => "part of the adapter",
        verdict::UNNAMED_ECM => "CDC-ECM adapter, port not named, listed only",
        verdict::UNNAMED_NCM => "CDC-NCM adapter, port not named, listed only",
        verdict::ADAPTERS_PORT => "kept for a network adapter",
        _ => "unknown verdict",
    };
    println!(
        "root: usb: port {} device {}: {speed} speed, {:04x}:{:04x} class {:02x}/{:02x}/{:02x} configuration {} \
         interface {}: {what} ({} descriptor faults)",
        r.path(), r.generation, r.vendor, r.product, r.class[0], r.class[1], r.class[2], r.configuration, r.interface,
        r.faults
    );
}
