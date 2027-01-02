//! The root task: the one program the kernel starts (docs/domains.md, "Root
//! task"). It holds the embedded images, the device control and a budget of all
//! free memory. It first checks that it can lend a child an endpoint, take it
//! back and end it, then that destroying the budget of a child that will not
//! exit ends it and gives the pages back, then runs the serial test driver to
//! its end, then starts every other program and wires them together, and exits.
#![no_std]
#![no_main]

use crate::spots::{SEED_AT, WRITE_CODE_AT, WRITE_MAILBOX_AT};
use core::cell::Cell;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};

use abi::boot::{CLOCK_SLOT, CONTROL_SLOT, ENTROPY_SLOT, INFO_SLOT, PRINT_SLOT, SEED_SLOT};
use user::boot::Boot;
use user::device_memory;
use user::link::lazy::{NOWHERE, PAGE_AT};
use user::link::lodger::{HELLO, LOAN, REPORT, TAKEN};
use user::link::{large, stubborn};
#[cfg(target_arch = "x86_64")]
use user::ports_create;
use user::rights::{ALL, CONTROL, EXECUTE, GRANT, READ, RECEIVE, SEND, SIGNAL, SPEND, WAIT, WRITE};
use user::spawn::{DEEP_STACK_PAGES, Give, Program, ROOT_STACK_PAGES, STACK_PAGES, spawn_then, spawn_with};
use user::{
    context_bind, context_set_reservation, create_context, wait_until,
    BUDGET, Error, Fault, Message, allocate, call, clock, create_endpoint, create_notification,
    create_reply, delete, derive, destroy, domain_create, domain_end, domain_give, domain_info, end_faulted_program,
    fault_handler,
    interrupt_create, map_into, println, receive, reply, resume, revoke, signal, split,
};

/// Pages each program may have the kernel use for it: 4 MiB.
const PAGES: usize = 1024;
/// The lodger's: far less.
const LODGER_PAGES: usize = 128;
/// How long the lodger has for each step, in nanoseconds.
const PATIENCE: u64 = 10_000_000_000;

/// How many clients of `echo` are started, which `echo` waits for: three
/// `client`s and the `threads` program, whose threads all call it.
const CLIENTS: u64 = 4;
/// Client n's badge is this plus n; `client` checks the server saw it.
const CLIENT_BADGE: u64 = 0xc11e_0000;
/// The highest priority `threads` may give its threads.
const PRIORITY_CEILING: u64 = 10;
/// The CPU share `threads` is given for its test of budgets
/// (`user::reserve`): half a core.
const THREADS_SHARE: u64 = 500_000;

user::program!(main);

/// The pages of this program's first stack: the kernel's first program has
/// 24 KiB, a supervisor it starts 64 KiB.
static STACK: AtomicU64 = AtomicU64::new(ROOT_STACK_PAGES);

/// The deepest this program's first stack has been at the places that check it (`check_stack`), in bytes.
static HIGH: AtomicU64 = AtomicU64::new(0);
/// Set in a kernel with no shell: the first depth, and each new kibibyte of depth above 8 KiB, is said, as [`say_stack`] says it, and the last line
/// is the boot's deepest.
static SAY_MARKS: AtomicBool = AtomicBool::new(false);
/// Set in the supervisors this program starts of itself (they have an argument, the first program has none): their stack lines
/// say so, so that a boot's check can tell whose line it is.
static SUPERVISOR: AtomicBool = AtomicBool::new(false);

fn whose() -> &'static str {
    if SUPERVISOR.load(Relaxed) { "supervisor stack" } else { "stack" }
}

/// Says, once, the deepest use of the stack so far (the matrix reads it: `root: stack: N of M bytes`). Called where the
/// shell starts, so that one line says it for a boot, not one per step.
fn say_stack() {
    // Measured here, not read from what the checks so far found: a boot that had not been checked yet said 0.
    let pages = STACK.load(Relaxed);
    let used = user::stack::used(pages);
    let deepest = HIGH.fetch_max(used, Relaxed).max(used);
    println!("root: {}: {deepest} of {} bytes used at the deepest so far", whose(), pages * 4096);
}

/// Says, once, that an eighth or less of this program's first stack was left
/// at the deepest, which fails a boot of the matrix before the stack is full.
#[inline(never)]
fn check_stack() {
    static SAID: AtomicBool = AtomicBool::new(false);
    let pages = STACK.load(Relaxed);
    let used = user::stack::used(pages);
    let before = HIGH.fetch_max(used, Relaxed);
    if SAY_MARKS.load(Relaxed) && (before == 0 || (used > 8192 && used / 1024 > before / 1024)) {
        println!("root: {}: {used} of {} bytes used at the deepest so far", whose(), pages * 4096);
    }
    if used > pages * 4096 * 7 / 8 && !SAID.swap(true, Relaxed) {
        println!("root: WRONG: {used} of {} bytes of the stack have been used", pages * 4096);
    }
}

/// The supervision of the storage pair (the driver and the file service).
#[path = "root/supervise_storage.rs"]
mod supervise_storage;

/// The test of the copying block session on a RAM disk.
#[cfg(feature = "ramdisk-test")]
#[path = "root/ramdisk.rs"]
mod ramdisk;

/// The supervision of `net` and `vnet` (stage N6, `docs/restart-n6.md`).
#[path = "root/netsup.rs"]
mod netsup;

/// The disk's file service's clock and boot identifier (`docs/design-time.md` 3).
#[path = "root/disktime.rs"]
mod disktime;

/// The write build's test of `usbfat` (`docs/design-usb.md` stage U8).
#[cfg(feature = "usb-write")]
#[path = "root/usbreport.rs"]
mod usbreport;
/// The USB controller and its device list (stage U4, `docs/design-usb.md`).
#[path = "root/usb.rs"]
mod usb;

/// Whether the programs it starts print as lines of their own, each tagged
/// with its name (`docs/design-write-capability.md`). Off in the test kernels,
/// whose programs have badge 0 and print untagged, as their matrix lines expect
/// (`^net: `); on in the kernels with the shell, where the matrix reads a tag
/// off a line of a program's shape (`untag`). A program holding a badged capability passes it on with that badge, so only
/// the first root task may turn this on.
static TAGGED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// The print capability, for a program that is to print through the kernel
/// (`call::PRINT`): the root task's own, passed on with `badge` if it has none.
/// A program the shell starts is given none, and prints through its console.
const fn printing(badge: u64) -> Give {
    give(abi::PRINT_SLOT as u64, abi::PRINT_SLOT as u64, WRITE, badge)
}

const fn give(from: u64, to: u64, rights: u64, badge: u64) -> Give {
    Give {
        from,
        to,
        rights,
        badge,
    }
}

/// Starts `name` with `capabilities`, and a budget of `pages` of this
/// program's in its budget slot. Returns the capability to its domain, or says
/// why it could not start and returns `None`.
fn start(
    boot: &Boot,
    name: &str,
    argument: u64,
    capabilities: &[Give],
    pages: usize,
) -> Option<u64> {
    start_then(boot, name, argument, capabilities, pages, &mut |_| {})
}

/// Destroys the budget in `budget`, and what it paid for, and lets go of the capability:
/// the pages and counts it took are back with root.
fn gone(budget: u64) {
    let _ = destroy(budget);
    let _ = delete(budget);
}

/// [`start`] for the file service on a partition, on a deeper stack, with its
/// budget kept: the child and the budget.
fn start_files_kept(boot: &Boot, argument: u64, capabilities: &[Give]) -> Option<(u64, u64)> {
    start_on_kept(boot, "files", argument, capabilities, files_pages(), DEEP_STACK_PAGES, &mut |_| {})
}

/// [`start`] for the file service on a partition, on a deeper stack.
fn start_files(boot: &Boot, argument: u64, capabilities: &[Give]) -> Option<u64> {
    start_on(boot, "files", argument, capabilities, files_pages(), DEEP_STACK_PAGES, &mut |_| {})
}

/// `start`, calling `ready` with the child before it runs.
fn start_then(
    boot: &Boot,
    name: &str,
    argument: u64,
    capabilities: &[Give],
    pages: usize,
    ready: &mut dyn FnMut(u64),
) -> Option<u64> {
    start_on(boot, name, argument, capabilities, pages, STACK_PAGES, ready)
}

fn start_on(
    boot: &Boot,
    name: &str,
    argument: u64,
    capabilities: &[Give],
    pages: usize,
    stack_pages: u64,
    ready: &mut dyn FnMut(u64),
) -> Option<u64> {
    let (child, budget) = start_on_kept(boot, name, argument, capabilities, pages, stack_pages, ready)?;
    // The child has its own capability to the budget.
    let _ = delete(budget);
    Some(child)
}

/// As [`start_on`], keeping the budget (with `DESTROY`) for a supervisor
/// that destroys it after the child has ended (`docs/design-restart.md` 6.1):
/// the child and its budget.
fn start_on_kept(
    boot: &Boot,
    name: &str,
    argument: u64,
    capabilities: &[Give],
    pages: usize,
    stack_pages: u64,
    ready: &mut dyn FnMut(u64),
) -> Option<(u64, u64)> {
    start_image_kept(boot.image(name), name, argument, capabilities, pages, stack_pages, false, ready)
}

/// [`start_on`], on a deep stack, for a program that starts programs itself
/// and so is handed a seed to place them with.
fn start_parent(boot: &Boot, name: &str, argument: u64, capabilities: &[Give], pages: usize) -> Option<u64> {
    let image = boot.image(name);
    let (child, budget) =
        start_image_kept(image, name, argument, capabilities, pages, DEEP_STACK_PAGES, true, &mut |_| {})?;
    let _ = delete(budget);
    Some(child)
}

/// What a program may take of the kernel's fixed tables when the default of
/// 1 domain, 4 threads and no DMA space is not enough: `[domains, threads,
/// DMA spaces]` (`docs/design-program-limits.md` 4). A supervisor's share covers
/// itself, its children and nothing for a restart: it destroys the old budget
/// before it starts the new one.
const SHARES: &[(&str, [u8; 3])] = &[
    ("console", [1, 3, 0]),
    // The screen program of a desktop (docs/design-ui.md 6.2).
    ("desk", [1, 3, 0]),
    // The text windows' program (docs/design-ui.md 5.3).
    ("term", [1, 2, 0]),
    // Itself, two programs of its own and the TLS helper, each with the default share.
    ("shell", SHELL_USB),
    ("block", [1, 3, 1]),
    ("nvme", [1, 3, 1]),
    ("files", [1, 4, 0]),
    // Itself, a card driver and `net`.
    ("netroot", [3, 10, 1]),
    ("vnet", [1, 3, 1]),
    ("usbnet", [1, 3, 1]),
    ("igb", [1, 3, 1]),
    ("net", [1, 3, 0]),
    // Itself, `xhci`, `usbkbd`, `usbdisk` and `usbread`.
    ("usbroot", [5, 20, 1]),
    ("xhci", [1, 4, 1]),
    ("usbdisk", [1, 4, 0]),
    ("usbkbd", [1, 4, 0]),
    ("usbmouse", [1, 4, 0]),
    ("usbread", [1, 4, 0]),
    // In `usbread`'s place while a file is saved, never beside it.
    #[cfg(feature = "stick-save")]
    ("usbput", [1, 4, 0]),
    // The storage manager of the first start.
    ("store", [1, 4, 0]),
];

/// The shell's share when `usbroot` runs: the shell runs two programs then
/// (`RUNNING_WITH_USB` in shell.rs), and the TLS helper.
const SHELL_USB: [u8; 3] = [4, 16, 0];
/// Without USB the shell runs eight programs (`RUNNING`): its own domain and
/// theirs, four threads each and four of its own (the last is the network time's).
const SHELL_ALONE: [u8; 3] = [9, 36, 0];
/// The same in a desktop, with the two threads that show the space (docs/design-ui.md 9e).
const SHELL_DESK: [u8; 3] = [9, 38, 0];
/// In a desktop with USB (`full-desk-usb`), which has no network and no stick (docs/design-ui.md 6.2, kernel B; D13): the shell runs five programs
/// (`RUNNING_DESK_USB` in shell.rs), and `usbroot` holds itself, `xhci`, `usbkbd` and `usbmouse`. With `desk`, `term`, the console, the disk's two
/// and this program that is all 16 domains. Of its own it has the six threads of [`SHELL_DESK`].
const SHELL_DESK_USB: [u8; 3] = [6, 26, 0];
const USBROOT_DESKTOP: [u8; 3] = [4, 15, 1];

/// Whether the shell has the USB share: set before it is started.
static SHELL_WITH_USB: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// Whether this is the root task itself and not a supervisor made of the same
/// program, and whether it has started everything of its first boot: before that
/// a share that cannot be set stops it, after it, it fails one start.
static ROOT_PROPER: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static BOOTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// What root keeps for itself: its own domain and three threads.
const ROOT_OWN: [u8; 3] = [1, 3, 0];
/// What root gives out at the top, once each: the programs it starts itself
/// (and the shell, whose share is by case).
const TOP: &[&str] = &["console", "files", "netroot"];
/// The same in a desktop kernel (`full-desk`), which has no network and no
/// USB and has the screen program (docs/design-ui.md 6.3, D13).
const TOP_DESKTOP: &[&str] = &["console", "files", "desk", "term"];
/// The disk drivers root starts and restarts, of which one runs at a time.
const DISK_DRIVERS: &[&str] = &["block", "nvme"];

const fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut at = 0;
    while at < a.len() {
        if a[at] != b[at] {
            return false;
        }
        at += 1;
    }
    true
}

const fn share_const(name: &str) -> [u8; 3] {
    let mut at = 0;
    while at < SHARES.len() {
        if same(SHARES[at].0, name) {
            return SHARES[at].1;
        }
        at += 1;
    }
    panic!("a program with no share")
}

/// The sum of root's own, the top-level shares, the shell's (`shell`), `usbroot`'s
/// if `usb`, and one disk driver, plus a reserve for one restart of the largest
/// thing root restarts (`files` or a disk driver) in threads and DMA spaces. None
/// in domains: a supervisor destroys the old budget, and its domain's count goes
/// back to root, before it starts the new one.
const fn top_total(shell: [u8; 3], usb: Option<[u8; 3]>, top: &[&str]) -> [u32; 3] {
    let mut sum = [ROOT_OWN[0] as u32, ROOT_OWN[1] as u32, ROOT_OWN[2] as u32];
    let mut reserve = [0u32; 3];
    let mut lane = 0;
    while lane < 3 {
        sum[lane] += shell[lane] as u32;
        if let Some(usb) = usb {
            sum[lane] += usb[lane] as u32;
        }
        let mut at = 0;
        while at < top.len() {
            sum[lane] += share_const(top[at])[lane] as u32;
            at += 1;
        }
        // One disk driver runs at a time: the largest.
        let (a, b) = (share_const(DISK_DRIVERS[0])[lane], share_const(DISK_DRIVERS[1])[lane]);
        sum[lane] += if a > b { a as u32 } else { b as u32 };
        let candidates = [share_const("files"), share_const(DISK_DRIVERS[0]), share_const(DISK_DRIVERS[1])];
        let mut k = 0;
        while k < candidates.len() {
            if candidates[k][lane] as u32 > reserve[lane] {
                reserve[lane] = candidates[k][lane] as u32;
            }
            k += 1;
        }
        lane += 1;
    }
    // No reserve of domains.
    [sum[0], sum[1] + reserve[1], sum[2] + reserve[2]]
}

/// The machine's tables: `abi::limits`, and `abi::dma::SPACES`.
const MACHINE: [u32; 3] = [abi::limits::DOMAINS as u32, abi::limits::THREADS as u32, abi::dma::SPACES as u32];
const _: () = {
    let mut with = 0;
    while with < 4 {
        let total = match with {
            0 => top_total(SHELL_ALONE, None, TOP),
            1 => top_total(SHELL_USB, Some(share_const("usbroot")), TOP),
            // The desktop: eight programs without USB and network.
            2 => top_total(SHELL_DESK, None, TOP_DESKTOP),
            // And five with a USB keyboard and mouse.
            _ => top_total(SHELL_DESK_USB, Some(USBROOT_DESKTOP), TOP_DESKTOP),
        };
        assert!(
            total[0] <= MACHINE[0] && total[1] <= MACHINE[1] && total[2] <= MACHINE[2],
            "root gives out more than the tables hold"
        );
        with += 1;
    }
    // A supervisor's children fit in its share: netroot has itself, a card
    // driver and `net`; usbroot itself, `xhci`, `usbkbd`, `usbdisk` and `usbread`.
    let net = share_const("netroot");
    // The largest of the card drivers.
    let mut card = share_const("vnet");
    let mut k = 0;
    while k < 3 {
        let (u, i) = (share_const("usbnet")[k], share_const("igb")[k]);
        card[k] = if card[k] > u { card[k] } else { u };
        card[k] = if card[k] > i { card[k] } else { i };
        k += 1;
    }
    let stack = share_const("net");
    assert!(1 + card[0] + stack[0] <= net[0]);
    assert!(3 + card[1] + stack[1] <= net[1]);
    assert!(card[2] <= net[2]);
    let usb = share_const("usbroot");
    let xhci = share_const("xhci");
    let disk = share_const("usbdisk");
    let (kbd, read) = (share_const("usbkbd"), share_const("usbread"));
    assert!(1 + xhci[0] + disk[0] + kbd[0] + read[0] <= usb[0]);
    assert!(3 + xhci[1] + disk[1] + kbd[1] + read[1] <= usb[1]);
    assert!(xhci[2] <= usb[2]);
    let mouse = share_const("usbmouse");
    assert!(1 + xhci[0] + kbd[0] + mouse[0] <= USBROOT_DESKTOP[0]);
    assert!(3 + xhci[1] + kbd[1] + mouse[1] <= USBROOT_DESKTOP[1]);
    assert!(xhci[2] <= USBROOT_DESKTOP[2]);
    assert!(SHELL_DESK_USB[0] >= 1 + 5 && SHELL_DESK_USB[1] >= 6 + 5 * 4);
    assert!(SHELL_DESK[0] >= 1 + 8 && SHELL_DESK[1] >= 6 + 8 * 4);
    // The first start of the file system, before the shell: the storage manager
    // takes what the shell will, and is gone before it (`virtio_steps`).
    let store = share_const("store");
    let mut k = 0;
    while k < 3 {
        assert!(store[k] <= SHELL_ALONE[k] && store[k] <= SHELL_USB[k]);
        k += 1;
    }
    // The shell: itself, its programs, and with USB the TLS helper.
    assert!(SHELL_ALONE[0] >= 1 + 8 && SHELL_ALONE[1] >= 4 + 8 * 4);
    assert!(SHELL_USB[0] >= 1 + 2 + 1 && SHELL_USB[1] >= 4 + 3 * 4);
};

/// The share of the program `name`, if it is not the default.
fn share_of(name: &str) -> Option<[u8; 3]> {
    if name == "shell" && !SHELL_WITH_USB.load(Relaxed) {
        return Some(if DESKTOP.load(Relaxed) { SHELL_DESK } else { SHELL_ALONE });
    }
    if DESKTOP.load(Relaxed) && name == "shell" {
        return Some(SHELL_DESK_USB);
    }
    if DESKTOP.load(Relaxed) && name == "usbroot" {
        return Some(USBROOT_DESKTOP);
    }
    SHARES.iter().find(|(known, _)| *known == name).map(|(_, counts)| *counts)
}

/// Whether the tables are the size this root was built for: said once.
fn tables_are_known() -> bool {
    static CHECKED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    if CHECKED.swap(true, Relaxed) {
        return true;
    }
    user::limits(BUDGET).is_ok_and(|now| now.total.map(u32::from) == MACHINE.map(|n| n.min(255)))
}

/// As [`start_on_kept`], for a program whose image has another name.
fn start_image_kept(
    image: &[u8],
    name: &str,
    argument: u64,
    capabilities: &[Give],
    pages: usize,
    stack_pages: u64,
    starts_programs: bool,
    ready: &mut dyn FnMut(u64),
) -> Option<(u64, u64)> {
    let budget = match split(BUDGET, pages) {
        Ok(slot) => slot,
        Err(error) => {
            println!("root: could not start {name}: no budget: {error:?}");
            return None;
        }
    };
    // What it may take of the kernel's fixed tables: the default (a domain, four
    // threads, no DMA space) unless it needs more (`docs/design-program-limits.md` 4).
    // A kernel without the shell copies its parent's counts to a budget split
    // off: `NOT_PERMITTED`, and there is no share to set (section 3).
    if let Some(counts) = share_of(name) {
        // A kernel that copies has a total as big as its parent's; one with the
        // shell cut the budget to at most the default.
        let copies = user::limits(budget).is_ok_and(|now| !(now.total[0] <= 1 && now.total[1] <= 4 && now.total[2] == 0));
        if !copies {
            let mut set = user::set_limits(budget, counts);
            if set.is_err() && name == "shell" {
                // A machine never stays without a shell for a limit: it starts with what is left.
                if let (Ok(mine), Ok(root)) = (user::limits(budget), user::limits(BUDGET)) {
                    let most: [u8; 3] = core::array::from_fn(|k| counts[k].min(mine.total[k].saturating_add(root.left[k])));
                    println!("root: WRONG, the shell's share {counts:?} does not fit: it gets {most:?}");
                    set = user::set_limits(budget, most);
                }
                if set.is_err() {
                    println!("root: WRONG, the shell starts with the default share of the fixed tables");
                    set = Ok(user::Limits { left: [0; 3], total: [0; 3] });
                }
            }
            if let Err(error) = set {
                // A share that cannot be set is a fault of the kernel's configuration
                // (the tables, or the sum of the shares): the boot does not go on
                // with it; a restart later is one start that failed.
                println!("root: WRONG, {name} has no share {counts:?} of the fixed tables: {error:?}");
                if ROOT_PROPER.load(Relaxed) && !BOOTED.load(Relaxed) {
                    panic!("root: {name} has no share of the fixed tables");
                }
                gone(budget);
                return None;
            }
        }
    }
    let mut gives = [give(budget, abi::BUDGET_SLOT as u64, SPEND, 0); abi::SLOTS];
    gives[..capabilities.len()].copy_from_slice(capabilities);
    // What it prints goes out as its own lines, tagged with its name, in a
    // kernel with the shell; in the others as it is, for the tests' scripts.
    let badge = if TAGGED.load(Relaxed) { abi::print::badge(name) } else { 0 };
    gives[capabilities.len() + 1] = printing(badge);
    let program = Program {
        name,
        image,
        argument,
        capabilities: &gives[..capabilities.len() + 2],
        starts_programs,
    };
    match spawn_with(&program, budget, stack_pages, ready) {
        Ok(spawned) => {
            let _ = delete(spawned.thread);
            Some((spawned.child, budget))
        }
        Err(failure) => {
            gone(budget);
            println!("root: could not start {name}: {failure:?}");
            None
        }
    }
}

/// Lends a child an endpoint, takes it back with `REVOKE`, and ends the child
/// with `DOMAIN_END`. Says what went wrong, if anything did.
fn lodger(boot: &Boot) -> Result<(), &'static str> {
    let loan = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let report = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
    // What the lodger gets is derived from `lent`, so revoking that takes it
    // back and leaves this program's own.
    let lent = derive(loan, SEND, 0).map_err(|_| "no derived capability")?;
    let capabilities = [give(lent, LOAN, SEND, 0), give(report, REPORT, SEND, 0)];
    let child = start(boot, "lodger", 0, &capabilities, LODGER_PAGES).ok_or("no lodger")?;
    let hear = |endpoint, label| {
        let got = receive(endpoint, answer, 0, clock() + PATIENCE);
        match got {
            Ok(got) if got.message.label == label => Ok(()),
            _ => Err("the lodger did not call"),
        }
    };
    hear(loan, HELLO)?;
    reply(answer, &Message::new(HELLO, [0; 4])).map_err(|_| "could not answer")?;
    if revoke(lent) != Ok(1) {
        return Err("the revoke did not take one capability");
    }
    hear(report, TAKEN)?;
    let running = domain_info(child).map_err(|_| "no information")?;
    if running.state != abi::domain::state::RUNNING || running.threads != 1 {
        return Err("the lodger was not running");
    }
    // Told of its end, once, instead of polling (`DOMAIN_NOTIFY`).
    let ended = create_notification(BUDGET).map_err(|_| "no notification")?;
    user::domain_notify(child, ended, 1).map_err(|_| "could not ask to be told")?;
    domain_end(child).map_err(|_| "could not end the lodger")?;
    if wait_until(ended, 0, clock() + PATIENCE) != Ok(1) {
        return Err("the lodger's end was not told");
    }
    let give_up = clock() + PATIENCE;
    let how = loop {
        let info = domain_info(child).map_err(|_| "no information")?;
        if info.state == abi::domain::state::ENDED {
            break info.how;
        }
        if clock() > give_up {
            return Err("the lodger did not end");
        }
        sleep_until(clock().saturating_add(1_000_000));
    };
    if how != abi::domain::how::ENDED || domain_end(child) != Err(Error::Gone) {
        return Err("the lodger did not end as ended by another");
    }
    // Not told twice; asking after the end is told at once.
    if wait_until(ended, 0, clock() + 1_000_000) != Err(Error::TimedOut) {
        return Err("the lodger's end was told twice");
    }
    user::domain_notify(child, ended, 2).map_err(|_| "could not ask after the end")?;
    if wait_until(ended, 0, clock() + PATIENCE) != Ok(2) {
        return Err("a late ask was not told");
    }
    for slot in [child, lent, loan, report, answer, ended] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    Ok(())
}

/// Starts `intruder` once for each register access the kernel refuses, one at a
/// time, until it says there is no more: each must end for its fault.
fn refused(boot: &Boot) -> Result<(), &'static str> {
    for number in 0.. {
        let (child, budget) = start_on_kept(boot, "intruder", number, &[], PAGES, STACK_PAGES, &mut |_| {})
            .ok_or("could not start an intruder")?;
        let ended = create_notification(BUDGET).map_err(|_| "no notification")?;
        user::domain_notify(child, ended, 1).map_err(|_| "could not ask to be told")?;
        if wait_until(ended, 0, clock() + PATIENCE) != Ok(1) {
            return Err("an intruder did not end");
        }
        let give_up = clock() + PATIENCE;
        let how = loop {
            let info = domain_info(child).map_err(|_| "no information")?;
            if info.state == abi::domain::state::ENDED {
                break info.how;
            }
            if clock() > give_up {
                return Err("an intruder did not end");
            }
            sleep_until(clock().saturating_add(1_000_000));
        };
        destroy(budget).map_err(|_| "could not destroy an intruder's budget")?;
        for slot in [child, budget, ended] {
            delete(slot).map_err(|_| "could not delete")?;
        }
        // It exits only past the last number, or where nothing refused it,
        // which it says itself.
        if how != abi::domain::how::FAULT {
            if number == 0 {
                return Err("the first access was not refused");
            }
            println!("root: intruders tried {number} register accesses");
            break;
        }
    }
    Ok(())
}

/// Puts more copies of a notification in an empty domain's table than one hold
/// of the kernel's lock deletes, and takes them all back with `REVOKE`
/// (docs/revocation.md): the walk is preempted and still gets them all.
fn many_copies() -> Result<(), &'static str> {
    const COPIES: u64 = 20;
    let notification = create_notification(BUDGET).map_err(|_| "no notification")?;
    let budget = split(BUDGET, 16).map_err(|_| "no budget")?;
    let child = domain_create(budget, "copies").map_err(|_| "no domain")?;
    for there in 0..COPIES {
        domain_give(child, notification, there, ALL, 0).map_err(|_| "no copy")?;
    }
    if revoke(notification) != Ok(COPIES) {
        return Err("the revoke did not take every copy");
    }
    signal(notification).map_err(|_| "the revoked capability went too")?;
    destroy(budget).map_err(|_| "could not destroy the domain's budget")?;
    for slot in [child, budget, notification] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    Ok(())
}

/// The most pages that can be split from `budget` now: what is left of it.
fn left(budget: u64) -> usize {
    let (mut can, mut cannot) = (0, 1 << 32);
    while cannot - can > 1 {
        let middle = can + (cannot - can) / 2;
        match split(budget, middle) {
            Ok(slot) => {
                let _ = delete(slot);
                can = middle;
            }
            Err(_) => cannot = middle,
        }
    }
    can
}

/// Starts `stubborn` on a budget of its own, which it takes from, and destroys
/// that budget (docs/teardown.md): the program ends, its capability to it here
/// is dead, and every page comes back.
fn stubborn(boot: &Boot) -> Result<(), &'static str> {
    const STUBBORN_PAGES: usize = 256;
    let report = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
    // A first split makes the root task's chunk for budgets, if it has none,
    // so that the two counts are of the same thing.
    let before = left(BUDGET);
    let budget = split(BUDGET, STUBBORN_PAGES).map_err(|_| "no budget")?;
    let capabilities = [
        give(report, stubborn::REPORT, SEND, 0),
        give(budget, abi::BUDGET_SLOT as u64, SPEND, 0),
        printing(0),
    ];
    let program = Program {
        name: "stubborn",
        image: boot.image("stubborn"),
        argument: 0,
        capabilities: &capabilities,
        starts_programs: false,
    };
    let spawned = spawn_then(&program, budget, &mut |_| {}).map_err(|_| "could not start it")?;
    let got = receive(report, answer, 0, clock() + PATIENCE);
    if !matches!(got, Ok(ref got) if got.message.label == stubborn::READY) {
        return Err("stubborn did not say it was ready");
    }
    destroy(budget).map_err(|_| "could not destroy its budget")?;
    if domain_info(spawned.child) != Err(Error::Gone) || destroy(budget) != Err(Error::Gone) {
        return Err("something of stubborn is left");
    }
    for slot in [spawned.child, spawned.thread, budget] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    let after = left(BUDGET);
    if after != before {
        println!("root: WRONG, {before} pages before stubborn, {after} after");
        return Err("pages did not come back");
    }
    println!("root: destroyed a child that would not exit; its {STUBBORN_PAGES} pages came back");
    for slot in [report, answer] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    Ok(())
}

/// The most page tables that filling `image`'s largest segment can cost the
/// parent: where the window is, and how many pages the segment has in memory.
fn window_tables(image: &[u8]) -> Result<u64, &'static str> {
    #[cfg(target_arch = "aarch64")]
    let machine = loader::machine::AARCH64;
    #[cfg(target_arch = "x86_64")]
    let machine = loader::machine::X86_64;
    let limits = loader::Limits::NACRE;
    let image = loader::parse(image, machine, &limits).map_err(|_| "not an image")?;
    let plan = loader::Plan::new(&image, loader::Stack::at_default(&limits, 1), &limits).map_err(|_| "no plan")?;
    let pages = plan.steps().map(|step| step.pages).max().unwrap_or(0);
    Ok(loader::place::new_tables(user::spawn::fill_address() as u64, pages))
}

/// Starts `large` on a budget that pays for one object of a quarter of the
/// machine's free memory, or of `LARGE_MOST` pages if that is less, and
/// little more (`docs/limits.md` 4.4 step 3), waits
/// while it makes, maps, shares and frees objects of that size, and then
/// destroys the budget under it, with such an object mapped and two threads
/// running: every page comes back.
fn large(boot: &Boot) -> Result<(), &'static str> {
    /// It clears a quarter of the machine three times, on an emulator.
    const LARGE_PATIENCE: u64 = 200_000_000_000;
    let report = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
    /// The most pages of the object: 1.14 GiB, which is past what a tree of
    /// two levels holds (260 608 pages), so a machine with 5 GiB or more has
    /// a tree of three. Not more, because every page the kernel clears is a
    /// page the host of an emulated machine must find, and the matrix runs
    /// several machines at once: a quarter of 16 GiB each was more than a
    /// 16 GiB host has. The kernel has no such limit; raise this to measure.
    const LARGE_MOST: usize = 300_000;
    let before = left(BUDGET);
    let pages = (before / 4).min(LARGE_MOST);
    let cost = abi::memory_cost(pages as u64).ok_or("too large")? as usize;
    // The program itself (its image has 3 MiB of zeroes: 768 pages and their
    // tree), and the page tables of two mappings of the object, one of them
    // in a child: one for every 512 pages and a few above.
    let budget_pages = cost + 2 * (pages / 512 + pages / (512 * 512) + 8) + 512 + 800;
    let budget = split(BUDGET, budget_pages).map_err(|_| "no budget")?;
    let capabilities = [
        give(report, large::REPORT, SEND, 0),
        give(budget, abi::BUDGET_SLOT as u64, SPEND, 0),
        printing(0),
    ];
    let program = Program {
        name: "large",
        image: boot.image("large"),
        argument: pages as u64,
        capabilities: &capabilities,
        starts_programs: false,
    };
    let spawned = spawn_then(&program, budget, &mut |_| {}).map_err(|_| "could not start it")?;
    // What starting it cost root itself: the page tables of the window it
    // filled the image's 3 MiB segment through, which stay with root's
    // domain (`docs/limits.md` 4.4 step 4). No more than the segment needs.
    let started = left(BUDGET);
    let own = before - budget_pages - started;
    if own as u64 > window_tables(program.image)? {
        println!("root: WRONG, starting large cost root {own} pages of its own");
        return Err("the window cost too much");
    }
    let got = receive(report, answer, 0, clock() + LARGE_PATIENCE);
    if !matches!(got, Ok(ref got) if got.message.label == large::READY) {
        return Err("large did not say it was ready");
    }
    let from = clock();
    destroy(budget).map_err(|_| "could not destroy its budget")?;
    let destroyed = (clock() - from) / 1_000_000;
    if domain_info(spawned.child) != Err(Error::Gone) || destroy(budget) != Err(Error::Gone) {
        return Err("something of large is left");
    }
    for slot in [spawned.child, spawned.thread, budget] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    let after = left(BUDGET);
    if after != started + budget_pages {
        println!("root: WRONG, {started} pages and {budget_pages} of large before, {after} after");
        return Err("pages did not come back");
    }
    println!(
        "root: destroyed the budget of a domain with {pages} pages mapped in {destroyed} ms; all \
         {budget_pages} pages came back"
    );
    for slot in [report, answer] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    Ok(())
}

/// Runs the serial test driver, which is lent the device control, to its end:
/// it takes the serial port, is woken by its interrupts and is ended by the
/// kernel for touching the port after giving it up (docs/devices.md). Before
/// the other programs, so that it needs no domain slot of its own among them.
fn serial(boot: &Boot) -> Result<(), &'static str> {
    let control = [give(CONTROL_SLOT as u64, 0, CONTROL, 0)];
    let child = start(boot, "serial", 0, &control, PAGES).ok_or("no serial driver")?;
    let give_up = clock() + PATIENCE;
    loop {
        let info = domain_info(child).map_err(|_| "no information")?;
        if info.state == abi::domain::state::ENDED {
            if info.how != abi::domain::how::FAULT {
                return Err("the serial driver was not ended for touching its port");
            }
            break;
        }
        if clock() > give_up {
            let _ = domain_end(child);
            return Err("the serial driver did not end");
        }
        sleep_until(clock().saturating_add(1_000_000));
    }
    delete(child).map_err(|_| "could not delete")
}


/// Takes the boot seed (docs/entropy-and-time.md): 32 bytes from the kernel's
/// generator and their quality, in a page of this program's alone, which it
/// then gives up. The addresses of the programs it starts come from a hash of
/// them (`rt/src/aslr.rs`).
fn boot_seed() -> Result<(), &'static str> {
    // At the default base: there is nothing random yet, and the page is given
    // up before the base is drawn.
    let at = SEED_AT.in_child(user::mapping::Base::DEFAULT, 4096);
    user::map(SEED_SLOT as u64, at).map_err(|_| "could not map the boot seed")?;
    // SAFETY: the page was just mapped, read only, and nothing writes it.
    let words = unsafe { core::slice::from_raw_parts(at.get() as *const u64, abi::boot::SEED_WORDS) };
    let mut seed = [words[0], words[1], words[2], words[3]];
    let quality = user::entropy::Quality(words[4]);
    let distinct = seed.iter().all(|&w| w != 0) && (1..4).all(|i| seed[i] != seed[0]);
    // The mapping goes with the capability, and the page with both.
    delete(SEED_SLOT as u64).map_err(|_| "could not delete the boot seed")?;
    if !distinct {
        return Err("the boot seed is not random bytes");
    }
    user::aslr::root(&seed, quality.seeded());
    user::aslr::wipe(&mut seed);
    if quality.seeded() {
        println!("root: boot seed of 32 bytes, from a seeded generator");
    } else {
        println!("root: boot seed of 32 bytes, WEAK: the generator has no trusted source");
    }
    Ok(())
}

/// Runs `random`, which may only read the generator and the clock, to its
/// end, and then does what only this program's capabilities allow: adds to
/// the generator, and sets the clock (docs/entropy-and-time.md). Alone, as
/// the checks before it are.
fn entropy_and_time(boot: &Boot) -> Result<(), &'static str> {
    use user::{entropy, time};
    let (generator, wall) = (ENTROPY_SLOT as u64, CLOCK_SLOT as u64);
    let readers = [give(generator, 0, READ, 0), give(wall, 1, READ, 0)];
    let child = start(boot, "random", 0, &readers, PAGES).ok_or("no random")?;
    let give_up = clock() + PATIENCE;
    while domain_info(child).map_err(|_| "no information")?.state != abi::domain::state::ENDED {
        if clock() > give_up {
            let _ = domain_end(child);
            return Err("random did not end");
        }
        sleep_until(clock().saturating_add(1_000_000));
    }
    delete(child).map_err(|_| "could not delete")?;

    // Input nobody vouches for is mixed in and noted, and seeds nothing.
    let before = entropy::quality(generator).map_err(|_| "no quality")?;
    entropy::add(generator, b"nothing an attacker could not guess", 0).map_err(|_| "could not add")?;
    let after = entropy::quality(generator).map_err(|_| "no quality")?;
    if after.0 & abi::entropy::quality::UNCREDITED == 0 || after.seeded() != before.seeded() {
        return Err("uncredited input changed whether the generator is seeded");
    }
    if !after.seeded() && entropy::fill(generator, &mut [0; 8]) != Err(Error::NotReady) {
        return Err("an unseeded generator gave bytes that were not asked for as weak");
    }

    // The clock: forward an hour and back, or, on a machine with none, set
    // for the first time. Each is a step that readers can see.
    let hour = 3_600_000_000_000;
    let (to, was) = match time::now(wall) {
        Ok(now) => (now.wall + hour, Some(now)),
        Err(Error::NotReady) => (abi::time::EARLIEST + hour, None),
        Err(_) => return Err("could not read the clock"),
    };
    if time::set(wall, abi::time::EARLIEST - 1) != Err(Error::Invalid) {
        return Err("the clock took a time before any it can be");
    }
    time::set(wall, to).map_err(|_| "could not set the clock")?;
    let set = time::now(wall).map_err(|_| "no time after setting it")?;
    let stepped = set.source == time::source::SET
        && set.steps == 1
        && set.wall >= to
        && set.wall - to < PATIENCE
        && was.is_none_or(|was| set.monotonic >= was.monotonic);
    if !stepped {
        return Err("the clock did not read what it was set to");
    }
    match was {
        Some(was) => {
            // Back to where it would have been, by the monotonic clock.
            let now = clock();
            time::set(wall, was.wall + (now - was.monotonic)).map_err(|_| "could not set it back")?;
            let back = time::now(wall).map_err(|_| "no time")?;
            if back.steps != 2 || back.wall.abs_diff(was.wall + (back.monotonic - was.monotonic)) > PATIENCE {
                return Err("the clock did not go back");
            }
            println!("root: set the wall clock forward an hour and back");
        }
        None => println!("root: the machine has no clock; set the wall clock, and it reads back"),
    }
    Ok(())
}

/// Starts `lazy` with a fault handler and answers its two faults: the first
/// by mapping the page it wrote to and resuming it, the second by ending it
/// (docs/faults.md). Alone, as the checks above are.
fn lazy(boot: &Boot) -> Result<(), &'static str> {
    const WHO: u64 = 0x1a2;
    let faults = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
    let mut handled = Ok(());
    let child = start_then(boot, "lazy", 0, &[], LODGER_PAGES, &mut |child| {
        handled = fault_handler(child, faults, WHO);
    })
    .ok_or("no lazy")?;
    handled.map_err(|_| "could not set the fault handler")?;
    // Where `lazy`'s own places are, in its addresses.
    let windows = user::spawn::child_base();
    let next = || {
        let got = receive(faults, answer, 0, clock() + PATIENCE).map_err(|_| "no fault")?;
        let fault = Fault::of(&got.message).ok_or("not a fault message")?;
        let ours = got.badge == WHO
            && fault.kind == abi::fault::kind::MEMORY
            && fault.access == abi::fault::access::WRITE;
        if ours { Ok(fault) } else { Err("not the fault expected") }
    };
    if next()?.address != PAGE_AT.in_child(windows, 4096).get() as u64 {
        return Err("the first fault was elsewhere");
    }
    let memory = allocate(1).map_err(|_| "no memory")?;
    map_into(child, memory, PAGE_AT.in_child(windows, 4096), abi::access::READ_WRITE)
        .map_err(|_| "could not map the page")?;
    // Reserve a distinct page while the child is stopped on PAGE_AT.
    let source = allocate(1).map_err(|_| "no pager frame")?;
    let region = user::pager::create(child, user::link::lazy::REGION_AT.in_child(windows, 4096), 1, abi::access::READ_WRITE, PATIENCE)
        .map_err(|_| "could not reserve a region")?;
    user::pager::attach(region, [Some(source), None], faults, WHO).map_err(|_| "could not attach pager")?;
    reply(answer, &resume(0)).map_err(|_| "could not resume it")?;
    println!("root: lazy: mapped the page it wrote to and resumed it");
    let got = receive(faults, answer, 0, clock() + PATIENCE).map_err(|_| "no pager request")?;
    let request = user::pager::Request::of(&got.message).ok_or("expected pager request")?;
    if request.badge != WHO || request.page != 0 || request.access != abi::fault::access::WRITE {
        return Err("wrong pager request");
    }
    user::pager::map(region, 0, 0, 0, 1, abi::access::READ_WRITE).map_err(|_| "pager map failed")?;
    reply(answer, &user::pager::retry()).map_err(|_| "pager retry failed")?;
    if next()?.address != NOWHERE as u64 {
        return Err("the second fault was elsewhere");
    }
    reply(answer, &end_faulted_program()).map_err(|_| "could not end it")?;
    let info = domain_info(child).map_err(|_| "no information")?;
    if info.how != abi::domain::how::FAULT {
        return Err("lazy was not ended for its fault");
    }
    println!("root: lazy: ended it at its second fault");
    for slot in [region, source, child, memory, faults, answer] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    Ok(())
}

/// The reservation `lazy` runs code on, small enough that its core admits
/// what else is put there.
const CODE_BUDGET_NS: u64 = 40_000_000;
const CODE_PERIOD_NS: u64 = 100_000_000;

/// Writes at `at` a function that returns `value`.
fn write_code(at: usize, value: u16) {
    #[cfg(target_arch = "aarch64")]
    let words: [u32; 2] = [0x5280_0000 | u32::from(value) << 5, 0xd65f_03c0];
    // `mov eax, value; ret`, and `int3` to the end.
    #[cfg(target_arch = "x86_64")]
    let words: [u32; 2] = {
        let [a, b] = value.to_le_bytes();
        [u32::from_le_bytes([0xb8, a, b, 0]), u32::from_le_bytes([0, 0xc3, 0xcc, 0xcc])]
    };
    for (n, word) in words.into_iter().enumerate() {
        // SAFETY: `at` is the start of a page of this program's, mapped
        // writable, that nothing runs while it is written.
        unsafe { core::ptr::write_volatile((at as *mut u32).add(n), word) };
    }
}

/// A frame one core has run is unmapped, written anew and mapped as code by
/// another, with `MAP_INTO` and with `REGION_MAP`; the first core runs it
/// again and must see the new code (docs/review-2026-12-19.md, D1). `lazy`
/// does the running, on core 1 where there is one, spinning between turns, so
/// that this program maps from another core.
fn code(boot: &Boot) -> Result<(), &'static str> {
    use core::sync::atomic::{AtomicU64, Ordering::{Acquire, Relaxed, Release}};
    use user::link::lazy::{AT, CODE_AT, CODE_REGION_AT, DONE, GO, MAILBOX, RUN_CODE, STOP};

    let mail_memory = allocate(1).map_err(|_| "code: no mailbox")?;
    user::map(mail_memory, WRITE_MAILBOX_AT.at(4096)).map_err(|_| "code: no mailbox")?;
    let frames = [
        allocate(1).map_err(|_| "code: no frame")?,
        allocate(1).map_err(|_| "code: no frame")?,
    ];
    for (n, &frame) in frames.iter().enumerate() {
        user::map(frame, WRITE_CODE_AT.part(n * 4096, 4096)).map_err(|_| "code: could not map the frame")?;
    }
    let budget = split(BUDGET, LODGER_PAGES).map_err(|_| "code: no budget")?;
    let program = Program {
        name: "lazy",
        image: boot.image("lazy"),
        argument: RUN_CODE,
        capabilities: &[give(budget, abi::BUDGET_SLOT as u64, SPEND, 0), printing(0)],
        starts_programs: false,
    };
    let mut ready = Ok(());
    let started = spawn_then(&program, budget, &mut |child| {
        // It needs no ceiling and no share: the context below is paid for by
        // this program, which sets it.
        ready = map_into(child, mail_memory, MAILBOX.in_child(user::spawn::child_base(), 4096), abi::access::READ_WRITE);
    })
    .map_err(|_| "code: could not start lazy")?;
    ready.map_err(|_| "code: could not set lazy up")?;
    let child = started.child;
    let windows = user::spawn::child_base();
    // Pinned to core 1, above what is best-effort there, where there is a
    // core 1.
    let context = create_context(BUDGET).map_err(|_| "code: no context")?;
    let pinned = context_set_reservation(context, 1, CODE_BUDGET_NS, CODE_PERIOD_NS).is_ok();
    if pinned {
        context_bind(context, started.thread).map_err(|_| "code: not bound")?;
    }
    let endpoint = create_endpoint(BUDGET).map_err(|_| "code: no endpoint")?;
    let region = user::pager::create(child, CODE_REGION_AT.in_child(windows, 4096), 1, abi::access::READ_EXECUTE, PATIENCE)
        .map_err(|_| "code: could not reserve a region")?;
    user::pager::attach(region, [Some(frames[1]), None], endpoint, 1).map_err(|_| "code: could not attach")?;

    // SAFETY: the mailbox is mapped there, and used only atomically.
    let mail = unsafe { &*(WRITE_MAILBOX_AT.here() as *const [AtomicU64; 3]) };
    // One core takes turns by time slices: fewer of them there.
    let rounds: u16 = if pinned { 200 } else { 8 };
    let (mut turn, mut stale) = (0u64, [0u32; 2]);
    for round in 0..rounds {
        for (way, at) in [CODE_AT, CODE_REGION_AT].into_iter().enumerate() {
            turn += 1;
            let value = round * 2 + way as u16 + 1;
            write_code(WRITE_CODE_AT.here() + way * 4096, value);
            let through = if way == 0 {
                let through = derive(frames[0], READ | EXECUTE, 0).map_err(|_| "code: could not derive")?;
                map_into(child, through, CODE_AT.in_child(windows, 4096), abi::access::READ_EXECUTE)
                    .map_err(|_| "code: could not map the code")?;
                Some(through)
            } else {
                user::pager::map(region, 0, 0, 0, 1, abi::access::READ_EXECUTE)
                    .map_err(|_| "code: REGION_MAP failed")?;
                None
            };
            mail[AT].store(at.in_child(windows, 4096).get() as u64, Relaxed);
            mail[GO].store(turn, Release);
            // Spun on purpose: the child answers through shared memory, with
            // nothing to wait on, and the point of the round is that it and this
            // program take turns on one core by time slices.
            let give_up = clock() + PATIENCE;
            let answer = loop {
                let done = mail[DONE].load(Acquire);
                if done >> 32 == turn {
                    break done as u32;
                }
                if clock() > give_up {
                    return Err("code: lazy did not run it");
                }
                core::hint::spin_loop();
            };
            stale[way] += u32::from(answer != u32::from(value));
            if let Some(through) = through {
                revoke(through).map_err(|_| "code: could not unmap")?;
                delete(through).map_err(|_| "code: could not delete")?;
            } else {
                while !user::pager::unmap_step(region, 0, 1).map_err(|_| "code: could not unmap")? {}
            }
        }
    }
    mail[GO].store(STOP, Release);
    // It ends on its own at `STOP`, and may have already.
    let _ = domain_end(child);
    if stale != [0, 0] {
        println!("root: WRONG, code: old code ran {} times after MAP_INTO, {} after REGION_MAP", stale[0], stale[1]);
    } else if pinned {
        println!("root: code: a frame remapped as code from another core ran the new code, {rounds} times each way");
    } else {
        println!("root: code: a frame remapped as code ran the new code, {rounds} times each way, on one core");
    }
    // Deleting a memory capability unmaps what was mapped through it.
    for slot in [region, endpoint, context, started.thread, child, budget, frames[0], frames[1], mail_memory] {
        delete(slot).map_err(|_| "code: could not delete")?;
    }
    Ok(())
}

/// Pages of the `scale` program, which measures with them: it needs a machine
/// of 512 MiB.
const SCALE_PAGES: usize = 20_000;

/// Starts `scale`, which alone is built into a kernel that measures, with a
/// copy of its own image to start its parts from, above them in priority.
fn scale(boot: &Boot) -> Result<(), &'static str> {
    let (_, image) = boot
        .entries()
        .find(|&(name, _)| name == "scale")
        .ok_or("no image")?;
    let bytes = boot.image("scale");
    let budget = split(BUDGET, SCALE_PAGES).map_err(|_| "no budget")?;
    let capabilities = [
        give(image, 1, READ, 0),
        give(budget, abi::BUDGET_SLOT as u64, ALL, 0),
        printing(0),
    ];
    let program = Program {
        name: "scale",
        image: bytes,
        // As `scale`'s argument: the parent, with the image's length.
        // Its case field asks for the measurement cases.
        argument: (bytes.len() << 24 | usize::from(!boot.image("bench").is_empty()) << 4) as u64,
        capabilities: &capabilities,
        starts_programs: true,
    };
    // Its ceiling, and as much CPU as this machine has for it to hand out:
    // what the root task holds says how many cores there are.
    let mut ceiling = Ok(());
    let started = spawn_then(&program, budget, &mut |child| {
        ceiling = (1..=8)
            .rev()
            .map(|cores| user::domain_share(child, PRIORITY_CEILING, cores * SCALE_SHARE_A_CORE))
            .find(Result::is_ok)
            .unwrap_or(Err(Error::NotAdmitted));
    })
    .map_err(|_| "could not start it")?;
    ceiling.map_err(|_| "no ceiling")?;
    let never = create_notification(BUDGET).map_err(|_| "no notification")?;
    loop {
        let info = domain_info(started.child).map_err(|_| "no information")?;
        if info.state == abi::domain::state::ENDED {
            return Ok(());
        }
        let _ = wait_until(never, u64::MAX, clock() + 100_000_000);
    }
}

/// What `scale` is given of each core.
const SCALE_SHARE_A_CORE: u64 = abi::sched::SHARE_WHOLE * 95 / 100;

/// Pages of the console. The shell's, which pays for what it runs, are
/// `user::link::shell::PAGES`, or more ([`choose_pages`]).
const CONSOLE_PAGES: usize = 256;
/// What the console has beside them where there is a desktop: a thread's
/// stack and the page tables of two pictures, the screen program's and the
/// space's (docs/design-ui.md 9e): at most 32 each.
const CONSOLE_DESKTOP_PAGES: usize = 96;
/// What the screen program has beside its picture: itself, and the page
/// tables of the windows' pictures, which stay once made: eight places of
/// 64 MiB are at most 32 tables each.
const DESK_PAGES: usize = 512;
/// Whether there is a desktop: the shell is told.
static DESKTOP: AtomicBool = AtomicBool::new(false);
/// The screen program's endpoint as the shell is given it; 0 where there is
/// none.
static DESK_SERVICE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// And `term`'s.
static TERM_SERVICE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// What `term` has beside the pictures of its windows, which together are at
/// most a screen's: its terminals and logs of eight windows, and page tables.
const TERM_PAGES: usize = 1024;

/// The serial port: its registers or ports, its interrupt line and the first
/// port (0 for registers).
#[cfg(target_arch = "aarch64")]
fn serial_port(boot: &Boot) -> Result<(u64, u64, u16), &'static str> {
    // The console's UART, as the device tree names it.
    let tree = boot.image("devicetree");
    let (base, line) = fdt::console_uart(tree).ok_or("no serial port in the device tree")?;
    let memory = device_memory(CONTROL_SLOT as u64, base, 1).map_err(|_| "no registers")?;
    let interrupt =
        interrupt_create(CONTROL_SLOT as u64, u64::from(line)).map_err(|_| "no interrupt")?;
    Ok((memory, interrupt, 0))
}

#[cfg(target_arch = "x86_64")]
fn serial_port(_: &Boot) -> Result<(u64, u64, u16), &'static str> {
    // COM1 and its ISA interrupt, which are fixed on a PC: no ACPI tables are
    // read (docs/devices.md). The console finds out whether there is a port.
    const PORT: u16 = 0x3f8;
    const LINE: u64 = 4;
    let ports = ports_create(CONTROL_SLOT as u64, PORT, 8).map_err(|_| "no ports")?;
    let interrupt = interrupt_create(CONTROL_SLOT as u64, LINE).map_err(|_| "no interrupt")?;
    Ok((ports, interrupt, PORT))
}

/// The PS/2 keyboard: its data and command ports and its interrupt, fixed on a
/// PC. The console finds out whether there is a controller.
#[cfg(target_arch = "x86_64")]
fn keyboard() -> Option<[u64; 3]> {
    let control = CONTROL_SLOT as u64;
    Some([
        ports_create(control, 0x60, 1).ok()?,
        ports_create(control, 0x64, 1).ok()?,
        interrupt_create(control, 1).ok()?,
    ])
}

#[cfg(target_arch = "aarch64")]
fn keyboard() -> Option<[u64; 3]> {
    None
}

/// Checks that the device tree this program is given holds no seed.
#[cfg(target_arch = "aarch64")]
fn seeds_erased(boot: &Boot) {
    // The kernel took the seeds a boot loader left in the device tree and
    // removed them before it gave the tree to anyone
    // (docs/entropy-and-time.md): this program is the first to see it. The
    // properties are gone, not zeroed: a seed of zeroes is still a property
    // somebody could take for a seed.
    let tree = boot.image("devicetree");
    if [&b"rng-seed"[..], b"kaslr-seed"].iter().any(|name| fdt::chosen(tree, name).is_some()) {
        println!("root: WRONG, the device tree still holds a seed property");
    } else {
        println!("root: the device tree holds no seed property");
    }
}

/// Starts the console (docs/terminal.md): the endpoint it serves.
fn start_console(boot: &Boot) -> Result<u64, &'static str> {
    use user::link::console::{self, Argument};
    #[cfg(target_arch = "aarch64")]
    seeds_erased(boot);
    let (device, interrupt, port) = serial_port(boot)?;
    let service = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let mut capabilities = [give(service, console::SERVICE, RECEIVE, 0); 10];
    capabilities[1] = give(device, console::DEVICE, ALL, 0);
    capabilities[2] = give(interrupt, console::INTERRUPT, CONTROL, 0);
    let mut count = 3;
    let mut argument = Argument {
        port,
        ..Argument::default()
    };
    // The screen, without which there is still the serial port.
    if let Some(screen) = boot.screen
        && let Ok(memory) = device_memory(CONTROL_SLOT as u64, screen.base, screen.pages())
    {
        capabilities[count] = give(memory, console::SCREEN, ALL, 0);
        count += 1;
        argument.width = screen.width;
        argument.height = screen.height;
        argument.stride = screen.stride;
        argument.layout = screen.layout;
    }
    if let Some([data, command, line]) = keyboard() {
        for (from, to, rights) in [
            (data, console::KEYBOARD_DATA, ALL),
            (command, console::KEYBOARD_COMMAND, ALL),
            (line, console::KEYBOARD_INTERRUPT, CONTROL),
        ] {
            capabilities[count] = give(from, to, rights, 0);
            count += 1;
        }
        argument.keyboard = true;
    }
    // A desktop (docs/design-ui.md), where the kernel carries the screen
    // program and there is a screen: the console's notifications for it.
    let mut desktop = None;
    let mut pages = CONSOLE_PAGES;
    if argument.width != 0 && !boot.image("desk").is_empty() {
        let frames = create_notification(BUDGET).map_err(|_| "no notification")?;
        capabilities[count] = give(frames, console::DESK_FRAMES, ALL, 0);
        count += 1;
        let keys = if cfg!(feature = "desk-test") {
            let keys = create_notification(BUDGET).map_err(|_| "no notification")?;
            capabilities[count] = give(keys, console::DESK_KEYS, SIGNAL, 0);
            count += 1;
            Some(keys)
        } else {
            None
        };
        // The screen program's endpoint, made here so that the console can be
        // given the capability to tell it the tiles' order.
        let endpoint = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
        let order = derive(endpoint, SEND, ::console::window::ORDER_BADGE).map_err(|_| "no capability")?;
        capabilities[count] = give(order, console::DESK_ORDER, SEND, 0);
        count += 1;
        desktop = Some((frames, keys, endpoint));
        argument.desktop = true;
        pages += CONSOLE_DESKTOP_PAGES;
    }
    start(
        boot,
        "console",
        argument.pack(),
        &capabilities[..count],
        pages,
    )
    .ok_or("no console")
    .and_then(|console| delete(console).map_err(|_| "could not delete"))?;
    // Without the screen program the console is a text console as ever.
    if let Some((frames, keys, endpoint)) = desktop {
        DESKTOP.store(true, Relaxed);
        if let Err(what) = start_desk(boot, service, endpoint, frames, keys, argument) {
            println!("root: no screen program: {what}");
        } else if !boot.image("term").is_empty()
            && let Err(what) = start_term(boot, argument)
        {
            println!("root: no text windows: {what}");
        }
    }
    // The console holds its own; a kernel that goes on to serve a disk needs
    // the slots.
    for held in &capabilities[1..count] {
        delete(held.from).map_err(|_| "could not delete")?;
    }
    Ok(service)
}

/// Starts the screen program (docs/design-ui.md stage 1): it is given the
/// console's endpoint, badged so that it may hand in its picture and do
/// nothing else there, and the notification it signals a frame on. No file,
/// no key, no device and no screen. Its memory is its picture, the size of the
/// console's part below the console's line, and a little for itself.
fn start_desk(
    boot: &Boot,
    service: u64,
    endpoint: u64,
    frames: u64,
    keys: Option<u64>,
    screen: user::link::console::Argument,
) -> Result<(), &'static str> {
    use user::link::desk;
    let width = screen.width.min(screen.stride);
    let height = screen.height.saturating_sub(console::bar::height(screen.width));
    let bytes = console::picture::bytes(width, height).ok_or("no room below the console's line")?;
    let argument = desk::Argument { width, height, layout: screen.layout };
    let badged = derive(service, SEND | GRANT, console::protocol::DESK_BADGE).map_err(|_| "no capability")?;
    // Its endpoint: it alone receives on it, and the shell calls.
    let calls = derive(endpoint, SEND | GRANT, 0).map_err(|_| "no capability")?;
    let mut capabilities = [give(badged, desk::CONSOLE, SEND | GRANT, 0); 4];
    capabilities[1] = give(frames, desk::FRAMES, SIGNAL, 1);
    capabilities[2] = give(endpoint, desk::SERVICE, RECEIVE, 0);
    let mut count = 3;
    if let Some(keys) = keys {
        capabilities[count] = give(keys, desk::KEYS, WAIT, 0);
        count += 1;
    }
    let started = start(boot, "desk", argument.pack(), &capabilities[..count], bytes / 4096 + DESK_PAGES);
    delete(badged).map_err(|_| "could not delete")?;
    delete(endpoint).map_err(|_| "could not delete")?;
    if started.is_some() {
        DESK_SERVICE.store(calls, Relaxed);
    } else {
        delete(calls).map_err(|_| "could not delete")?;
    }
    delete(started.ok_or("could not start it")?).map_err(|_| "could not delete")
}

/// Starts `term` (docs/design-ui.md 5.3): it is given its endpoint and
/// nothing else. It reaches a window only by what the shell hands it.
fn start_term(boot: &Boot, screen: user::link::console::Argument) -> Result<(), &'static str> {
    let width = screen.width.min(screen.stride);
    let picture = width * screen.height * 4;
    let endpoint = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let calls = derive(endpoint, SEND | GRANT, 0).map_err(|_| "no capability")?;
    let capabilities = [give(endpoint, user::link::term::SERVICE, RECEIVE, 0)];
    let scale = font::scale(screen.width);
    let started = start(boot, "term", scale as u64, &capabilities, picture.div_ceil(4096) + TERM_PAGES);
    delete(endpoint).map_err(|_| "could not delete")?;
    if started.is_some() {
        TERM_SERVICE.store(calls, Relaxed);
    } else {
        delete(calls).map_err(|_| "could not delete")?;
    }
    delete(started.ok_or("could not start it")?).map_err(|_| "could not delete")
}

/// What the shell may do with files: read, write, look up, list, create and
/// remove, and hand a narrower grant of a folder or a file to a program it
/// starts (`GRANT`, `docs/filesystem-service.md` 3.1); read what files held
/// before (`HISTORY`, which no program it starts is given); no policy or
/// mapping (`nacre_fs::Rights`); and a number above them, which tells clients
/// apart.
const SHELL_GRANT: u64 = 0x2_0000 | 0b10_1111_1011;

/// Starts the shell on the console's endpoint and gives it the images, in the
/// slots the boot information names, and with `files` a grant of the file
/// service (`docs/design-shell-files.md`): its domain. With `off`, the way to
/// ask the storage supervisor to finish the files, and to hear its answer.
fn start_shell(boot: &Boot, terminal: Terminal, files: Option<u64>, off: Option<supervise_storage::Off>) -> Result<u64, &'static str> {
    // The information, the console and the images.
    let mut capabilities = [give(INFO_SLOT as u64, INFO_SLOT as u64, READ, 0); abi::SLOTS - 1];
    capabilities[1] = give(terminal.console, user::link::shell::CONSOLE, SEND | GRANT, 0);
    let mut count = 2;
    let mut argument = SHELL_SAYS.load(Relaxed);
    SHELL_WITH_USB.store(terminal.usb, Relaxed);
    if !tables_are_known() {
        panic!("root: the kernel's tables are not the size root's shares were made for");
    }
    let shell_pages = SHELL_BUDGET.load(Relaxed);
    argument |= (shell_pages as u64) << user::link::shell::POOL_SHIFT;
    if let Some(grants) = files {
        capabilities[count] = give(grants, user::link::shell::FILES, SEND | GRANT, SHELL_GRANT);
        argument |= user::link::shell::WITH_FILES;
        count += 1;
    }
    if let Some(off) = off {
        capabilities[count] = give(off.ask, user::link::shell::OFF_ASK, SIGNAL, supervise_storage::ASK_OFF);
        capabilities[count + 1] = give(off.answer, user::link::shell::OFF_ANSWER, WAIT, 0);
        argument |= user::link::shell::WITH_OFF;
        count += 2;
        if let Some(parts) = off.parts {
            capabilities[count] = give(off.ask, user::link::shell::PARTS_SIGNAL, SIGNAL, supervise_storage::ASK_PARTS);
            capabilities[count + 1] = give(parts, user::link::shell::PARTS, SEND, 0);
            count += 2;
        }
    }
    if let Some(network) = terminal.network {
        capabilities[count] = give(network, user::link::shell::NETWORK, SEND | GRANT, 0);
        argument |= user::link::shell::WITH_NETWORK;
        count += 1;
    }
    if terminal.usb {
        argument |= user::link::shell::WITH_USB;
    }
    if let Some(wall) = terminal.clock {
        capabilities[count] = give(wall, user::link::shell::CLOCK, READ | WRITE, 0);
        argument |= user::link::shell::WITH_CLOCK;
        count += 1;
    }
    // The generator, read only, whatever else the kernel has: the shell gives every program it starts a copy (the owner's decision of
    // 2027-01-01), and lends `tls` one. Never `WRITE` or `CONTROL`.
    if let Some(entropy) = terminal.entropy {
        capabilities[count] = give(entropy, user::link::shell::ENTROPY, READ, 0);
        argument |= user::link::shell::WITH_ENTROPY;
        count += 1;
    }
    if terminal.tls {
        argument |= user::link::shell::WITH_TLS;
    }
    let desk = DESK_SERVICE.load(Relaxed);
    if DESKTOP.load(Relaxed) {
        argument |= user::link::shell::WITH_DESK;
        if desk != 0 {
            capabilities[count] = give(desk, user::link::shell::DESK, SEND | GRANT, 0);
            count += 1;
        }
    }
    let term = TERM_SERVICE.load(Relaxed);
    if term != 0 {
        capabilities[count] = give(term, user::link::shell::TERM, SEND | GRANT, 0);
        argument |= user::link::shell::WITH_TERM;
        count += 1;
    }
    if let Some(stick) = terminal.stick {
        capabilities[count] = give(stick, user::stick::wiring::SHELL, SEND | GRANT, 0);
        argument |= user::link::shell::WITH_STICK;
        count += 1;
    }
    #[cfg(feature = "stick-save")]
    if let Some(save) = terminal.save {
        capabilities[count] = give(save, user::stick::wiring::SHELL_SAVE, SEND | GRANT, 0);
        count += 1;
    }
    for (name, slot) in boot.entries() {
        // The shell does not run these, and has slots for better: it keeps two
        // for every program that runs.
        if ["console", "shell", "devicetree", "block", "nvme", "store", "files", "vnet", "igb", "net", "netroot", "xhci", "usbkbd", "usbmouse", "usbdisk", "usbread", "usbput", "usbnet", "desk", "term", "options"].contains(&name) {
            continue;
        }
        capabilities[count] = give(slot, slot, READ, 0);
        count += 1;
    }
    // Its commands on files and the network go deeper than most programs do.
    let shell = start_parent(boot, "shell", argument, &capabilities[..count], shell_pages)
        .ok_or("no shell")?;
    let (desk, term) = ((desk != 0).then_some(desk), (term != 0).then_some(term));
    for held in [Some(terminal.console), terminal.network, terminal.stick, terminal.save, terminal.clock, terminal.entropy, desk, term].into_iter().flatten() {
        delete(held).map_err(|_| "could not delete")?;
    }
    // `log`, `tls` and `time` are the shell's alone from here.
    forget_images(boot, &["shell", "demo", "startcheck", "crash", "log", "tls", "time"])?;
    println!("root: {} slots are free beside the shell, {} at the least so far", user::slots::free(), user::slots::lowest());
    say_stack();
    check_stack();
    // The shell is the last of the boot.
    BOOTED.store(true, Relaxed);
    Ok(shell)
}

/// What the shell is started with beside the images: the console's endpoint,
/// and the network's root grant if there is a network.
#[derive(Clone, Copy)]
struct Terminal {
    console: u64,
    network: Option<u64>,
    /// The kernel carries the USB supervisor.
    usb: bool,
    /// The capability to call the stick endpoint, if USB was started.
    stick: Option<u64>,
    /// And the one to call the save endpoint, in a kernel that saves to sticks.
    save: Option<u64>,
    /// The wall clock with `READ | WRITE`, for `date` and `date set` (docs/design-tls.md 7): in every kernel with a shell. Made, as the
    /// generator's copy is, while this program still holds the original.
    clock: Option<u64>,
    /// A read-only copy of the generator, for the shell to give every program it starts and to lend `tls` (with a `READ` copy of the clock)
    /// for one fetch.
    entropy: Option<u64>,
    /// `https` is possible: there is a clock, a network and the image of `tls`.
    tls: bool,
}

/// Starts the network of a `full` kernel: its root grant, which outlives
/// restarts of the service (`docs/restart-n6.md`). The device and the service's
/// endpoint are its supervisor's, and nothing of them stays here.
fn start_network(boot: &Boot) -> Result<u64, &'static str> {
    let net_ep = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let grant = derive(net_ep, SEND | GRANT, user::link::net::ROOT_BADGE).map_err(|_| "could not mint the root grant")?;
    let started = network(boot, Some(net_ep));
    delete(net_ep).map_err(|_| "could not delete")?;
    if started.is_err() {
        delete(grant).map_err(|_| "could not delete")?;
    }
    forget_images(boot, &[network_driver(boot), "net"])?;
    started.map(|()| grant)
}

/// The path of the port whose USB network adapter is to be the network, if
/// `usb-net=` names one and that can be meant: otherwise the card is used, and
/// why is said here (`docs/design-one-kernel.md` 10.3).
fn adapter_port(boot: &Boot) -> Option<u32> {
    if boot.image("usbnet").is_empty() || boot.image("netroot").is_empty() {
        return None;
    }
    let options = nacre_usb::options::parse(boot.image("options"));
    let port = match options.net {
        Ok(port) => port?,
        Err(refused) => {
            println!("root: usb: {}; the network card is used", refused.sentence());
            return None;
        }
    };
    let why = if options.off {
        "usb=off is given"
    } else if !usb::there(CONTROL_SLOT as u64) {
        "there is no USB controller that would be handed out"
    } else {
        return Some(port.word());
    };
    println!("root: usb-net= names a port, but {why}: the network card is used");
    None
}

/// As [`start_network`], with no card: the network's supervisor is given its
/// end of the link to USB's and `usbnet`'s image, and waits for an adapter.
fn start_adapter_network(boot: &Boot, link: u64, port: u32) -> Result<u64, &'static str> {
    use user::link::net as wire;
    let net_ep = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let grant = derive(net_ep, SEND | GRANT, wire::ROOT_BADGE).map_err(|_| "could not mint the root grant")?;
    let service = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let gives = [
        give(link, wire::SUPERVISOR_LINK, SEND, 0),
        give(service, wire::SUPERVISOR_VNET, ALL, 0),
        give(net_ep, wire::SUPERVISOR_NET, ALL, 0),
    ];
    let argument = wire::SUPERVISOR | wire::SUPERVISOR_ADAPTER;
    // Test only: the network's supervisor is to end once the network is up.
    let ends = cfg!(feature = "net-crash-test")
        && boot.image("options").split(u8::is_ascii_whitespace).any(|word| word == b"netroot-ends");
    // Test only: the first adapter's `usbnet` refuses the stack.
    let refuses = cfg!(feature = "net-crash-test")
        && boot.image("options").split(u8::is_ascii_whitespace).any(|word| word == b"usbnet-refuses");
    let words = [u64::from(port), u64::from(ends), u64::from(refuses), 0];
    let started = start_supervisor(boot, &gives, "usbnet", argument, service, words);
    for held in [net_ep, service] {
        delete(held).map_err(|_| "could not delete")?;
    }
    if started.is_err() {
        delete(grant).map_err(|_| "could not delete")?;
    }
    forget_images(boot, &["usbnet", "net"])?;
    started.map(|()| grant)
}

/// Claims the USB controller and starts this program once more to supervise it
/// (`docs/design-one-kernel.md` 2). The supervisor is given the function and
/// its BAR, the capability that types, the images of its programs and the boot
/// options, and no device control. The root task keeps nothing of USB. Of the
/// boot options it reads `usb=off` alone: a controller that is to be left
/// alone must not be claimed. Returns the shell's capabilities to call the stick
/// endpoint and, where files are saved, the save endpoint; the supervisor
/// receives on both.
#[cfg(not(feature = "usb-report"))]
fn start_usb(
    boot: &Boot,
    keys: u64,
    ask: u64,
    pointer: Option<u64>,
    network: Option<u64>,
) -> Result<(Option<u64>, Option<u64>), &'static str> {
    use user::link::usb as wire;
    if usb::off(boot) {
        return Ok((None, None));
    }
    let (function, memory, pages) = usb::claim(CONTROL_SLOT as u64)?;
    // This program has no place to spare: nothing of a start that does not
    // happen is kept.
    let endpoint = create_endpoint(BUDGET).ok();
    let stick = endpoint.and_then(|endpoint| derive(endpoint, SEND | GRANT, 0).ok());
    let (Some(endpoint), Some(stick)) = (endpoint, stick) else {
        for held in [Some(function), Some(memory), endpoint].into_iter().flatten() {
            delete(held).map_err(|_| "could not delete")?;
        }
        return Err("no stick endpoint");
    };
    #[cfg(feature = "stick-save")]
    let (save_endpoint, save) = {
        let made = create_endpoint(BUDGET).ok();
        let save = made.and_then(|made| derive(made, SEND | GRANT, 0).ok());
        let (Some(made), Some(_)) = (made, save) else {
            for held in [Some(function), Some(memory), Some(endpoint), Some(stick), made].into_iter().flatten() {
                delete(held).map_err(|_| "could not delete")?;
            }
            return Err("no save endpoint");
        };
        (made, save)
    };
    #[cfg(not(feature = "stick-save"))]
    let save = None;
    let mut gives = [give(INFO_SLOT as u64, INFO_SLOT as u64, READ, 0); SUPERVISOR_GIVES];
    gives[1] = give(function, wire::SUPERVISOR_FUNCTION, CONTROL, 0);
    gives[2] = give(memory, wire::SUPERVISOR_BAR, READ | user::rights::WRITE, 0);
    gives[3] = give(endpoint, wire::SUPERVISOR_STICK, user::rights::RECEIVE, 0);
    let mut count = 4;
    #[cfg(feature = "stick-save")]
    {
        gives[count] = give(save_endpoint, wire::SUPERVISOR_SAVE, user::rights::RECEIVE, 0);
        count += 1;
    }
    // What types at the shell. The supervisor passes it on to the driver of a
    // keyboard it may use: one on the named port, or by the rule for the
    // others (`nacre_usb::ask`), which it also asks the console through.
    gives[count] = give(keys, wire::SUPERVISOR_KEYS, SEND, 0);
    count += 1;
    gives[count] = give(ask, wire::SUPERVISOR_ASK, SEND, 0);
    count += 1;
    // And what moves the pointer, in a kernel with a mouse's driver.
    if let Some(pointer) = pointer {
        gives[count] = give(pointer, wire::SUPERVISOR_MOUSE, SEND, 0);
        count += 1;
    }
    let mut argument = wire::SUPERVISOR | (pages as u64) << wire::SUPERVISOR_PAGES_SHIFT;
    // The link the network's supervisor calls on, for a USB network adapter.
    if let Some(link) = network {
        gives[count] = give(link, wire::SUPERVISOR_NET_LINK, user::rights::RECEIVE, 0);
        count += 1;
        argument |= wire::SUPERVISOR_NETWORK;
    }
    // There is no options image where the boot volume has no options file.
    for (name, slot) in boot.entries() {
        if SUPERVISOR_IMAGES.contains(&name) {
            gives[count] = give(slot, slot, READ, 0);
            count += 1;
        }
    }
    // The root task's program is in the image named for the network's supervisor.
    let program = boot.image("netroot");
    let started = start_image_kept(program, "usbroot", argument, &gives[..count], USBROOT_PAGES, DEEP_STACK_PAGES, true, &mut |_| {});
    for held in [function, memory, endpoint] {
        delete(held).map_err(|_| "could not delete")?;
    }
    #[cfg(feature = "stick-save")]
    delete(save_endpoint).map_err(|_| "could not delete")?;
    let Some((child, budget)) = started else {
        if let Some(save) = save {
            delete(save).map_err(|_| "could not delete")?;
        }
        delete(stick).map_err(|_| "could not delete")?;
        return Err("the USB supervisor did not start");
    };
    for held in [child, budget] {
        delete(held).map_err(|_| "could not delete")?;
    }
    // A kernel with no stick's driver (a desktop's) has nothing behind the endpoint.
    if boot.image("usbdisk").is_empty() {
        delete(stick).map_err(|_| "could not delete")?;
        return Ok((None, save));
    }
    Ok((Some(stick), save))
}

/// The images the USB supervisor is given, where the boot volume has them.
#[cfg(not(feature = "usb-report"))]
const SUPERVISOR_IMAGES: [&str; 8] = ["xhci", "usbkbd", "usbmouse", "usbdisk", "usbread", "usbput", "files", "options"];
/// Room for every capability the supervisor can be given: info, function, bar, stick, save, keys, what asks of devices, pointer, the
/// network link, and the images. Whoever gives it one more adds it here.
#[cfg(not(feature = "usb-report"))]
const SUPERVISOR_GIVES: usize = 9 + SUPERVISOR_IMAGES.len();
// `start_image_kept` adds the budget and what prints.
#[cfg(not(feature = "usb-report"))]
const _: () = assert!(SUPERVISOR_GIVES + 2 <= abi::SLOTS);

/// Its own memory (1,024 pages), `xhci`'s budget (2,560), `usbkbd`'s (256),
/// `usbdisk`'s (1,024), 2,048 in `usbread`'s place (`usbput`'s where files are saved, the file service of a stick's
/// Pearl partition where one is there) and 256 to spare.
#[cfg(not(feature = "usb-report"))]
const USBROOT_PAGES: usize = 7168;

/// This program as the USB supervisor: until USB is given up.
#[cfg(not(feature = "usb-report"))]
#[inline(never)]
fn usb_supervisor(boot: &Boot, argument: u64) -> Result<(), &'static str> {
    use user::link::usb as wire;
    usb::serve(
        boot,
        wire::SUPERVISOR_FUNCTION,
        wire::SUPERVISOR_BAR,
        ((argument & !wire::SUPERVISOR_NETWORK) >> wire::SUPERVISOR_PAGES_SHIFT) as usize,
        Some(wire::SUPERVISOR_KEYS),
        (!boot.image("usbmouse").is_empty()).then_some(wire::SUPERVISOR_MOUSE),
        true,
        argument & wire::SUPERVISOR_NETWORK != 0,
    )
}

/// Deletes the capabilities to images that are not started again, which unmaps
/// them: beside the shell, this program needs the slots to supervise the disk,
/// and to start its services anew.
fn forget_images(boot: &Boot, names: &[&str]) -> Result<(), &'static str> {
    for name in names {
        boot.forget(name).map_err(|_| "could not delete an image")?;
    }
    Ok(())
}

/// Whether a network card's claim will take it: the one rule for the choice of
/// the driver and for the driver's claim, so that a card which would be refused
/// hides no good one. `vnet`, unlike `igb`, takes no card that shares its
/// group.
fn may_hand_out(function: &user::PciFunction) -> bool {
    use abi::dma::quality::{CONFINED, SHARED, TRUSTED};
    let shares = function.quality & SHARED != 0 && nacre_virtio::net::is_net(function.vendor, function.device).is_ok();
    function.reason == 0 && function.quality & TRUSTED == 0 && function.quality & CONFINED != 0 && !shares
}

/// Where a kernel carries both network drivers, the one whose card is not there
/// is given up: from here the images say which there is, as in a kernel that
/// carries one.
fn choose_network_driver(boot: &Boot) -> Result<(), &'static str> {
    if boot.image("vnet").is_empty() || boot.image("igb").is_empty() {
        return Ok(());
    }
    let functions = (0..).map_while(|index| {
        let function = user::pci_info(CONTROL_SLOT as u64, index, 0).ok().flatten()?;
        Some((function.vendor, function.device, may_hand_out(&function)))
    });
    let other = if nacre_igb::device::driver_for(functions) == "vnet" { "igb" } else { "vnet" };
    forget_images(boot, &[other])
}

/// Whether there is a virtio-blk function, one that may be driven or not.
fn virtio_blk_there() -> bool {
    let mut index = 0;
    while let Ok(Some(function)) = user::pci_info(CONTROL_SLOT as u64, index, 0) {
        let decided = nacre_blk::decide(function.vendor, function.device, function.quality);
        if !matches!(decided, nacre_blk::BeforeClaim::Refuse(nacre_blk::Refuse::NotBlock)) {
            return true;
        }
        index += 1;
    }
    false
}

/// What the shell of `full` is to say of its files (`link::shell`), 0 in any
/// other kernel.
static SHELL_SAYS: AtomicU64 = AtomicU64::new(0);

/// Where a kernel carries both disk drivers beside the shell (`full`), the one
/// that is not to run is given up. virtio-blk's is kept where there is such a
/// disk, whatever NVMe drive is beside it, and where there is no disk, so that
/// its driver says so. NVMe's is kept where there is a drive it may claim and
/// no virtio-blk.
fn choose_disk_driver(boot: &Boot) -> Result<(), &'static str> {
    use user::link::shell as wire;
    if boot.image("block").is_empty() || boot.image("nvme").is_empty() {
        return Ok(());
    }
    // A kernel with both is `full`, whose shell says where its files are.
    SHELL_SAYS.fetch_or(wire::SAYS_FILES, Relaxed);
    let note = |number: u64| SHELL_SAYS.fetch_or(number << wire::NOTE_SHIFT, Relaxed);
    if virtio_blk_there() {
        return forget_images(boot, &["nvme"]);
    }
    let options = nacre_usb::options::parse(boot.image("options"));
    if options.nvme_off {
        note(wire::NOTE_OFF);
        println!("root: nvme: off, as the boot options say");
        return forget_images(boot, &["nvme"]);
    }
    if nvme_there() {
        // The drive is used: what may have been meant to stop that is said.
        if options.not_opened {
            note(wire::NOTE_NOT_OPENED);
        } else if options.cut {
            note(wire::NOTE_CUT);
        } else if options.unknown {
            note(wire::NOTE_UNKNOWN);
        }
        println!("root: the disk is the NVMe drive");
        return forget_images(boot, &["block"]);
    }
    let mut index = 0;
    while let Ok(Some(function)) = user::pci_info(CONTROL_SLOT as u64, index, 0) {
        if function.class == 0x01_0802 {
            println!("root: there is an NVMe drive that is not confined by the IOMMU: it is not driven");
            break;
        }
        index += 1;
    }
    forget_images(boot, &["nvme"])
}

/// The console and the shell; with a `full` kernel the disk, the file
/// service on it and the shell as its client, for as long as the shell runs. A
/// disk that cannot be used leaves a shell without files.
#[inline(never)]
fn interactive(boot: &Boot) -> Result<(), &'static str> {
    #[cfg(feature = "usb-crash-test")]
    supervise_storage::set_off_fault(boot.image("options"));
    // Before the console starts: that is when this program's slots are fewest.
    choose_disk_driver(boot)?;
    let adapter = adapter_port(boot);
    match adapter {
        // No card is claimed, so it stays as the firmware left it.
        Some(_) => {
            println!("root: usb-net= names a port: the network card is not used");
            let cards: &[&str] = if boot.image("igb").is_empty() { &["vnet"] } else { &["vnet", "igb"] };
            forget_images(boot, cards)?;
        }
        None => {
            if !boot.image("usbnet").is_empty() {
                forget_images(boot, &["usbnet"])?;
            }
            choose_network_driver(boot)?;
        }
    }
    let console = start_console(boot)?;
    forget_images(boot, &["console"])?;
    // A kernel with the USB keyboard's driver (`full`): the capability that may
    // send the console `KEYS` is made before the shell gets the console.
    let keys = if boot.image("usbkbd").is_empty() {
        None
    } else {
        let badge = console::protocol::KEYS_BADGE;
        Some(derive(console, SEND | GRANT, badge).map_err(|_| "no capability for the keyboard's keys")?)
    };
    // And the one the USB supervisor asks of devices with (`usbask.rs`).
    let ask = if keys.is_none() {
        None
    } else {
        let badge = console::protocol::DEVICE_BADGE;
        Some(derive(console, SEND | GRANT, badge).map_err(|_| "no capability to ask of devices")?)
    };
    // The same for the pointer, in a kernel with the USB mouse's driver.
    let pointer = if boot.image("usbmouse").is_empty() {
        None
    } else {
        let badge = console::protocol::MOUSE_BADGE;
        Some(derive(console, SEND | GRANT, badge).map_err(|_| "no capability for the mouse's pointer")?)
    };
    let mut network = None;
    // The root task's end of the link between the two supervisors, until both
    // have theirs.
    let mut link = None;
    // A desktop with USB has this program's image for the USB supervisor, and no network's drivers.
    let cards = ["vnet", "igb", "usbnet"].iter().any(|name| !boot.image(name).is_empty());
    if cards && !boot.image("netroot").is_empty() {
        let started = match adapter {
            Some(port) => {
                let made = create_endpoint(BUDGET).map_err(|_| "no link endpoint")?;
                link = Some(made);
                start_adapter_network(boot, made, port)
            }
            None => start_network(boot),
        };
        match started {
            Ok(grant) => network = Some(grant),
            Err(what) => println!("root: no network: {what}"),
        }
    }
    // The shell's clock, whatever else the kernel has: a time that is wrong is seen and put right where there is no network.
    let clock = match derive(CLOCK_SLOT as u64, READ | WRITE, 0) {
        Ok(wall) => Some(wall),
        Err(_) => {
            println!("root: no date: could not derive the clock");
            None
        }
    };
    // The shell is given the generator, read only, in every kernel that has a shell: to give every program it starts, and to lend `tls`
    // with the clock, one fetch at a time (`fetch https://`).
    let entropy = match derive(ENTROPY_SLOT as u64, READ, 0) {
        Ok(entropy) => Some(entropy),
        Err(_) => {
            println!("root: no random numbers for programs: could not derive the generator");
            None
        }
    };
    let tls = network.is_some() && clock.is_some() && entropy.is_some() && !boot.image("tls").is_empty();
    // The network's supervisor has its own capability to the generator, and
    // nothing here reads it or the clock again.
    for slot in [ENTROPY_SLOT, CLOCK_SLOT] {
        delete(slot as u64).map_err(|_| "could not delete")?;
    }
    // Before the disk, which may take long to be given up.
    let usb = keys.is_some();
    #[cfg_attr(feature = "usb-report", allow(unused_mut))]
    let (mut stick, mut save) = (None, None);
    #[cfg(not(feature = "usb-report"))]
    if let (Some(keys), Some(ask)) = (keys, ask) {
        // Without a network there is nobody at the other end.
        match start_usb(boot, keys, ask, pointer, link.filter(|_| network.is_some())) {
            Ok(grants) => (stick, save) = grants,
            Err(what) => println!("root: no USB: {what}"),
        }
        delete(keys).map_err(|_| "could not delete")?;
        delete(ask).map_err(|_| "could not delete")?;
        if let Some(pointer) = pointer {
            delete(pointer).map_err(|_| "could not delete")?;
        }
        forget_images(boot, &["xhci", "usbkbd", "usbmouse", "usbdisk", "usbread", "options"])?;
        #[cfg(feature = "stick-save")]
        forget_images(boot, &["usbput"])?;
    }
    // A USB supervisor that did not start leaves the link gone, which the
    // network's sees.
    if let Some(link) = link {
        delete(link).map_err(|_| "could not delete")?;
    }
    // Both supervisors are this program's image.
    forget_images(boot, &["netroot"])?;
    let terminal = Cell::new(Some(Terminal { console, network, usb, stick, save, clock, entropy, tls }));
    if !(boot.image("block").is_empty() && boot.image("nvme").is_empty())
        && let Err(what) = virtio(boot, &terminal)
    {
        println!("root: the disk's file system stopped: {what}");
    }
    if let Some(terminal) = terminal.take() {
        println!("root: no file system; the shell starts without one");
        start_shell(boot, terminal, None, None)?;
    }
    Ok(())
}

/// Pages of the file service, by the memory that is free when the root task
/// starts (`docs/filesystem-service.md`, "Who holds how much"):
///
/// | Free at the start | Budget | Why |
/// |---|---|---|
/// | under 384 MiB | 32 MiB | the least it works in: its pool where that is in memory (4 MiB), eight sessions' buffers, their tables, and a heap for all that it holds at once (`files/tests/memory.rs`) |
/// | 384 MiB or more | 48 MiB | the rest is for the map of the drive's free space, which grows with the number of its pieces |
/// | 512 MiB or more | 64 MiB | as above |
///
/// Above 32 MiB it is never more than an eighth of the free memory, so of the
/// machine's. A machine with less than 256 MiB free gives it more than that:
/// the service does not work in less.
const FILES_PAGES: usize = 8192;
const FILES_PAGES_MIDDLE: usize = 12288;
const FILES_PAGES_MOST: usize = 16384;
/// The step taken, once, before anything is started: a restart of the service
/// gets what the first start did.
static FILES_BUDGET: AtomicUsize = AtomicUsize::new(FILES_PAGES);

/// The pages of the shell's budget, which grow with what is free at the start
/// (`console::shell::pool_pages`; `docs/filesystem-service.md`, "The shell's
/// memory").
static SHELL_BUDGET: AtomicUsize = AtomicUsize::new(user::link::shell::PAGES);

fn files_pages() -> usize {
    FILES_BUDGET.load(Relaxed)
}

/// Sets [`files_pages`] and [`SHELL_BUDGET`] by what is free now, and says it.
fn choose_pages() {
    let free = left(BUDGET);
    let pages = [FILES_PAGES_MOST, FILES_PAGES_MIDDLE].into_iter().find(|&pages| free / 8 >= pages).unwrap_or(FILES_PAGES);
    FILES_BUDGET.store(pages, Relaxed);
    println!("root: the file service has {} MiB", pages / 256);
    let shell = console::shell::pool_pages(free, user::link::shell::PAGES);
    if shell > user::link::shell::PAGES {
        SHELL_BUDGET.store(shell, Relaxed);
        println!("root: the shell has {} MiB", shell / 256);
    }
}
/// How long the file service's test may take, on an emulator.
const FILES_PATIENCE: u64 = 120_000_000_000;
/// The grant of the test's clients: every right over the root folder
/// (`nacre_fs::Rights`), and a number above them to tell clients apart.
const FILES_GRANT: u64 = 0x1_0000 | 0x7ff;

/// Starts `name` from the image `image` on a budget of its own, which is
/// kept so that it can be destroyed: the child and the budget.
fn start_kept(boot: &Boot, name: &str, image: &str, argument: u64, capabilities: &[Give], pages: usize) -> Result<(u64, u64), &'static str> {
    start_kept_then(boot, name, image, argument, capabilities, pages, &mut |_| {})
}

fn start_kept_then(boot: &Boot, name: &str, image: &str, argument: u64, capabilities: &[Give], pages: usize,
                   ready: &mut dyn FnMut(u64)) -> Result<(u64, u64), &'static str> {
    let budget = split(BUDGET, pages).map_err(|_| "no budget")?;
    let mut gives = [give(budget, abi::BUDGET_SLOT as u64, SPEND, 0); 8];
    gives[..capabilities.len()].copy_from_slice(capabilities);
    let badge = if TAGGED.load(Relaxed) { abi::print::badge(name) } else { 0 };
    gives[capabilities.len() + 1] = printing(badge);
    let program = Program {
        name,
        image: boot.image(image),
        argument,
        capabilities: &gives[..capabilities.len() + 2],
        starts_programs: false,
    };
    let spawned = spawn_then(&program, budget, ready).map_err(|_| "could not start it")?;
    let _ = delete(spawned.thread);
    Ok((spawned.child, budget))
}

/// The file service on a pool in memory (`docs/filesystem-service.md`), and
/// its test. A client is ended in the middle of a transaction first, by the
/// destruction of its budget. A second client then fills every session and
/// exits on its own, between requests. The test finds the service there,
/// with what each client committed and nothing of what either had open.
/// Alone, as the checks before it are: the clients run one after another,
/// and each is gone before the next starts.
fn files(boot: &Boot) -> Result<(), &'static str> {
    use user::files::wiring;
    let endpoint = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    // What the clients are given is derived from this one, which cannot
    // receive: when the service ends, nothing else holds the endpoint open,
    // and a client that calls is told so.
    let grants = derive(endpoint, SEND | GRANT, 0).map_err(|_| "no capability for grants")?;
    let report = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
    let service = [give(endpoint, wiring::SERVICE, ALL, 0), give(CLOCK_SLOT as u64, wiring::CLOCK, READ, 0)];
    // On the deep stack, as the service on a partition: opening a pool, which
    // a failed request does, is deeper than 16 KiB.
    let (served, service_budget) = start_on_kept(boot, "files", wiring::ROLE_SERVICE as u64, &service, files_pages(),
        DEEP_STACK_PAGES, &mut |_| {})
        .ok_or("the file service did not start")?;
    // This program has few slots left beside the images': nothing is kept
    // that is not needed again. The service's budget is what ends it.
    for slot in [endpoint, served] {
        delete(slot).map_err(|_| "could not delete")?;
    }

    let client = [give(grants, wiring::SERVICE, SEND | GRANT, FILES_GRANT), give(report, wiring::REPORT, SEND, 0)];
    let (victim, victim_budget) = start_kept(boot, "fileclient", "files", wiring::ROLE_VICTIM as u64, &client, PAGES)?;
    let got = receive(report, answer, 0, clock() + FILES_PATIENCE);
    if !matches!(got, Ok(ref got) if got.message.label == wiring::READY) {
        return Err("the file service's client did not say it was ready");
    }
    reply(answer, &Message::new(wiring::READY, [0; 4])).map_err(|_| "could not answer")?;
    // It writes without pause now. A few milliseconds on, it is gone.
    // Spun on purpose: this core stays busy for the few milliseconds, so the
    // client is ended while it writes, whatever core it is on.
    let until = clock() + 5_000_000;
    while clock() < until {}
    destroy(victim_budget).map_err(|_| "could not destroy the client's budget")?;
    if domain_info(victim) != Err(Error::Gone) {
        return Err("something of the client is left");
    }
    for slot in [victim, victim_budget, report, answer] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    println!("root: ended a client of the file service in the middle of a transaction");

    // Every place, then the domain ends while the service is waiting. The
    // budget is destroyed only after the domain has ended: that is cleanup,
    // and the idle rule (60 seconds) has no time to free a place instead.
    let report = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
    let between_client = [give(grants, wiring::SERVICE, SEND | GRANT, FILES_GRANT), give(report, wiring::REPORT, SEND, 0)];
    let (between, between_budget) =
        start_kept(boot, "filebetween", "files", wiring::ROLE_BETWEEN as u64, &between_client, PAGES)?;
    let got = receive(report, answer, 0, clock() + FILES_PATIENCE);
    if !matches!(got, Ok(ref got) if got.message.label == wiring::READY) {
        return Err("the client that should exit between requests did not say it was ready");
    }
    reply(answer, &Message::new(wiring::READY, [0; 4])).map_err(|_| "could not answer")?;
    let give_up = clock() + 2_000_000_000;
    loop {
        let info = domain_info(between).map_err(|_| "no information")?;
        if info.state == abi::domain::state::ENDED {
            break;
        }
        if clock() > give_up {
            return Err("the client that should have exited between requests did not");
        }
        sleep_until(clock().saturating_add(1_000_000));
    }
    destroy(between_budget).map_err(|_| "could not destroy the exited client's budget")?;
    for slot in [between, between_budget, report, answer] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    println!("root: a client of the file service exited between requests");

    let mut reservation = None;
    let (test, test_budget) = start_kept_then(boot, "filetest", "files", wiring::ROLE_TEST as u64,
        &client[..1], PAGES, &mut |child| {
            reservation = Some(user::pager::create(child, wiring::REGION_AT.in_child(user::spawn::child_base(), 4096), 1,
                abi::access::READ_ONLY, FILES_PATIENCE).and_then(|region| {
                domain_give(child, region, wiring::REGION, user::rights::PAGE, 0)?;
                Ok(region)
            }));
        })?;
    let region = reservation.ok_or("test not prepared")?.map_err(|_| "no file region")?;
    let give_up = clock() + FILES_PATIENCE;
    loop {
        let info = domain_info(test).map_err(|_| "no information")?;
        if info.state == abi::domain::state::ENDED {
            break;
        }
        if clock() > give_up {
            let _ = destroy(test_budget);
            let _ = destroy(service_budget);
            return Err("the file service's test did not end");
        }
        sleep_until(clock().saturating_add(1_000_000));
    }
    delete(region).map_err(|_| "could not release file region")?;
    destroy(test_budget).map_err(|_| "could not destroy the test's budget")?;
    for slot in [test, test_budget] {
        delete(slot).map_err(|_| "could not delete")?;
    }

    // The first program whose grant has a cap (`docs/design-storage-fairness.md`),
    // with a number of its own, beside a grant without.
    let capped = user::files::proto::capped(FILES_GRANT + 0x1_0000, wiring::GREEDY_MIB);
    let both = [give(grants, wiring::SERVICE, SEND | GRANT, capped), give(grants, wiring::OTHER, SEND | GRANT, FILES_GRANT)];
    let (greedy, greedy_budget) = start_kept(boot, "filegreedy", "files", wiring::ROLE_GREEDY as u64, &both, PAGES)?;
    let give_up = clock() + FILES_PATIENCE;
    while domain_info(greedy).map_err(|_| "no information")?.state != abi::domain::state::ENDED {
        if clock() > give_up {
            let _ = destroy(greedy_budget);
            let _ = destroy(service_budget);
            return Err("the client with a cap did not end");
        }
        sleep_until(clock() + 1_000_000);
    }
    destroy(greedy_budget).map_err(|_| "could not destroy the capped client's budget")?;
    // Had the service stopped by itself it would have said so, and the
    // matrix looks for that line.
    destroy(service_budget).map_err(|_| "could not destroy the file service's budget")?;
    for slot in [service_budget, greedy, greedy_budget, grants] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    println!("root: the file service ran its test and went with its budget");
    Ok(())
}

/// What the programs are wired with: the slots of this program's objects.
struct Wires {
    channel: u64,
    ring: u64,
    ready: u64,
    space: u64,
    service: u64,
}

fn wires() -> Result<Wires, Error> {
    Ok(Wires {
        channel: create_endpoint(BUDGET)?,
        ring: allocate(1)?,
        ready: create_notification(BUDGET)?,
        space: create_notification(BUDGET)?,
        service: create_endpoint(BUDGET)?,
    })
}

/// How long the storage manager may take, including the driver's own waits.
const VIRTIO_PATIENCE: u64 = 60_000_000_000;
/// The longest `wait_ended` sleeps between two looks.
const LONGEST_PAUSE: u64 = 100_000_000;

/// Starts the driver, the storage manager, the EFI updater, and the file
/// service on the data partition.
/// `terminal` holds something when the client is to be the shell,
/// which takes it.
#[inline(never)]
fn virtio(boot: &Boot, terminal: &Cell<Option<Terminal>>) -> Result<(), &'static str> {
    // The NVMe driver's endpoint, until the drive has been shut down: when
    // something fails on the way, the drive is still shut down before this
    // returns, so that a failed run does not end with power cut at a drive
    // with a volatile cache full.
    let mut asked = None;
    // The budgets of the storage manager, the first file service and the
    // first disk driver: given back on every way out of the first start, so
    // that the shell has its share left however it ended.
    let mut kept = [None; 3];
    let result = virtio_steps(boot, &mut asked, terminal, &mut kept);
    if let Some(endpoint) = asked
        && result.is_err()
    {
        // A driver that cannot write leaves nothing to shut down. The first start of
        // the file service may have failed to finish, and no shell has the files to ask.
        if (nvme_shutdown(endpoint).is_err() || supervise_storage::first_in_doubt()) && cfg!(feature = "nvme-write") {
            SHELL_SAYS.fetch_or(user::link::shell::DISK_IN_DOUBT, Relaxed);
        }
    } else if result.is_err() && virtio_blk_there() {
        // Its driver, or the file service, may have begun to write.
        SHELL_SAYS.fetch_or(user::link::shell::DISK_IN_DOUBT, Relaxed);
    }
    // After the drive's shutdown: the driver's budget goes last.
    for (at, budget) in kept.into_iter().enumerate() {
        // The driver's budget of a first start that went well is its supervisor's.
        if let Some(budget) = budget
            && (at < 2 || result.is_err())
        {
            gone(budget);
        }
    }
    result
}

#[inline(never)]
fn virtio_steps(
    boot: &Boot,
    asked: &mut Option<u64>,
    terminal: &Cell<Option<Terminal>>,
    kept: &mut [Option<u64>; 3],
) -> Result<(), &'static str> {
    use user::files::wiring;
    // The NVMe driver instead, where there is a function it may have
    // (docs/design-nvme.md). The EFI partition of such a disk is another
    // system's: it is handed out read-only and nothing updates it.
    let nvme = !boot.image("nvme").is_empty() && nvme_there();
    let driver_ep = create_endpoint(BUDGET).map_err(|_| "virtio-blk could not make an endpoint")?;
    let client_ep = create_endpoint(BUDGET).map_err(|_| "could not make a client endpoint")?;
    let files_ep = create_endpoint(BUDGET).map_err(|_| "could not make a files endpoint")?;
    // The function is claimed here and kept, so that the end of a driver
    // instance does not spend it and the next can have it
    // (`docs/restart-r5.md`).
    let function = supervise_storage::claim_function(nvme);
    // The NVMe driver's bring-up is deeper than the usual first stack allows
    // with any margin.
    let first = supervise_storage::start_driver(boot, nvme, driver_ep, function, None, supervise_storage::FIRST_INSTANCE[0], false, nacre_blk::driver::SERVE)
        .ok_or("the disk driver did not start")?;
    let driving = first.domain;
    kept[2] = Some(first.budget);
    let mut driver = Some(first);
    if nvme {
        *asked = Some(driver_ep);
    }
    // Reading the disk and validating GPT can outlast a client's first
    // request deadline. Start those clocks only when store can receive.
    let partitions = create_notification(BUDGET).map_err(|_| "no storage readiness notification")?;
    // The clients hold the driver's endpoint badged already: a holder may add
    // a badge once, so an unbadged one could derive the shutdown badge.
    let store_cap = derive(driver_ep, SEND | GRANT, nacre_blk::CLIENT_BADGE).map_err(|_| "could not badge the driver for the storage manager")?;
    // The storage manager hands out partitions' ranges: it holds the badge
    // that may ask for `RANGE` and nothing else (not `SHUTDOWN`, not `RELEASE`).
    let range_cap = derive(driver_ep, SEND, nacre_blk::RANGE_BADGE).map_err(|_| "could not badge the driver for the storage manager's ranges")?;
    let manager = [
        give(partitions, 2, SIGNAL, 1),
        give(store_cap, 0, SEND | GRANT, 0),
        give(client_ep, 1, RECEIVE, 0),
        give(range_cap, 3, SEND, 0),
    ];
    let (store, store_budget) = start_on_kept(boot, "store", u64::from(nvme), &manager, 2048, STACK_PAGES, &mut |_| {})
        .ok_or("storage manager did not start")?;
    kept[0] = Some(store_budget);
    // The child holds its own; this slot is for the next capability.
    delete(store_cap).map_err(|_| "could not release the storage manager's capability")?;
    delete(range_cap).map_err(|_| "could not release the storage manager's range capability")?;
    // `store` makes a handful of driver calls (INFO, OPEN, the table's reads),
    // each answered within `DRIVER_CALL_WAIT_NS` or failed; the first failure
    // ends its discovery. So one call at its longest, then the time to give up
    // and exit, bounds the wait; slow successes are not what this is for.
    // It says 1; that it ended instead, which it does when there is no table to
    // serve, is 2.
    user::domain_notify(store, partitions, 2).map_err(|_| "could not ask to be told of the storage manager's end")?;
    // Beside the shell, the driver's own end is heard too: it ends at once on
    // a drive it refuses, or where there is none, and the storage manager's
    // call to it would be waited out, with no shell, for a minute and more.
    let shell = terminal.get().is_some();
    if shell {
        user::domain_notify(driving, partitions, 4).map_err(|_| "could not ask to be told of the driver's end")?;
    }
    let said = wait_until(partitions, 0, clock().saturating_add(2 * nacre_blk::DRIVER_CALL_WAIT_NS))
        .map_err(|_| "storage manager did not finish partition discovery")?;
    if said & 4 != 0 {
        // Nothing serves that endpoint now: nothing is asked of it, and what
        // waits on it is ended.
        *asked = None;
        let _ = domain_end(store);
        return Err("the disk driver ended");
    }
    if said & 1 == 0 {
        return Err("the storage manager found nothing to serve");
    }
    delete(partitions).map_err(|_| "could not release storage readiness notification")?;
    let esp_cap = derive(client_ep, SEND | GRANT, 1).map_err(|_| "could not badge the EFI partition")?;
    let data_cap = derive(client_ep, SEND | GRANT, 2).map_err(|_| "could not badge the data partition")?;
    // With the shell for a client nothing is tested or updated on the way: the
    // first start only makes a pool on an empty partition.
    let esp = if nvme || shell {
        None
    } else {
        let esp = start(boot, "esp", 0, &[give(esp_cap, 0, SEND | GRANT, 0)], PAGES);
        Some(esp.ok_or("the EFI updater did not start")?)
    };
    let grants = derive(files_ep, SEND | GRANT, 0).map_err(|_| "no capability for grants")?;
    // The file service's data goes to the driver, over the partition's kernel
    // range, in a session of its own badge; the storage manager is its source
    // of the partition's facts and of that range, and is on no data path
    // (`docs/design-storage-perf.md` S2).
    // The driver binds the file service's first session to the partition before the service starts: without it the
    // `OPEN` is refused, and the whole disk is never opened to it (`nacre_blk::op::PIN`). What `store` says of the
    // partition is what is bound; a disk with no partition of the pool type has none, and the service opens nothing.
    // A volume may have other partitions on the disk: each has a session, a
    // binding and an endpoint of its own (`docs/design-strands.md` 7.1).
    let others = pin_first(data_cap, driver_ep, 0)?;
    let mut more = [0u64; wiring::PARTS_MOST - 1];
    for (n, cap) in more[..others].iter_mut().enumerate() {
        *cap = derive(client_ep, SEND | GRANT, 3 + n as u64).map_err(|_| "could not badge another partition of the volume")?;
        pin_first(*cap, driver_ep, n as u32 + 1)?;
    }
    let more = &more[..others];
    // Without a badge: each of the service's own copies has one.
    let first_driver = derive(driver_ep, SEND | GRANT, 0).map_err(|_| "could not badge the driver for the file service's first start")?;
    let mut service = [give(files_ep, 0, 0, 0); 3 + 2 * wiring::PARTS_MOST];
    service[0] = give(files_ep, wiring::SERVICE, ALL, 0);
    service[1] = give(first_driver, 2, SEND | GRANT, nacre_blk::FIRST_FILES_BADGE);
    service[2] = give(data_cap, 3, SEND, 0);
    for (n, cap) in more.iter().enumerate() {
        let (to_driver, to_store) = wiring::part_slots(n + 1);
        service[3 + 2 * n] = give(first_driver, to_driver, SEND | GRANT, nacre_blk::part_badge(nacre_blk::FIRST_FILES_BADGE, n as u32 + 1));
        service[4 + 2 * n] = give(*cap, to_store, SEND, 0);
    }
    let count = disktime::give_to(&mut service, 3 + 2 * others);
    let argument = wiring::ROLE_DISK_SERVICE as u64 | (others as u64) << wiring::OTHERS_SHIFT;
    let (files, files_budget) = start_files_kept(boot, argument, &service[..count]).ok_or("the file service did not start")?;
    kept[1] = Some(files_budget);
    delete(first_driver).map_err(|_| "could not release the file service's first capability")?;
    if shell {
        forget_images(boot, &["store"])?;
        first_open(grants)?;
        supervise_storage::finish_first(grants, nvme);
        delete(esp_cap).map_err(|_| "virtio-blk could not delete")?;
        domain_end(files).map_err(|_| "the file service did not end")?;
        wait_ended(files, "the file service did not end")?;
        delete(files).map_err(|_| "virtio-blk could not delete")?;
        let ranges = take_ranges(data_cap, more);
        let unknown = supervise_storage::Partitions::UNKNOWN;
        let partitions = ranges.as_ref().map_or(unknown, |ranges| known_partitions(client_ep, driver_ep, ranges));
        domain_end(store).map_err(|_| "storage manager did not end")?;
        wait_ended(store, "storage manager did not end")?;
        // Its session and the file service's first, as below. The supervisor
        // retries what fails here.
        for badge in first_badges(others) {
            let _ = (0..2).any(|_| supervise_storage::release_session(driver_ep, badge));
        }
        // Their budgets go after the sessions are released: a write of theirs still in
        // flight must not meet a window that is gone (`reap_files_instance`).
        gone(files_budget);
        gone(store_budget);
        kept[0] = None;
        kept[1] = None;
        for held in [store, client_ep, data_cap].into_iter().chain(more.iter().copied()) {
            delete(held).map_err(|_| "virtio-blk could not delete")?;
        }
        // Whether it takes writes is the supervisor's to say: it knows what
        // the file service's range carries.
        if SHELL_SAYS.load(Relaxed) != 0 && nvme {
            SHELL_SAYS.fetch_or(user::link::shell::ON_NVME, Relaxed);
        }
        // Nothing here hands the driver back: this program ends when the shell
        // does, which is never, and what a commit made durable stays so.
        let first = driver.take().ok_or("no driver")?;
        let ranges = ranges?;
        // The supervisor has the driver and its budget from here.
        kept[2] = None;
        return supervise_storage::run(boot, nvme, files_ep, grants, driver_ep, function, first, ranges, partitions, terminal).0;
    }
    // The `storage-bench` kernel's marker: the client on the data partition
    // is the bench, not the boot counter (`docs/storage-bench.md`).
    let bench = !boot.image("sbench").is_empty();
    let note = start(
        boot,
        "files",
        if bench {
            wiring::ROLE_BENCH as u64
        } else if supervise_storage::test_options(boot).is_empty() {
            wiring::ROLE_NOTE as u64
        } else {
            // A restart or rewire line: its stick has options.
            wiring::ROLE_NOTE as u64 | wiring::NOTE_SHORT
        },
        &[give(grants, wiring::SERVICE, SEND | GRANT, FILES_GRANT)],
        PAGES,
    )
    .ok_or("the data partition client did not start")?;
    // This program has few slots, and a supervised driver and service keep
    // several: what is done with is let go as soon as it is.
    delete(esp_cap).map_err(|_| "virtio-blk could not delete")?;
    if let Some(esp) = esp {
        wait_ended(esp, "the EFI updater did not end")?;
        delete(esp).map_err(|_| "virtio-blk could not delete")?;
    }
    // A pool the size of a laptop's partition takes the client longer than a
    // test's, in an emulator most of all.
    wait_ended_for(note, "the data partition client did not end", 10 * VIRTIO_PATIENCE)?;
    // The bench's client holds a buffer and a heap: given back now, for the
    // second start of the file service (the other client is small).
    delete(note).map_err(|_| "could not release the data partition client")?;
    domain_end(files).map_err(|_| "the file service did not end")?;
    wait_ended(files, "the file service did not end")?;
    delete(files).map_err(|_| "virtio-blk could not delete")?;
    // Both ranges, while the storage manager is still the driver's client.
    // A disk with no partition of the pool type has none to hand out.
    let ranges = match take_ranges(data_cap, more) {
        Ok(ranges) => Some(ranges),
        Err(what) => {
            println!("root: no range for the data partition ({what}); the file service is not started again");
            None
        }
    };
    let ready = create_notification(BUDGET).map_err(|_| "could not make a notification")?;
    let go = create_notification(BUDGET).map_err(|_| "could not make a notification")?;
    let bound_cap = derive(client_ep, SEND | GRANT, 1).map_err(|_| "could not badge the EFI partition")?;
    let bound_driver = derive(driver_ep, SEND | GRANT, nacre_blk::CLIENT_BADGE).map_err(|_| "could not badge the driver for the range client")?;
    // A second session for it, beside the first, and the data partition's
    // storage endpoint for a second range (`bound` shows that two sessions at
    // once do not see each other's buffer or range).
    let bound_second = derive(driver_ep, SEND | GRANT, nacre_blk::PROBE_BADGE).map_err(|_| "could not badge the driver for the range client's second session")?;
    let bound = start(
        boot,
        "bound",
        u64::from(nvme) | u64::from(ranges.is_some()) << 1,
        &[
            give(bound_cap, 0, SEND | GRANT, 0),
            give(bound_driver, 1, SEND | GRANT, 0),
            give(ready, 2, SIGNAL, 0),
            give(go, 3, WAIT, 0),
            give(bound_second, 4, SEND | GRANT, 0),
            give(data_cap, 5, SEND, 0),
        ],
        PAGES,
    )
    .ok_or("the range client did not start")?;
    delete(bound_driver).map_err(|_| "could not release the range client's capability")?;
    delete(bound_second).map_err(|_| "could not release the range client's second capability")?;
    let give_up = clock().saturating_add(VIRTIO_PATIENCE);
    wait_until(ready, 0, give_up).map_err(|_| "the range client did not take its range")?;
    domain_end(store).map_err(|_| "storage manager did not end")?;
    signal(go).map_err(|_| "could not release the range client")?;
    wait_ended(bound, "the range client did not end")?;
    // Its sessions, the file service's first and the storage manager's go with
    // their programs: each would hold one of the driver's places (and a
    // dead client's buffer) for the driver's life. The supervisor retries what
    // fails here.
    for badge in first_badges(others) {
        if !(0..2).any(|_| supervise_storage::release_session(driver_ep, badge)) {
            println!("root: the driver did not release a first-start session; it is tried again before the next start");
        }
    }
    // What the first start and its helpers left is not needed again. This
    // program has few slots, and a supervised service keeps several: nor the
    // budgets of the storage manager and the first file service, now that both
    // have ended and their sessions are released.
    gone(files_budget);
    gone(store_budget);
    kept[0] = None;
    kept[1] = None;
    for held in [store, bound, bound_cap, ready, go, client_ep, data_cap].into_iter().chain(more.iter().copied()) {
        delete(held).map_err(|_| "virtio-blk could not delete")?;
    }
    // The pool is already on the partition. This start calls the driver, and
    // is supervised: the root task keeps its budget, the endpoint and an
    // instance node, and starts another instance if this one dies
    // (`docs/design-restart.md` 6.1, `docs/restart-r3.md`).
    let mut again = None;
    if let Some(ranges) = ranges {
        if bench {
            // The bench's reopen start is not supervised: it measures, and a
            // restart would measure something else (`docs/restart-r3.md`). Its
            // volume is one partition.
            unsupervised_files(boot, files_ep, grants, driver_ep, ranges.all()[0], true)?;
            again = Some(ranges);
        } else {
            // The driver is supervised with the file service: a death of
            // either is restarted, the driver's with `files` after it
            // (`docs/restart-r5.md`). What is running comes back.
            let first = driver.take().ok_or("no driver")?;
            let (result, outcome) =
                supervise_storage::run(boot, nvme, files_ep, grants, driver_ep, function, first, ranges, supervise_storage::Partitions::UNKNOWN, terminal);
            driver = outcome.driver;
            // What came back may be another instance, on a budget of its own.
            kept[2] = driver.as_ref().map(|d| d.budget);
            again = Some(outcome.ranges);
            // A given-up pair closed the driver's endpoint: nothing to send a shutdown through.
            if outcome.closed {
                *asked = None;
            }
            result?;
        }
    }
    // An NVMe driver that can write ends the way a drive wants to be ended:
    // flushed and shut down, so that power may be removed. It then ends by
    // itself; one with nothing to shut down is ended here, as the other
    // driver is.
    let shut = nvme && nvme_shutdown(driver_ep).is_ok();
    *asked = None;
    let driver = driver.ok_or("no driver at the end")?;
    // One that shut its drive down and answers that an earlier write failed ends too.
    if !shut {
        match domain_end(driver.domain) {
            Ok(()) | Err(Error::Gone) => {}
            Err(_) => return Err("virtio-blk did not end"),
        }
    }
    wait_ended(driver.domain, "virtio-blk did not end")?;
    // The driver's budget goes with it: its DMA space is emptied and the
    // function it held is detached. The function itself is let go last, which
    // spends it, as the driver's own end did when it claimed it.
    let _ = destroy(driver.budget);
    let again = again.iter().flat_map(supervise_storage::Ranges::all).copied();
    for held in [driver.domain, driver.budget, driver_ep, files_ep, grants].into_iter().chain(again).chain(function)
    {
        delete(held).map_err(|_| "virtio-blk could not delete")?;
    }
    Ok(())
}

/// The badges of the first start's sessions, for a volume with `others` partitions beside the first.
fn first_badges(others: usize) -> impl Iterator<Item = u64> {
    let more = (1..=others as u32).map(|part| nacre_blk::part_badge(nacre_blk::FIRST_FILES_BADGE, part));
    nacre_blk::FIRST_START_BADGES.into_iter().chain(more)
}

/// Asks `store` what the data partition is (`INFO`) and has the driver bind the first file service's session for it, which
/// is partition `part` of the volume. Writes are bound only where the partition and the driver both take them. Answers how
/// many other partitions the volume has.
#[inline(never)]
fn pin_first(data_cap: u64, driver_ep: u64, part: u32) -> Result<usize, &'static str> {
    use nacre_blk::info_flag;
    let asked = call(data_cap, &Message::new(nacre_blk::op::INFO, [0; 4]), 0, clock().saturating_add(VIRTIO_PATIENCE));
    let info = match asked {
        Ok(answer) if answer.label == nacre_blk::answer::OK => answer,
        // No partition of the pool type: there is nothing to bind, and nothing to open.
        Ok(_) => return Ok(0),
        Err(_) => return Err("the storage manager did not say what the data partition is"),
    };
    let others = nacre_store::others_of(info.words[3]) as usize;
    if others >= user::files::wiring::PARTS_MOST {
        return Err("the storage manager says that the volume has more partitions than one may have");
    }
    let write = info.words[3] & (info_flag::READ_ONLY | info_flag::WRITES_REFUSED) == 0;
    let badge = nacre_blk::part_badge(nacre_blk::FIRST_FILES_BADGE, part);
    if supervise_storage::pin_session(driver_ep, badge, info.words[2], info.words[0], write) {
        Ok(others)
    } else {
        Err("the driver would not bind the file service's first session to its partition")
    }
}

/// What the storage manager says of the partitions that are in no volume,
/// checked against the drive's size, as its driver says it, and everything in
/// use on it: the volume's `ranges` and the EFI partition
/// (`docs/design-strands.md` 7.1). Nothing is believed of a record that fails,
/// or that is not told in full. And the numbers of the volume's partitions.
#[inline(never)]
fn known_partitions(client_ep: u64, driver_ep: u64, ranges: &supervise_storage::Ranges) -> supervise_storage::Partitions {
    use nacre_store::free::{Free, Record, FREE_BADGE, FREE_MOST, USED_AT};
    let ask = |endpoint: u64, badge: u64, at: u64| -> Option<[u64; 4]> {
        let asker = derive(endpoint, SEND, badge).ok()?;
        let said = call(asker, &Message::new(nacre_blk::op::INFO, [at, 0, 0, 0]), 0, clock().saturating_add(VIRTIO_PATIENCE));
        let _ = delete(asker);
        said.ok().filter(|said| said.label == nacre_blk::answer::OK).map(|said| said.words)
    };
    let told = || -> Option<Record> {
        let mut told = [Free { number: 0, start: 0, blocks: 0 }; FREE_MOST];
        let count = ask(client_ep, FREE_BADGE, 0)?[3];
        let count = usize::try_from(count).ok().filter(|&count| count <= FREE_MOST)?;
        for (at, entry) in told[..count].iter_mut().enumerate() {
            let [number, start, blocks, _] = ask(client_ep, FREE_BADGE, at as u64)?;
            *entry = Free { number: u32::try_from(number).ok()?, start, blocks };
        }
        if count == 0 {
            return Some(Record::NONE);
        }
        let mut used = [(0, 0); 1 + user::files::wiring::PARTS_MOST];
        // The first: the EFI partition, which the manager cannot serve without.
        let [blocks, _, start, _] = ask(client_ep, 1, 0)?;
        used[0] = (start, blocks);
        for (place, &range) in used[1..].iter_mut().zip(ranges.all()) {
            let info = user::range_info(range).ok()?;
            *place = (info.start, info.blocks);
        }
        let drive = supervise_storage::driver_info(driver_ep)?[1];
        match Record::check(&told[..count], drive, &used[..1 + ranges.all().len()]) {
            Ok(record) => Some(record),
            Err(why) => {
                println!("root: WRONG, what the storage manager says of the free partitions cannot be ({why:?}): none of them can be joined");
                Some(Record::NONE)
            }
        }
    };
    let free = told().unwrap_or_else(|| {
        println!("root: the free partitions are not known: none of them can be joined");
        Record::NONE
    });
    if !free.all().is_empty() {
        println!("root: {} partitions of the drive are in no volume", free.all().len());
    }
    // Only to be shown: one that is not the range's, or is another's too, is not.
    let mut numbers = [0; user::files::wiring::PARTS_MOST];
    for (at, &range) in ranges.all().iter().enumerate() {
        let said = ask(client_ep, FREE_BADGE, USED_AT + at as u64).zip(user::range_info(range).ok());
        let number = said.filter(|([_, start, blocks, _], info)| (*start, *blocks) == (info.start, info.blocks)).and_then(|(said, _)| u32::try_from(said[0]).ok());
        let Some(number) = number else { continue };
        if !numbers.contains(&number) && !free.all().iter().any(|one| one.number == number) {
            numbers[at] = number;
        }
    }
    supervise_storage::Partitions { free, numbers }
}

/// The second start of the file service as it was before R3: no supervision,
/// the client is the bench's reopening one (`bench`) or the second reader. Both
/// the service and the client are given up (deleted) when the client has ended.
fn unsupervised_files(boot: &Boot, files_ep: u64, grants: u64, driver_ep: u64, range: u64, bench: bool) -> Result<(), &'static str> {
    use user::files::wiring;
    let files_driver = derive(driver_ep, SEND | GRANT, nacre_blk::CLIENT_BADGE).map_err(|_| "could not badge the driver for the file service")?;
    let mut direct = [
        give(files_ep, wiring::SERVICE, ALL, 0),
        give(files_driver, 2, SEND | GRANT, 0),
        give(range, 3, READ, 0),
        give(files_ep, 0, 0, 0),
        give(files_ep, 0, 0, 0),
    ];
    let count = disktime::give_to(&mut direct, 3);
    // Whole-disk on purpose: the badge it holds is `store`'s, which reads the disk to find the partition. Test kernels with no shell only.
    let files = start_files(boot, wiring::argument(wiring::ROLE_DISK_RANGE, 1) | wiring::WHOLE_DISK, &direct[..count])
        .ok_or("the file service did not start again")?;
    delete(files_driver).map_err(|_| "could not release the file service's capability")?;
    let reread = start(
        boot,
        "files",
        if bench { wiring::ROLE_BENCH_REOPEN } else { wiring::ROLE_REREAD } as u64,
        &[give(grants, wiring::SERVICE, SEND | GRANT, FILES_GRANT)],
        PAGES,
    )
    .ok_or("the second reader did not start")?;
    wait_ended(reread, "the second reader did not end")?;
    domain_end(files).map_err(|_| "the file service did not end")?;
    for slot in [files, reread] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    Ok(())
}

/// Waits until `deadline` on a notification nothing signals.
fn sleep_until(deadline: u64) {
    if let Ok(never) = create_notification(BUDGET) {
        let _ = wait_until(never, u64::MAX, deadline);
        let _ = delete(never);
    }
}

/// How long `vnet`'s self-test may take, with its own waits.
const NET_PATIENCE: u64 = 60_000_000_000;

/// The virtio-net hand-over (`docs/design-network.md` 4.1, decision 5).
///
/// The root task, not the driver, finds and claims the function, so `vnet`
/// never holds the device control: with `CONTROL_SLOT` a driver could claim
/// any function and take any BAR or interrupt line, and a compromised
/// network driver is the likeliest compromised driver (the network is the
/// attacker, `docs/design-network.md` 3). `vnet` gets exactly three
/// capabilities: the function (`CONTROL`, which attaches a DMA space and asks
/// for its message, and nothing else), the one BAR that holds every virtio
/// structure (read and write, to map it), and an endpoint to receive on. The
/// root task keeps none of the first two.
///
/// Everything that can be refused without spending the function is checked
/// before the claim, as `block` does: the ids (modern virtio-net only), the
/// kernel's mark (`TRUSTED` refused), and that the common, notify and device
/// structures exist and sit in one BAR. A device whose structures span
/// several BARs is refused: QEMU puts them all in one, and one BAR keeps
/// `vnet`'s table and this check small. After the claim the BAR's size is
/// known, and every structure must lie inside it. The features are read by
/// `vnet` after its reset, so a device without `ACCESS_PLATFORM` still costs
/// the function (open question 5).
///
/// With the service (`net`) in the kernel's images, `vnet` serves it; without,
/// `vnet` runs its own self-test (stage N2).
///
/// With `shell`, the endpoint `net` is to serve, all of this goes to a
/// supervisor of its own (`docs/design-shell-net.md`), and it returns once that
/// has taken it.
#[inline(never)]
fn network(boot: &Boot, shell: Option<u64>) -> Result<(), &'static str> {
    if network_driver(boot) == "igb" {
        let device = claim_igb(CONTROL_SLOT as u64)?;
        return run_network(boot, shell, "igb", device);
    }
    use abi::dma::quality::{CONFINED, TRUSTED, WEAKER};
    use nacre_virtio::net::{is_net, Refuse};
    use user::link::vnet::NO_ISR;
    let control = CONTROL_SLOT as u64;
    let mut index = 0;
    // The first card that may be handed out; where none may, the first of them,
    // whose refusal says why. A transitional card keeps neither out.
    let mut transitional = false;
    let mut first = None;
    let (index, function) = loop {
        let Some(function) = user::pci_info(control, index, 0).map_err(|_| "no device control")? else {
            break first.ok_or(match transitional {
                true => "virtio-net is transitional (0x1000); refused before the claim",
                false => "no virtio-net function",
            })?;
        };
        match is_net(function.vendor, function.device) {
            Ok(()) if may_hand_out(&function) => break (index, function),
            Ok(()) => {
                first.get_or_insert((index, function));
            }
            Err(refused) => transitional |= matches!(refused, Refuse::Transitional),
        }
        index += 1;
    };
    let mark = function.quality & (CONFINED | WEAKER | TRUSTED);
    if mark & TRUSTED != 0 || mark & CONFINED == 0 {
        return Err("virtio-net is not confined; refused before the claim");
    }
    let region = |which| match user::pci_virtio(control, index, which) {
        Ok(Some(region)) if region.length > 0 => Ok(Some(region)),
        Ok(_) => Ok(None),
        Err(_) => Err("no device control"),
    };
    let (Some(common), Some(notify), Some(device)) = (region(1)?, region(2)?, region(4)?) else {
        return Err("virtio-net lacks a common, notify or device structure; refused before the claim");
    };
    let isr = region(3)?;
    let bar = common.bar;
    if notify.bar != bar || device.bar != bar || isr.as_ref().is_some_and(|isr| isr.bar != bar) {
        return Err("virtio-net structures span several BARs; refused before the claim");
    }
    let word = |offset: u64, length: u64| -> Result<u64, &'static str> {
        let (Ok(offset), Ok(length)) = (u32::try_from(offset), u32::try_from(length)) else {
            return Err("virtio-net structure out of range; refused before the claim");
        };
        Ok(u64::from(offset) | u64::from(length) << 32)
    };
    let multiplier = u32::try_from(notify.multiplier).map_err(|_| "virtio-net notify multiplier out of range")?;
    let isr_offset = match &isr {
        Some(isr) => u32::try_from(isr.offset).map_err(|_| "virtio-net ISR out of range")?.into(),
        None => NO_ISR,
    };
    let words = [
        word(common.offset, common.length)?,
        word(notify.offset, notify.length)?,
        word(device.offset, device.length)?,
        isr_offset | u64::from(multiplier) << 32,
    ];

    let (function_cap, claimed) = user::pci_claim(control, function.address).map_err(|_| "virtio-net could not be claimed")?;
    // From here the function is spent if anything fails: say so and stop.
    let handed = (|| {
        if claimed & (CONFINED | WEAKER | TRUSTED) != mark {
            return Err("virtio-net mark changed at the claim");
        }
        let (base, pages) = match user::pci_info(control, index, usize::from(bar)) {
            Ok(Some(info)) => info.bar,
            _ => return Err("virtio-net lost its function"),
        };
        let bytes = (pages as u64).saturating_mul(4096);
        let inside = |offset: u64, length: u64| offset.checked_add(length).is_some_and(|end| end <= bytes);
        // vnet maps its queue windows 128 MiB after the BAR.
        if !nacre_virtio::net::bar_fits(usize::try_from(bytes).unwrap_or(usize::MAX)) {
            return Err("virtio-net BAR is empty or larger than 128 MiB; refused");
        }
        if base == 0
            || pages == 0
            || !inside(common.offset, common.length)
            || !inside(notify.offset, notify.length)
            || !inside(device.offset, device.length)
            || isr.as_ref().is_some_and(|isr| !inside(isr.offset, 1))
        {
            return Err("virtio-net structures do not fit their BAR");
        }
        let memory = device_memory(control, base, pages).map_err(|_| "virtio-net BAR could not be taken")?;
        Ok((memory, pages as u64))
    })();
    let (memory, pages) = match handed {
        Ok(handed) => handed,
        Err(what) => {
            let _ = delete(function_cap);
            return Err(what);
        }
    };
    let device = Claimed { function: function_cap, memory, pages, words };
    run_network(boot, shell, "vnet", device)
}

/// The network driver this kernel carries: `igb` where it has that image,
/// `vnet` otherwise.
fn network_driver(boot: &Boot) -> &'static str {
    if boot.image("igb").is_empty() { "vnet" } else { "igb" }
}

/// What a claim of the network card left: the function, its BAR, the BAR's
/// size in pages, and the words of the driver's hand-over.
struct Claimed {
    function: u64,
    memory: u64,
    pages: u64,
    words: [u64; 4],
}

/// The hand-over of an Intel I210 or 82576 to `igb`
/// (`docs/design-laptop-network.md` 4.3): as `vnet`'s, with the function found
/// by its identifiers and the memory BAR with the registers taken whole. The
/// hand-over's first word is the two identifiers.
fn claim_igb(control: u64) -> Result<Claimed, &'static str> {
    use abi::dma::quality::{CONFINED, TRUSTED, WEAKER};
    use nacre_igb::device::{identify, Refuse};
    let mut index = 0;
    // As `network` chooses a virtio-net: a blank one is never handed out.
    let mut first = None;
    let (index, function) = loop {
        let Some(function) = user::pci_info(control, index, 0).map_err(|_| "no device control")? else {
            let (index, function, blank) = first.ok_or("no network card that igb serves")?;
            if blank {
                return Err("the I210's flash is blank (8086:1531); refused before the claim");
            }
            break (index, function);
        };
        match identify(function.vendor, function.device) {
            Ok(_) if may_hand_out(&function) => break (index, function),
            Ok(_) => {
                first.get_or_insert((index, function, false));
            }
            Err(Refuse::Blank) => {
                first.get_or_insert((index, function, true));
            }
            Err(_) => {}
        }
        index += 1;
    };
    let mark = function.quality & (CONFINED | WEAKER | TRUSTED);
    if mark & TRUSTED != 0 || mark & CONFINED == 0 {
        return Err("the network card is not confined; refused before the claim");
    }
    // A network driver may take a card that shares its group (`SHARED`).
    let (function_cap, claimed) =
        user::pci_claim_shared(control, function.address).map_err(|_| "the network card could not be claimed")?;
    // From here the function is spent if anything fails: say so and stop.
    let handed = (|| {
        if claimed & (CONFINED | WEAKER | TRUSTED) != mark {
            return Err("the network card's mark changed at the claim");
        }
        let (base, pages) = match user::pci_info(control, index, 0) {
            Ok(Some(info)) => info.bar,
            _ => return Err("the network card lost its function"),
        };
        if base == 0 || pages == 0 {
            return Err("the network card's first BAR is not memory");
        }
        // A BAR that is longer shows more than the registers, the card's
        // flash above all, and `DEVICE_MEMORY` gives only a whole BAR
        // (4.4, open). A shorter one is not this card.
        let bytes = (pages as u64).saturating_mul(4096);
        if bytes != nacre_igb::regs::REGISTER_BYTES as u64 {
            println!("root: the card's BAR is {} KiB, not the 128 KiB of its registers", bytes / 1024);
            return Err("the network card's BAR shows more or less than its registers (its flash?); refused");
        }
        let memory = device_memory(control, base, pages).map_err(|_| "the card's BAR could not be taken")?;
        Ok((memory, pages as u64))
    })();
    match handed {
        Ok((memory, pages)) => {
            let ids = u64::from(function.vendor) | u64::from(function.device) << 16;
            Ok(Claimed { function: function_cap, memory, pages, words: [ids, 0, 0, 0] })
        }
        Err(what) => {
            let _ = delete(function_cap);
            Err(what)
        }
    }
}

/// The message-interrupt test (`msitest`, ABI 5.2): QEMU's `e1000e` (Intel
/// 82574L, 8086:10d3), which has both MSI and MSI-X, is claimed and handed
/// over with its first BAR; the program takes an interrupt by each kind.
fn message_test(boot: &Boot) -> Result<(), &'static str> {
    use abi::dma::quality::{CONFINED, TRUSTED, WEAKER};
    let control = CONTROL_SLOT as u64;
    let mut index = 0;
    let (index, function) = loop {
        let Some(function) = user::pci_info(control, index, 0).map_err(|_| "no device control")? else {
            return Err("no 8086:10d3 card");
        };
        if function.vendor == 0x8086 && function.device == 0x10d3 && may_hand_out(&function) {
            break (index, function);
        }
        index += 1;
    };
    let mark = function.quality & (CONFINED | WEAKER | TRUSTED);
    if mark & TRUSTED != 0 || mark & CONFINED == 0 {
        return Err("the card is not confined; refused before the claim");
    }
    let (function_cap, _) = user::pci_claim_shared(control, function.address).map_err(|_| "the card could not be claimed")?;
    let handed = match user::pci_info(control, index, 0) {
        Ok(Some(info)) if info.bar.0 != 0 && info.bar.1 != 0 => device_memory(control, info.bar.0, info.bar.1).map(|m| (m, info.bar.1 as u64)),
        _ => Err(user::Error::Invalid),
    };
    let Ok((memory, pages)) = handed else {
        let _ = delete(function_cap);
        return Err("the card's first BAR could not be taken");
    };
    let gives = [give(function_cap, 0, CONTROL, 0), give(memory, 1, READ | user::rights::WRITE, 0)];
    let started = start_on(boot, "msitest", pages, &gives, PAGES, DEEP_STACK_PAGES, &mut |_| {});
    let _ = delete(function_cap);
    let _ = delete(memory);
    let program = started.ok_or("msitest did not start")?;
    wait_ended_for(program, "msitest did not end", NET_PATIENCE)?;
    let _ = delete(program);
    println!("root: msitest ended");
    Ok(())
}

/// Gives the claimed card to its driver, `driver`: to the network's supervisor
/// if the kernel carries the service, else to `vnet`'s self-test.
fn run_network(boot: &Boot, shell: Option<u64>, driver: &'static str, card: Claimed) -> Result<(), &'static str> {
    use user::link::vnet::{BAR, CONFIG, FUNCTION, OK, PAGES_SHIFT, SELF_TEST, SERVICE};
    let with_net = !boot.image("net").is_empty();
    let Claimed { function: function_cap, memory, pages, words } = card;
    let Ok(service) = create_endpoint(BUDGET) else {
        // The function is spent and nobody will use it: neither it nor its
        // registers stay with the root task.
        let _ = delete(function_cap);
        let _ = delete(memory);
        return Err("could not make vnet's endpoint");
    };
    if with_net {
        // The supervisor keeps the function and its BAR for the life of the
        // network: a driver that dies leaves the device claimed (not spent),
        // and the next one finds it (`docs/restart-n6.md`).
        let hardware = netsup::Hardware { function: function_cap, memory, pages, service, words };
        if let Some(net_ep) = shell {
            let started = hand_over(boot, &hardware, net_ep);
            for held in [hardware.function, hardware.memory, hardware.service] {
                let _ = delete(held);
            }
            return started;
        }
        return netsup::run(boot, hardware, None);
    }
    if driver != "vnet" {
        return Err("this driver has no self-test: the kernel carries no network service");
    }
    let gives = [
        give(function_cap, FUNCTION, CONTROL, 0),
        give(memory, BAR, READ | user::rights::WRITE, 0),
        give(service, SERVICE, RECEIVE, 0),
    ];
    let argument = SELF_TEST | pages << PAGES_SHIFT;
    let started = start_on(boot, "vnet", argument, &gives, PAGES, DEEP_STACK_PAGES, &mut |_| {});
    // The root task keeps neither the function nor its registers.
    let _ = delete(function_cap);
    let _ = delete(memory);
    let vnet = started.ok_or("vnet did not start")?;
    let answer = call(service, &Message::new(CONFIG, words), 0, clock().saturating_add(NET_PATIENCE));
    if !matches!(answer, Ok(ref a) if a.label == OK) {
        println!("root: vnet refused the hand-over");
    }
    wait_ended_for(vnet, "vnet did not end", NET_PATIENCE)?;
    let _ = delete(vnet);
    let _ = delete(service);
    println!("root: vnet ended");
    Ok(())
}

/// Starts this program once more, as the supervisor of the network beside the
/// shell: it is given the device, the two endpoints and the two images, and no
/// device control, so it can claim nothing else.
fn hand_over(boot: &Boot, hw: &netsup::Hardware, net_ep: u64) -> Result<(), &'static str> {
    use user::link::net as wire;
    let gives = [
        give(hw.function, wire::SUPERVISOR_FUNCTION, CONTROL, 0),
        give(hw.memory, wire::SUPERVISOR_BAR, READ | user::rights::WRITE, 0),
        give(hw.service, wire::SUPERVISOR_VNET, ALL, 0),
        give(net_ep, wire::SUPERVISOR_NET, ALL, 0),
    ];
    let argument = wire::SUPERVISOR | (hw.pages as u64) << user::link::vnet::PAGES_SHIFT;
    start_supervisor(boot, &gives, network_driver(boot), argument, hw.service, hw.words)
}

/// Starts this program once more as the network's supervisor, with `given`,
/// the images of `driver` and `net` and `argument`; then the rest of what it
/// needs to know, four words through `service`, the endpoint the driver will
/// serve.
fn start_supervisor(
    boot: &Boot,
    given: &[Give],
    driver: &str,
    argument: u64,
    service: u64,
    words: [u64; 4],
) -> Result<(), &'static str> {
    let mut gives = [give(INFO_SLOT as u64, INFO_SLOT as u64, READ, 0); 8];
    gives[1] = give(ENTROPY_SLOT as u64, ENTROPY_SLOT as u64, READ, 0);
    let mut count = 2;
    for &one in given {
        gives[count] = one;
        count += 1;
    }
    for image in [driver, "net"] {
        let slot = boot.entries().find(|(name, _)| *name == image).ok_or("no network images")?.1;
        gives[count] = give(slot, slot, READ, 0);
        count += 1;
    }
    let child = start_parent(boot, "netroot", argument, &gives[..count], NETROOT_PAGES)
        .ok_or("the network's supervisor did not start")?;
    let hello = Message::new(user::link::vnet::CONFIG, words);
    // This program could receive there too, so the end of the other does not end
    // the call: it is looked for. One that took the message just as this stopped
    // waiting cannot answer it, and ends.
    let give_up = clock().saturating_add(NET_PATIENCE);
    let taken = loop {
        match call(service, &hello, 0, clock().saturating_add(5_000_000_000)) {
            Ok(answer) => break answer.label == user::link::vnet::OK,
            Err(user::Error::TimedOut)
                if clock() < give_up && domain_info(child).is_ok_and(|i| i.state != abi::domain::state::ENDED) => {}
            Err(_) => break false,
        }
    };
    if !taken {
        let _ = domain_end(child);
    }
    delete(child).map_err(|_| "could not delete")?;
    if taken { Ok(()) } else { Err("the network's supervisor did not take the device") }
}

/// Its own memory, and what it starts: two programs at a time.
const NETROOT_PAGES: usize = 3 * PAGES;

/// This program as the network's supervisor: until the network is given up on.
fn network_supervisor(boot: &Boot, argument: u64) -> Result<(), &'static str> {
    use user::link::net as wire;
    let (service, net_ep) = (wire::SUPERVISOR_VNET, wire::SUPERVISOR_NET);
    let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
    let hello = receive(service, answer, 0, clock().saturating_add(NET_PATIENCE)).map_err(|_| "nothing was handed over")?;
    reply(answer, &Message::new(user::link::vnet::OK, [0; 4])).map_err(|_| "could not answer")?;
    delete(answer).map_err(|_| "could not delete")?;
    if argument & wire::SUPERVISOR_ADAPTER != 0 {
        return netsup::netadapter::run(boot, wire::SUPERVISOR_LINK, service, net_ep, hello.message.words);
    }
    let hardware = netsup::Hardware {
        function: wire::SUPERVISOR_FUNCTION,
        memory: wire::SUPERVISOR_BAR,
        pages: argument >> user::link::vnet::PAGES_SHIFT,
        service,
        words: hello.message.words,
    };
    netsup::run(boot, hardware, Some(net_ep))
}

/// The read-only report of an NVMe drive (`docs/laptop-measurements.md`):
/// the driver alone, in its report mode. No storage manager, no file service,
/// no client: nothing that could write.
fn nvme_report(boot: &Boot) -> Result<(), &'static str> {
    let unused = create_endpoint(BUDGET).map_err(|_| "could not make an endpoint")?;
    let driver = [give(CONTROL_SLOT as u64, 0, CONTROL, 0), give(unused, 1, RECEIVE, 0)];
    // As much again as other programs, for the 4 MiB the depth probe reads into.
    let report = start_on(boot, "nvme", 2, &driver, 2 * PAGES, DEEP_STACK_PAGES, &mut |_| {})
        .ok_or("the NVMe driver did not start")?;
    // A controller that does not answer is waited for twice by the driver, at
    // most about two minutes each.
    wait_ended_for(report, "the NVMe report did not end", 6 * VIRTIO_PATIENCE)
}

/// The NVMe zeroing stick (`docs/design-nvme.md` section 15): the driver
/// alone, in its zero mode, and the console, at which it asks a person for a
/// line before it writes anything. No storage manager, no file service, no
/// client. Without a console it is not started.
fn nvme_zero(boot: &Boot) -> Result<(), &'static str> {
    let console = start_console(boot)?;
    let unused = create_endpoint(BUDGET).map_err(|_| "could not make an endpoint")?;
    let driver = [
        give(CONTROL_SLOT as u64, 0, CONTROL, 0),
        give(unused, 1, RECEIVE, 0),
        give(console, user::link::CLEAR_CONSOLE, SEND | GRANT, user::terminal::LENT),
        give(ENTROPY_SLOT as u64, user::link::CLEAR_ENTROPY, READ, 0),
    ];
    // As much again as other programs: it makes a volume, and has a heap for it.
    let zero = start_on(boot, "nvme", 3, &driver, 2 * PAGES, DEEP_STACK_PAGES, &mut |_| {})
        .ok_or("the NVMe driver did not start")?;
    // Three questions of ten minutes at most, zeroing a window of tens of GiB,
    // reading it back, and a drive's shutdown.
    let ended = wait_ended_for(zero, "the NVMe zeroing did not end", 5400 * 1_000_000_000);
    if ended.is_err() {
        // This driver serves no one, so it cannot be asked to shut down: it is
        // stopped. Nothing it writes can leave the window (the gate), but
        // until it is stopped it may still have been zeroing inside it.
        println!("root: the NVMe zeroing did not end in an hour and a half; stopping the driver. It may still have been zeroing inside the window, so the window may be partly zero: run the zeroing stick again");
        let stopped = domain_end(zero).is_ok();
        println!("root: the NVMe driver is {}", if stopped { "stopped" } else { "NOT stopped: do not trust the drive's state" });
    }
    ended
}

/// Asks the NVMe driver to flush and shut its drive down, and waits for the
/// answer. A driver with nothing to shut down says so and goes on. `Ok` when
/// the driver took the request and has ended its session loop.
fn nvme_shutdown(driver_ep: u64) -> Result<(), &'static str> {
    let sender = derive(driver_ep, SEND, nacre_blk::SHUTDOWN_BADGE).map_err(|_| "no capability to ask the driver to shut down")?;
    let message = Message::new(nacre_blk::op::SHUTDOWN, [0; 4]);
    let answer = call(sender, &message, 0, clock().saturating_add(VIRTIO_PATIENCE));
    let _ = delete(sender);
    match answer {
        Ok(answer) if answer.label == nacre_blk::answer::OK => Ok(()),
        _ => Err("the driver did not shut its drive down"),
    }
}

/// Whether there is an NVMe function (class 01 08 02) a driver may claim
/// confined.
fn nvme_there() -> bool {
    let mut index = 0;
    while let Ok(Some(function)) = user::pci_info(CONTROL_SLOT as u64, index, 0) {
        if function.class == 0x01_0802 && function.quality & abi::dma::quality::CONFINED != 0 {
            return true;
        }
        index += 1;
    }
    false
}

/// Waits until the first start of the file service serves, or has refused the
/// partition: by then an empty one holds a pool. The question is an `OPEN` of a
/// version there is none of, which opens nothing.
fn first_open(grants: u64) -> Result<(), &'static str> {
    let grant = derive(grants, SEND | GRANT, SHELL_GRANT).map_err(|_| "could not badge the file service")?;
    let ask = Message::new(user::files::proto::op::OPEN, [u64::MAX, 0, 0, 0]);
    let answer = call(grant, &ask, 0, clock().saturating_add(10 * VIRTIO_PATIENCE));
    delete(grant).map_err(|_| "could not delete")?;
    match answer {
        // What a service without a pool says to every call.
        Ok(answer) if answer.label == user::files::proto::status::FAILED => Err("the data partition was refused"),
        Ok(_) => Ok(()),
        Err(_) => Err("the file service did not start"),
    }
}

/// `HANDOFF` on a badged storage-manager endpoint. The range capability.
fn take_range(endpoint: u64) -> Result<u64, &'static str> {
    let message = Message::new(nacre_blk::op::HANDOFF, [0; 4]);
    match call(endpoint, &message, 1, clock().saturating_add(VIRTIO_PATIENCE)) {
        Ok(answer) if answer.label == nacre_blk::answer::OK && answer.slots[0] != user::NO_SLOT => {
            Ok(u64::from(answer.slots[0]))
        }
        _ => Err("the storage manager gave no range"),
    }
}

/// The ranges of the volume's partitions: `first`'s, and those of `more`. All of them, or none.
fn take_ranges(first: u64, more: &[u64]) -> Result<supervise_storage::Ranges, &'static str> {
    let mut ranges = supervise_storage::Ranges::one(take_range(first)?);
    for &endpoint in more {
        match take_range(endpoint) {
            Ok(range) if ranges.push(range) => {}
            other => {
                for &range in ranges.all() {
                    let _ = delete(range);
                }
                return Err(other.err().unwrap_or("the volume has too many partitions"));
            }
        }
    }
    Ok(ranges)
}

fn wait_ended(domain: u64, what: &'static str) -> Result<(), &'static str> {
    wait_ended_for(domain, what, VIRTIO_PATIENCE)
}

fn wait_ended_for(domain: u64, what: &'static str, patience: u64) -> Result<(), &'static str> {
    let give_up = clock().saturating_add(patience);
    // Never signalled: waiting on it is a sleep, so that the program being
    // waited for has the core.
    let never = create_notification(BUDGET).map_err(|_| what)?;
    // The pause doubles. A deadline that comes preempts whatever best-effort
    // work runs, so on a slow enough machine a program woken every
    // millisecond leaves the others no time to run.
    let mut pause = 1_000_000;
    let ended = loop {
        let info = domain_info(domain).map_err(|_| what)?;
        if info.state == abi::domain::state::ENDED {
            break Ok(());
        }
        if clock() > give_up {
            break Err(what);
        }
        let _ = wait_until(never, u64::MAX, clock().saturating_add(pause));
        pause = (pause * 2).min(LONGEST_PAUSE);
    };
    let _ = delete(never);
    ended
}

fn main(argument: usize) {
    // A copy of this program that sends half a report and ends: it has no
    // boot information to read.
    #[cfg(feature = "usb-write")]
    if argument == usbreport::SENDER {
        usbreport::sender();
        return;
    }
    #[cfg(feature = "usb-report-test")]
    if argument == usb::SENDER {
        usb::sender();
        return;
    }
    // The kernel's print capability is in the boot slot of the first of these
    // only; each of them and the programs it starts have it in `abi::PRINT_SLOT`,
    // where `rt` looks, and derive from it there.
    if argument == 0
        && let Err(error) = user::derive_at(PRINT_SLOT as u64, WRITE, 0, abi::PRINT_SLOT as u64)
    {
        // Nothing can be printed the usual way: through the boot slot itself.
        let text = b"root: WRONG, no print capability for the programs\n";
        let _ = user::syscall(abi::call::PRINT, [PRINT_SLOT as u64, text.as_ptr() as u64, text.len() as u64, 0]);
        let _ = error;
    }
    // The seed is this program's alone: taken and given up before any other
    // program exists, and before anything is mapped, as where this program
    // maps comes from it. The supervisors, which the kernel did not start,
    // were told where theirs are.
    if argument == 0
        && let Err(what) = boot_seed()
    {
        println!("root: WRONG, {what}");
    }
    #[cfg_attr(not(feature = "collected"), allow(unused_mut))]
    let mut boot = match Boot::read() {
        Ok(boot) => boot,
        Err(error) => {
            println!("root: could not start anything: boot information: {error:?}");
            return;
        }
    };
    // A kernel with no shell says how deep the stack goes as it gets deeper (`check_stack`): it has no start to say it at.
    SAY_MARKS.store(boot.image("shell").is_empty(), Relaxed);
    SUPERVISOR.store(argument != 0, Relaxed);
    // The kernel gives the first of these no argument.
    if argument as u64 & 0xff == user::link::net::SUPERVISOR {
        use user::link::net as wire;
        // What it was given beside the images, for the library's count.
        for slot in [ENTROPY_SLOT as u64, wire::SUPERVISOR_FUNCTION, wire::SUPERVISOR_BAR, wire::SUPERVISOR_VNET, wire::SUPERVISOR_NET] {
            user::slots::reserve(slot);
        }
        STACK.store(DEEP_STACK_PAGES, Relaxed);
        if let Err(what) = network_supervisor(&boot, argument as u64) {
            println!("root: the network stopped: {what}");
        }
        return;
    }
    #[cfg(not(feature = "usb-report"))]
    if argument as u64 & 0xff == user::link::usb::SUPERVISOR {
        use user::link::usb as wire;
        for slot in [wire::SUPERVISOR_FUNCTION, wire::SUPERVISOR_BAR, wire::SUPERVISOR_STICK] {
            user::slots::reserve(slot);
        }
        #[cfg(feature = "stick-save")]
        user::slots::reserve(wire::SUPERVISOR_SAVE);
        if argument as u64 & wire::SUPERVISOR_NETWORK != 0 {
            user::slots::reserve(wire::SUPERVISOR_NET_LINK);
        }
        // Looked at before anything is made that could take the empty slot.
        user::slots::reserve(wire::SUPERVISOR_KEYS);
        user::slots::reserve(wire::SUPERVISOR_ASK);
        if !boot.image("usbmouse").is_empty() {
            user::slots::reserve(wire::SUPERVISOR_MOUSE);
        }
        STACK.store(DEEP_STACK_PAGES, Relaxed);
        if let Err(what) = usb_supervisor(&boot, argument as u64) {
            println!("root: WRONG, usb: {what}");
        }
        println!("root: no USB from here on");
        return;
    }
    // The kernel filled these, and the library cannot know of it
    // (`Boot::read` reserves the information's and the images').
    for slot in [CONTROL_SLOT, ENTROPY_SLOT, CLOCK_SLOT, PRINT_SLOT] {
        user::slots::reserve(slot as u64);
    }
    // While nothing is started yet: what is free is the machine's.
    if !boot.image("files").is_empty() {
        choose_pages();
    }
    // While this program still has the clock and the generator.
    if !(boot.image("block").is_empty() && boot.image("nvme").is_empty()) {
        disktime::prepare();
    }
    // A kernel built with the shell has a shell image and none of the tests'.
    if !boot.image("shell").is_empty() {
        TAGGED.store(true, Relaxed);
        ROOT_PROPER.store(true, Relaxed);
        if let Err(what) = interactive(&boot) {
            println!("root: could not start the shell: {what}");
        }
        return;
    }
    if !boot.image("scale").is_empty() {
        if let Err(what) = scale(&boot) {
            println!("root: WRONG, scale: {what}");
        }
        return;
    }
    // A kernel built with the `usb` feature carries `xhci` alone.
    if !boot.image("xhci").is_empty() {
        // The drive is looked at first, and its driver has ended before a
        // USB controller is claimed (docs/design-usb.md 10.8).
        #[cfg(feature = "collected")]
        usb::collect_first(&mut boot);
        if let Err(what) = usb::run(&boot, CONTROL_SLOT as u64) {
            println!("root: WRONG, usb: {what}");
        }
        return;
    }
    // The NVMe zeroing stick carries the driver, the console and this marker alone.
    if !boot.image("zero").is_empty() {
        if let Err(what) = nvme_zero(&boot) {
            println!("nvz: STOPPED: {what}");
        }
        return;
    }
    // The NVMe report stick carries the driver and this marker alone.
    if !boot.image("report").is_empty() {
        if let Err(what) = nvme_report(&boot) {
            println!("nvr: status: STOPPED: {what}");
        }
        return;
    }
    // A kernel built with `message-test` carries `msitest` alone.
    if !boot.image("msitest").is_empty() {
        if let Err(what) = message_test(&boot) {
            println!("root: WRONG, {what}");
        }
        return;
    }
    // A kernel built with the `net` feature carries `vnet` alone.
    if !boot.image(network_driver(&boot)).is_empty() {
        if let Err(what) = network(&boot, None) {
            println!("root: WRONG, {what}");
        }
        return;
    }
    // The `usb-write` test kernel carries `block` beside `usbfat`.
    #[cfg(feature = "usb-write")]
    if !boot.image("usbfat").is_empty() {
        if let Err(what) = usbreport::run(&boot) {
            println!("root: WRONG, {what}");
        }
        return;
    }
    #[cfg(feature = "ramdisk-test")]
    {
        match ramdisk::run(&boot) {
            Ok(()) => println!("root: the RAM disk's copying session behaved"),
            Err(what) => println!("root: WRONG, {what}"),
        }
        return;
    }
    // A kernel built with the `block` feature carries that image alone.
    #[cfg_attr(feature = "ramdisk-test", allow(unreachable_code))]
    if !boot.image("block").is_empty() {
        if let Err(what) = virtio(&boot, &Cell::new(None)) {
            println!("root: WRONG, {what}");
        }
        return;
    }
    // Before anything else runs, so that a domain slot is certainly free.
    match lodger(&boot) {
        Ok(()) => println!("root: lodger was lent an endpoint, had it revoked and was ended"),
        Err(what) => println!("root: WRONG, {what}"),
    }
    if let Err(what) = stubborn(&boot) {
        println!("root: WRONG, {what}");
    }
    if let Err(what) = large(&boot) {
        println!("root: WRONG, {what}");
    }
    match many_copies() {
        Ok(()) => println!("root: revoked 20 copies of a capability"),
        Err(what) => println!("root: WRONG, {what}"),
    }
    if let Err(what) = serial(&boot) {
        println!("root: WRONG, {what}");
    }
    if let Err(what) = lazy(&boot) {
        println!("root: WRONG, {what}");
    }
    if let Err(what) = refused(&boot) {
        println!("root: WRONG, {what}");
    }
    if let Err(what) = code(&boot) {
        println!("root: WRONG, {what}");
    }
    if let Err(what) = entropy_and_time(&boot) {
        println!("root: WRONG, {what}");
    }
    // A kernel that carries the file service's image runs its test, after
    // the clock has been set: the service then sees a time somebody set.
    if !boot.image("files").is_empty() {
        println!("root: starting the file service");
        if let Err(what) = files(&boot) {
            println!("root: WRONG, files: {what}");
        }
    }
    let w = match wires() {
        Ok(wires) => wires,
        Err(error) => {
            println!("root: could not start anything: no objects: {error:?}");
            return;
        }
    };
    // Slot numbers in the children must match the constants in the programs.
    // The consumer gets only a way to receive; the producer hands it the rest.
    let service = |badge| [give(w.service, 0, SEND, badge)];
    let producer = [
        give(w.channel, 0, SEND | GRANT, 0),
        give(w.ring, 1, ALL, 0),
        give(w.ready, 2, ALL, 0),
        give(w.space, 3, ALL, 0),
    ];
    let programs: [(&str, u64, &[Give]); 13] = [
        ("spinner", 0, &[]),
        ("producer", 0, &producer),
        ("consumer", 0, &[give(w.channel, 0, RECEIVE, 0)]),
        // Its argument is the address of kernel code to try to read.
        ("intruder", boot.kernel, &[]),
        ("heap", 0, &[]),
        // Their arguments seed their random numbers.
        ("fuzzer", 0x5eed, &[]),
        ("fuzzer", 0xc0ffee, &[]),
        ("clock", 0, &[]),
        // The server's argument is how many clients there are; each client's
        // is its number. Each client's capability carries a badge chosen here,
        // which the server sees and the client cannot change.
        ("echo", CLIENTS, &[give(w.service, 0, RECEIVE, 0)]),
        ("client", 1, &service(CLIENT_BADGE + 1)),
        ("client", 2, &service(CLIENT_BADGE + 2)),
        ("client", 3, &service(CLIENT_BADGE + 3)),
        // Several threads of one domain, all calling the server through the
        // one capability, which is badged as client 4.
        ("threads", 0, &service(CLIENT_BADGE + 4)),
    ];
    let mut started = 0;
    let from = clock();
    for (name, argument, capabilities) in programs {
        // The one program given real-time priorities, before it runs.
        let mut ceiling = |child| {
            if name == "threads" && user::domain_share(child, PRIORITY_CEILING, THREADS_SHARE).is_err() {
                println!("root: WRONG, could not give {name} its ceiling");
            }
        };
        // The heap test takes a block of 2.7 MiB beside the rest.
        let pages = if name == "heap" { 2 * PAGES } else { PAGES };
        if let Some(child) = start_then(&boot, name, argument, capabilities, pages, &mut ceiling) {
            // It is ended by reading there, and the test compares what the
            // kernel says of that with this.
            if name == "consumer" {
                println!("root: consumer's ring is at {:x}", user::RING.in_child(user::spawn::child_base(), 4096).get());
            }
            // The program runs on without it.
            let _ = delete(child);
            started += 1;
        }
    }
    println!(
        "root: started {started} of {} programs in {} ms",
        programs.len(),
        (clock() - from) / 1_000_000
    );
    // Exiting drops this program's capabilities; the children keep theirs.
}

/// Every address the root task and its modules map at, in one place, so that
/// the build can tell that no two meet, whatever features it has.
// Some are used only with a feature.
#[allow(dead_code)]
mod spots {
    use user::mapping::Spot;

    /// Where the boot seed is mapped while it is read.
    pub const SEED_AT: Spot = user::spot!(0xa000_0000, 4096);
    /// Where `root` writes the code: the frame mapped with `MAP_INTO`, the frame
    /// mapped by `REGION_MAP`, and the mailbox.
    pub const WRITE_CODE_AT: Spot = user::spot!(0xb400_0000, 2 * 4096);
    pub const WRITE_MAILBOX_AT: Spot = WRITE_CODE_AT.after::<4096>();
    /// Where the boot identifier's page is filled.
    pub const BOOT_ID_AT: Spot = user::spot!(0xa100_0000, 4096);
    /// Where the page that says where a stick's Pearl partition is, is read.
    pub const PEARL_REPORT_AT: Spot = user::spot!(0xa200_0000, 4096);
    /// Where the report's text is made.
    pub const REPORT_TEXT_AT: Spot = user::spot!(0xb000_0000, 16 << 20);
    pub const SENDER_TEXT_AT: Spot = user::spot!(0xb100_0000, 16 << 20);
    pub const SAVE_TEXT_AT: Spot = user::spot!(0xdb00_0000, 16 << 20);
    pub const LOOK_BUFFER_AT: Spot = user::spot!(0xd800_0000, 16 << 20);
    /// The client's buffer, and the controller's registers for
    /// [`usbtest::Test::Halt`].
    pub const TEST_BUFFER_AT: Spot = user::spot!(0xd900_0000, 16 << 20);
    pub const TEST_BAR_AT: Spot = user::spot!(0xda00_0000, 16 << 20);
    /// The clients' buffer for the check of a stick that is served again.
    pub const CHECK_AT: Spot = user::spot!(0xd700_0000, 16 << 20);
    /// A buffer that is taken away under a write.
    pub const LOST_AT: Spot = user::spot!(0xe800_0000, 16 << 20);
    pub const DISK_FIRST_AT: Spot = user::spot!(0xd000_0000, 16 << 20);
    pub const DISK_OTHER_AT: Spot = user::spot!(0xd100_0000, 16 << 20);
    pub const DISK_LARGE_AT: Spot = user::spot!(0xe000_0000, 64 << 20);
    pub const STACK_BYTES: usize = 4 * 4096;
    /// The other client's thread and its stack.
    pub const DISK_STACK_AT: Spot = user::spot!(0xd200_0000, STACK_BYTES);
    /// Where the pipe session the root task lays out itself has its ring.
    pub const DISK_RAW_AT: Spot = user::spot!(0xd300_0000, 16 << 20);
    pub const DISK_RAW_LARGE_AT: Spot = user::spot!(0xd400_0000, 16 << 20);
    /// Where this program maps a buffer larger than a window.
    pub const RAM_BIG_AT: Spot = user::spot!(0xf200_0000, 64 << 20);
    /// Where the two clients' buffers are mapped here.
    pub const RAM_FIRST_AT: Spot = user::spot!(0xf000_0000, 16 << 20);
    pub const RAM_OTHER_AT: Spot = user::spot!(0xf100_0000, 16 << 20);
}

const _: () = assert!(user::mapping::apart(&[
    &[spots::SEED_AT, spots::BOOT_ID_AT, spots::PEARL_REPORT_AT, spots::WRITE_CODE_AT, spots::WRITE_MAILBOX_AT, spots::REPORT_TEXT_AT, spots::SENDER_TEXT_AT, spots::SAVE_TEXT_AT, spots::LOOK_BUFFER_AT, spots::TEST_BUFFER_AT, spots::TEST_BAR_AT, spots::CHECK_AT, spots::LOST_AT, spots::DISK_FIRST_AT, spots::DISK_OTHER_AT, spots::DISK_LARGE_AT, spots::DISK_STACK_AT, spots::DISK_RAW_AT, spots::DISK_RAW_LARGE_AT, spots::RAM_BIG_AT, spots::RAM_FIRST_AT, spots::RAM_OTHER_AT],
    user::boot::SPOTS,
    user::files::SPOTS,
    user::spawn::SPOTS,
    user::stick::SPOTS,
    user::SPOTS,
]));
