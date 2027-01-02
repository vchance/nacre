//! The root task's supervision of the storage pair, the driver (`block` or
//! `nvme`) and the file service on top of it (`docs/design-restart.md` stages
//! R3 and R5, `docs/restart-r5.md`). Everything of it is here, so that the
//! network's supervision (N6) can sit beside it in `root.rs`.
//!
//! The root task holds, across a restart of the driver: the function (claimed
//! by this program, so that the driver's end does not spend it), the driver's
//! endpoint with `RECEIVE` (callers queue during the gap), the files endpoint,
//! the partition's extent, and the write gate's latch. A driver's restart is
//! the files service's cascade: `files` is ended first, the driver's budget is
//! destroyed (DMA space, windows, BAR, message interrupt go with it), the
//! function is checked to be detached, and the new instance gets a fresh budget,
//! the function and a fresh range, and resets the device before it attaches a
//! DMA space. A files instance does not survive a driver's restart.

use core::cell::Cell;
use core::sync::atomic::Ordering::Relaxed;

use abi::boot::CONTROL_SLOT;
use nacre_blk::{answer, driver, info_flag, op};
use nacre_supervise::netkill::Rewire;
use nacre_supervise::off::{Asked, Disk, Files, Report};
use nacre_supervise::strand::{self, Joined, Kind, Leaving, Line};
use nacre_supervise::{Action, FILES_MAX_INSTANCE, Latch, Pending, Spec, Supervisor, kills};
use nacre_store::free::{Free, Record};
use user::boot::Boot;
use user::files::wiring::PARTS_MOST;
use user::rights::{ALL, CONTROL, GRANT, READ, RECEIVE, SEND, SIGNAL, WAIT};
use user::spawn::{DEEP_STACK_PAGES, Give};
use user::{
    BUDGET, Message, NEVER, call, clock, create_endpoint, create_notification, create_reply, delete, derive, destroy,
    domain_end, domain_info, println, receive, reply, revoke, wait_until,
};

use super::{FILES_GRANT, PAGES, SHELL_GRANT, VIRTIO_PATIENCE, files_pages, give, sleep_until, start, start_on_kept, start_shell, Terminal};

/// What wakes the supervisor: bits of one notification.
mod ev {
    /// The file service's domain ended (`DOMAIN_NOTIFY`, `docs/design-restart.md` 4).
    pub const FILES_ENDED: u64 = 1;
    /// A files instance says it serves.
    pub const SERVING: u64 = 2;
    /// The client ended.
    pub const CLIENT_ENDED: u64 = 4;
    /// The restart-test client asks for the service to be ended.
    pub const KILL: u64 = 8;
    /// The driver's domain ended.
    pub const DRIVER_ENDED: u64 = 16;
    /// A driver instance says it serves.
    pub const DRIVER_READY: u64 = 32;
    /// A traced driver is in the middle of an armed request.
    pub const DRIVER_INFLIGHT: u64 = 64;
    /// Test build only (`usb-crash-test`): the file service asks for the
    /// driver to be ended.
    #[cfg(feature = "usb-crash-test")]
    pub const END_DRIVER: u64 = 128;
    /// The shell asks for the files to be finished, before the power goes.
    pub const OFF: u64 = 256;
    /// The shell calls about the drive's partitions (`nacre_supervise::strand`).
    pub const PARTS: u64 = 512;
}

/// What the shell's capability to ask is badged with.
pub const ASK_OFF: u64 = ev::OFF;
/// And the one to say that it calls about partitions.
pub const ASK_PARTS: u64 = ev::PARTS;

/// What `start_shell` gives the shell to ask this supervisor with: the
/// notification it may signal [`ASK_OFF`] and [`ASK_PARTS`] on, the one that
/// `off` is answered on, and the endpoint for calls about partitions, if there
/// is one.
#[derive(Clone, Copy)]
pub struct Off {
    pub ask: u64,
    pub answer: u64,
    pub parts: Option<u64>,
}

/// How long the file service may take to finish: a checkpoint is a few calls to the
/// driver, each of which may be slow (`docs/storage-waits.md`).
const FINISH_PATIENCE: u64 = 3 * nacre_blk::DRIVER_CALL_WAIT_NS;
/// How long one of the questions it is asked with waits: between two, it is
/// seen whether the service or its driver has ended, which would answer none.
const FINISH_ONE: u64 = 5_000_000_000;

/// The first start of the file service, before the shell's, did not end with all of
/// its work durable and nothing failed.
static DOUBT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Whether [`finish_first`] found that it was not finished.
pub fn first_in_doubt() -> bool {
    DOUBT.load(core::sync::atomic::Ordering::Relaxed)
}

/// Before the first start is ended: whether it made its work, a pool on an empty
/// partition at the most, durable and met no failure. `off` says so if not.
pub fn finish_first(grants: u64, nvme: bool) {
    if nvme && !cfg!(feature = "nvme-write") {
        return;
    }
    let until = clock().saturating_add(nacre_blk::DRIVER_CALL_WAIT_NS);
    let done = derive(grants, SEND | GRANT, SHELL_GRANT).map_err(user::files::Error::Call).and_then(|grant| {
        let done = user::files::finish(grant, nacre_files::attach::first_generation(0), until);
        let _ = delete(grant);
        done
    });
    if let Err(error) = done {
        println!("root: the file service's first start was not finished: {error:?}");
        DOUBT.store(true, core::sync::atomic::Ordering::Relaxed);
    }
}

/// Test build only: where the driver ends in an `off` (`nacre_supervise::off::Fault`).
#[cfg(feature = "usb-crash-test")]
static OFF_FAULT: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

#[cfg(feature = "usb-crash-test")]
pub fn set_off_fault(options: &[u8]) {
    let fault = nacre_supervise::off::Fault::parse(options).map_or(0, |fault| fault as u8);
    OFF_FAULT.store(fault, core::sync::atomic::Ordering::Relaxed);
}

/// Whether the test names this place.
#[cfg(feature = "usb-crash-test")]
fn ends_at(place: nacre_supervise::off::Fault) -> bool {
    OFF_FAULT.load(core::sync::atomic::Ordering::Relaxed) == place as u8
}

/// Ends the driver and waits for its end, if the test names this place.
#[cfg(feature = "usb-crash-test")]
fn end_driver_at(st: &State<'_>, place: nacre_supervise::off::Fault) {
    if ends_at(place) && let Some(running) = &st.driver {
        let _ = domain_end(running.domain);
        wait_end(running.domain);
        println!("root: ended the storage driver in {}, as the test asks", if place == nacre_supervise::off::Fault::JoinDriver { "a join" } else { "an off" });
    }
}

/// How long the root waits for a traced driver to be in the middle of a request
/// before it ends it anyway.
const INFLIGHT_PATIENCE: u64 = 1_000_000_000;

/// How long a new driver instance may take to say it serves: bring-up of an
/// NVMe controller and its partition-table guard, on an emulator.
const DRIVER_PATIENCE: u64 = 2 * VIRTIO_PATIENCE;
// What the file service waits for the root task's rewire (`nacre_files::attach`)
// is longer than the worst the root task takes over a driver's restart: every
// attempt root makes in an incident (`MAX_FAILED_STARTS`: a backoff of up to
// 10 s, `DRIVER_PATIENCE` to serve, 10 s to end one that did not, 20 s to reap
// it), and the two calls that follow (`docs/storage-waits.md`).
const _: () = {
    use nacre_files::attach::{DETACH_PATIENCE_NS, ROOT_DRIVER_ATTEMPTS, ROOT_DRIVER_ATTEMPT_NS};
    assert!(ROOT_DRIVER_ATTEMPTS == nacre_supervise::MAX_FAILED_STARTS as u64);
    assert!(ROOT_DRIVER_ATTEMPT_NS >= nacre_supervise::BACKOFF_MAX_NS + DRIVER_PATIENCE + 10_000_000_000 + 20_000_000_000);
    assert!(DETACH_PATIENCE_NS >= ROOT_DRIVER_ATTEMPTS * ROOT_DRIVER_ATTEMPT_NS + 2 * nacre_blk::DRIVER_CALL_WAIT_NS);
};

/// The policy's numbers for the two services (`Supervisor::<2>`).
const DRIVER: usize = 0;
const FILES: usize = 1;
/// The instance numbers of the two that are started first: the driver, by
/// `virtio_steps`, and the file service that the shell or the second reader has. A
/// file service before it, the first start's, is 0.
pub const FIRST_INSTANCE: [u32; 2] = [0, 1];

/// The most instances of the driver in a boot (the policy gives up long before).
const DRIVER_MAX_INSTANCE: u32 = 0xfffe;
/// The number of the one start that only shuts the drive down.
const SHUTDOWN_INSTANCE: u32 = 0xffff;

/// The driver's function slot and ready slot (`block.rs`, `nvme.rs`).
const DRIVER_FUNCTION: u64 = 2;
const DRIVER_SERVING: u64 = 3;
/// The slot of the signal that says a traced request is in flight.
const DRIVER_INFLIGHT_SLOT: u64 = 4;
/// The notification that arms a `driver-stuck=N` end: the driver counts its
/// writes and flushes from the signal, which the supervisor gives when the
/// client's churn asks for its first kill.
const DRIVER_ARM_SLOT: u64 = 5;
/// The supervisor's signalling capability for it (0: none).
static DRIVER_ARM: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// One running instance of the driver. Its budget is kept (with `DESTROY`):
/// destroying it, after the domain has ended, takes the DMA space, the
/// windows, the BAR mapping and the message interrupt.
pub struct Driver {
    pub domain: u64,
    pub budget: u64,
    pub instance: u32,
}

/// The driver's function, claimed by this program for the boot: the device
/// object outlives any one instance, and no instance claims it again.
/// `None` when there is none to claim; the driver then claims for itself and
/// cannot be restarted (its end spends the function).
pub fn claim_function(nvme: bool) -> Option<u64> {
    use abi::dma::quality::{CONFINED, TRUSTED};
    let mut index = 0;
    while let Ok(Some(function)) = user::pci_info(CONTROL_SLOT as u64, index, 0) {
        let chosen = if nvme {
            function.class == 0x01_0802
        } else {
            match nacre_blk::decide(function.vendor, function.device, function.quality) {
                nacre_blk::BeforeClaim::Refuse(nacre_blk::Refuse::NotBlock) => false,
                nacre_blk::BeforeClaim::Refuse(_) => return None,
                nacre_blk::BeforeClaim::Proceed(_) => true,
            }
        };
        if chosen {
            if function.quality & TRUSTED != 0 || function.quality & CONFINED == 0 {
                return None;
            }
            let claimed = user::pci_claim(CONTROL_SLOT as u64, function.address).ok().map(|(slot, _)| slot);
            // Said for a drive, whose use `nvme=off` forbids: a test looks.
            if nvme && claimed.is_some() {
                println!("root: the NVMe drive is claimed");
            }
            return claimed;
        }
        index += 1;
    }
    None
}

/// The boot options as the storage code reads them: in a test kernel only
/// (`restart-test`). Another kernel may carry the file for something else, such
/// as `usb-keyboard=`, and a line in it must not have the file service killed.
pub fn test_options(boot: &Boot) -> &'static [u8] {
    if cfg!(feature = "restart-test") { boot.image("options") } else { &[] }
}

/// Starts instance `instance` of the driver. `function` is given in its slot
/// if there is one, `ready` is the notification it signals (badge
/// `DRIVER_READY`) once it serves. `read_only` is the gate's latch.
pub fn start_driver(
    boot: &Boot,
    nvme: bool,
    driver_ep: u64,
    function: Option<u64>,
    ready: Option<u64>,
    instance: u32,
    read_only: bool,
    mode: u64,
) -> Option<Driver> {
    let name = if nvme { "nvme" } else { "block" };
    let mut gives = [give(CONTROL_SLOT as u64, 0, CONTROL, 0); 6];
    let mut count = 1;
    // With the boot options file (the test kernels) writes and flushes are traced.
    let trace = !test_options(boot).is_empty();
    if mode != driver::SHUTDOWN_ONLY {
        gives[count] = give(driver_ep, 1, RECEIVE, 0);
        count += 1;
    }
    if let Some(function) = function {
        gives[count] = give(function, DRIVER_FUNCTION, CONTROL, 0);
        count += 1;
        if let Some(ready) = ready {
            gives[count] = give(ready, DRIVER_SERVING, SIGNAL, ev::DRIVER_READY);
            count += 1;
            if trace {
                gives[count] = give(ready, DRIVER_INFLIGHT_SLOT, SIGNAL, ev::DRIVER_INFLIGHT);
                count += 1;
            }
        }
    }
    let mut argument = driver::argument(mode, instance, read_only, function.is_some(), trace);
    // The test kernels' option `driver-stuck=N`: the first instance ends itself
    // at its Nth write or flush, as for a device that will not stop. The
    // drivers read it only with the trace, which only the options image gives.
    if trace && instance == 0 && mode == driver::SERVE {
        match kills::parse_driver_stuck(test_options(boot)) {
            Ok(at) => argument = driver::with_stuck(argument, at),
            Err(why) => println!("root: WRONG, the boot options: {why}"),
        }
    }
    let mut arm = None;
    if trace && instance == 0 && mode == driver::SERVE && function.is_some() && driver::stuck_at(argument) != 0 {
        if let Ok(made) = create_notification(BUDGET) {
            if let Ok(signal) = derive(made, SIGNAL, 1) {
                DRIVER_ARM.store(signal, core::sync::atomic::Ordering::Relaxed);
                gives[count] = give(made, DRIVER_ARM_SLOT, WAIT, 0);
                count += 1;
            }
            arm = Some(made);
        }
    }
    let started = start_on_kept(boot, name, argument, &gives[..count], PAGES, DEEP_STACK_PAGES, &mut |_| {});
    // The root task keeps one slot for it (the signalling capability), not two:
    // it has few.
    if let Some(made) = arm {
        let _ = delete(made);
    }
    let (domain, budget) = started?;
    Some(Driver { domain, budget, instance })
}

/// Steps 3 to 5 of a driver's restart for an instance that has ended: its
/// budget is destroyed (the DMA space is emptied window by window, the device
/// detached with bus mastering off, then the tables freed: the kernel's order,
/// `docs/iommu.md` 11.4), and the function is looked at. `false` when the
/// space did not go (a broken space leaks and refuses): the function is not to
/// be attached again this boot.
fn reap_driver(dead: Driver, function: Option<u64>) -> bool {
    let _ = destroy(dead.budget);
    let mut clean = true;
    if let Some(function) = function {
        match user::dma_info(function) {
            Ok((mark, faults, windows)) => {
                let attached = mark & abi::dma::quality::ATTACHED != 0;
                println!(
                    "root: driver instance {} reaped: the function is {}, {windows} windows, {faults} IOMMU faults on it",
                    dead.instance,
                    if attached { "STILL ATTACHED" } else { "detached" }
                );
                clean = !attached && windows == 0;
            }
            Err(_) => {
                println!("root: driver instance {} reaped: the function cannot be looked at", dead.instance);
                clean = false;
            }
        }
    }
    for slot in [dead.budget, dead.domain] {
        let _ = delete(slot);
    }
    clean
}

/// One running instance of the supervised file service. Everything the
/// supervisor needs to end it for good: its budget (kept, with `DESTROY`) and
/// the nodes its endpoint and driver capabilities hang from
/// (`docs/design-restart.md` 6.2).
pub struct FilesInstance {
    domain: u64,
    budget: u64,
    node: u64,
    /// The driver capability's node: revoking it takes the instance's copy
    /// back, so a dead instance holds nothing of the driver.
    driver_node: u64,
    instance: u32,
    /// The partitions of its volume, by their seats ([`Ranges::taken`]): it has a
    /// session at the driver for each.
    parts: u32,
}

/// Starts instance `instance` of the file service on the partitions' ranges,
/// through the driver. Its endpoint capability is derived from a node of its
/// own, which derives from the endpoint the root task keeps with `RECEIVE`;
/// the driver capabilities likewise, one for each partition, badged with
/// `nacre_blk::part_badge`.
fn start_files_instance(
    boot: &Boot,
    files_ep: u64,
    driver_ep: u64,
    driver: Option<&Driver>,
    ranges: &Ranges,
    events: u64,
    instance: u32,
    pending: &mut Pending,
) -> Option<FilesInstance> {
    use user::files::wiring;
    let node = derive(files_ep, ALL, 0).ok()?;
    // Without a badge: the instance's own copies have one each.
    let Ok(driver_node) = derive(driver_ep, SEND | GRANT, 0) else {
        let _ = delete(node);
        return None;
    };
    let client = nacre_blk::client_badge(instance);
    let count_parts = ranges.all().len();
    let mut gives = [give(node, 0, 0, 0); 6 + 2 * PARTS_MOST];
    gives[0] = give(node, wiring::SERVICE, ALL, 0);
    gives[1] = give(events, wiring::SERVING, SIGNAL, ev::SERVING);
    let mut count = 2;
    #[cfg(feature = "usb-crash-test")]
    {
        gives[count] = give(events, wiring::END_DRIVER, SIGNAL, ev::END_DRIVER);
        count += 1;
    }
    for (part, (&range, seat)) in ranges.all().iter().zip(ranges.seats).enumerate() {
        let (driver, place) = if part == 0 { (2, 3) } else { wiring::part_slots(part) };
        gives[count] = give(driver_node, driver, SEND | GRANT, nacre_blk::part_badge(client, seat));
        gives[count + 1] = give(range, place, READ, 0);
        count += 2;
    }
    // The clock and the boot identifier.
    let count = super::disktime::give_to(&mut gives, count);
    let ungrouped = !kills::parse_files_group(test_options(boot)).unwrap_or(true);
    let argument = wiring::argument(wiring::ROLE_DISK_RANGE, instance)
        | if ungrouped { wiring::UNGROUPED } else { 0 }
        | (count_parts as u64 - 1) << wiring::OTHERS_SHIFT;
    let Some((domain, budget)) =
        start_on_kept(boot, "files", argument, &gives[..count], files_pages(), DEEP_STACK_PAGES, &mut |_| {})
    else {
        let _ = delete(node);
        let _ = delete(driver_node);
        return None;
    };
    println!("root: the file service (instance {instance}) has {} MiB", files_pages() / 256);
    let running = FilesInstance { domain, budget, node, driver_node, instance, parts: ranges.taken() };
    if user::domain_notify(domain, events, ev::FILES_ENDED).is_err() {
        println!("root: could not ask to be told of the end of the file service");
        end_and_reap(running, running_driver(driver, driver_ep), pending);
        return None;
    }
    Some(running)
}

/// A call to the driver's endpoint badged as the supervisor, for `RELEASE`
/// and `SHUTDOWN`: `true` when the driver answered `OK`.
fn supervisor_call(driver_ep: u64, label: u32, words: [u64; 4]) -> bool {
    supervisor_asks(driver_ep, label, words, clock().saturating_add(nacre_blk::DRIVER_CALL_WAIT_NS)) == Some(true)
}

/// The same with an answer by `until`; `None` if there was none.
fn supervisor_asks(driver_ep: u64, label: u32, words: [u64; 4], until: u64) -> Option<bool> {
    let Ok(sender) = derive(driver_ep, SEND, nacre_blk::SHUTDOWN_BADGE) else {
        // Nothing was asked, which says nothing of the driver.
        return Some(false);
    };
    let answer = call(sender, &Message::new(label, words), 0, until);
    let _ = delete(sender);
    answer.ok().map(|a| a.label == answer::OK)
}

/// Binds the session of the file service's `badge` at the driver to the partition (`op::PIN`), before that service is
/// started or put on a new driver: without it the driver refuses the service's `OPEN` and never opens the whole disk.
/// `false` is a start that does not happen.
#[inline(never)]
pub fn pin_session(driver_ep: u64, badge: u64, start: u64, blocks: u64, write: bool) -> bool {
    let bound = supervisor_call(driver_ep, op::PIN, [badge, start, blocks, u64::from(write)]);
    if !bound {
        println!("root: the driver would not bind the file service's session (badge {badge:#x}) to the partition's blocks {start} to {}", start.saturating_add(blocks));
    }
    bound
}

/// Ends the driver's session of the client `badge` if it holds one, so that
/// the successor may open its own. The driver finishes any request of the dead
/// client first: it serves one at a time.
pub fn release_session(driver_ep: u64, badge: u64) -> bool {
    supervisor_call(driver_ep, op::RELEASE, [badge, 0, 0, 0])
}

/// Binds the sessions of the file service `client`, one for each partition of its
/// volume, to those partitions' blocks. Writes only where the partition, the
/// driver and the boot all take them.
fn pin_parts(st: &State<'_>, client: u64) -> bool {
    st.extents().zip(st.ranges.seats).all(|(extent, seat)| {
        let badge = nacre_blk::part_badge(client, seat);
        pin_session(st.driver_ep, badge, extent.start, extent.blocks, st.latch.write_right(extent.write))
    })
}

/// Releases every session in `pending`, with one wait for them all however
/// many they are. What is not released is kept there, and tried again before the
/// next start. Returns how many are left.
fn release_pending(driver_ep: u64, pending: &mut Pending) -> usize {
    let until = clock().saturating_add(nacre_blk::DRIVER_CALL_WAIT_NS);
    pending.retry(|badge| supervisor_asks(driver_ep, op::RELEASE, [badge, 0, 0, 0], until))
}

/// Keeps the sessions, and the bindings, of the file service `client` for the
/// partitions in the seats `parts` in `pending`, and releases what is there. Whether all were.
fn release_parts(driver_ep: u64, client: u64, parts: u32, pending: &mut Pending) -> bool {
    for part in (0..PARTS_MOST as u32).filter(|part| parts >> part & 1 != 0) {
        pending.push(nacre_blk::part_badge(client, part));
    }
    release_pending(driver_ep, pending) == 0
}

/// The driver's endpoint, if the driver runs: one that has ended answers
/// nothing, and its sessions went with it.
fn running_driver(driver: Option<&Driver>, driver_ep: u64) -> Option<u64> {
    driver.filter(|driver| !ended(driver.domain)).map(|_| driver_ep)
}

/// Steps 3 and 4 of a restart, for an instance that has ended. With the driver
/// alive (`driver_ep`): its session is released first, which also means no
/// request of the dead instance is in flight, then its budget is destroyed (its
/// buffer goes from the driver's DMA space), then its nodes are revoked, which
/// takes everything the instance derived with them (session and grant
/// capabilities of clients). The file service owns no DMA space of its own.
fn reap_files_instance(dead: FilesInstance, driver_ep: Option<u64>, pending: &mut Pending) {
    if let Some(driver_ep) = driver_ep {
        if !release_parts(driver_ep, nacre_blk::client_badge(dead.instance), dead.parts, pending) {
            // Kept, and tried again before the next start: the session is still
            // the dead instance's, and would answer its successor's `OPEN` `FULL`.
            println!("root: the driver did not release the dead file service's session; it is tried again before the next start");
        }
    }
    let _ = destroy(dead.budget);
    let _ = revoke(dead.node);
    let _ = revoke(dead.driver_node);
    for slot in [dead.node, dead.driver_node, dead.budget, dead.domain] {
        let _ = delete(slot);
    }
}

/// Waits for the end of a domain, ten seconds at most.
fn wait_end(domain: u64) {
    let until = clock().saturating_add(10_000_000_000);
    while domain_info(domain).is_ok_and(|info| info.state != abi::domain::state::ENDED) && clock() < until {
        sleep_until(clock().saturating_add(1_000_000));
    }
}

/// Ends an instance that may be running, waits (bounded) for the end, and
/// reaps it. For the paths that give up, and for `off`.
fn end_and_reap(instance: FilesInstance, driver_ep: Option<u64>, pending: &mut Pending) {
    let _ = domain_end(instance.domain);
    wait_end(instance.domain);
    reap_files_instance(instance, driver_ep, pending);
}

fn ended(domain: u64) -> bool {
    domain_info(domain).is_ok_and(|info| info.state == abi::domain::state::ENDED)
}

/// What the driver says of itself: the four words of `INFO`.
pub fn driver_info(driver_ep: u64) -> Option<[u64; 4]> {
    let answer = call(driver_ep, &Message::new(op::INFO, [0; 4]), 0, clock().saturating_add(nacre_blk::DRIVER_CALL_WAIT_NS)).ok()?;
    (answer.label == answer::OK).then_some(answer.words)
}

/// A partition's extent as the first driver instance gave it, kept so that a
/// new instance can be asked for the same blocks.
#[derive(Clone, Copy)]
struct Extent {
    start: u64,
    blocks: u64,
    write: bool,
}

/// A range of `extent` from the driver's current instance, with the write
/// right if `write`.
fn fresh_range(sender: Option<u64>, extent: Extent, write: bool) -> Result<u64, &'static str> {
    // `RANGE` is answered to the range badge (and the supervisor's): root asks
    // with the least privileged, a capability it derived once at the start.
    let driver_ep = sender.ok_or("no capability to ask the driver for a range")?;
    let message = Message::new(op::RANGE, [extent.start, extent.blocks, u64::from(write), 0]);
    match call(driver_ep, &message, 1, clock().saturating_add(nacre_blk::DRIVER_CALL_WAIT_NS)) {
        Ok(a) if a.label == answer::OK && a.slots[0] != user::NO_SLOT => Ok(u64::from(a.slots[0])),
        _ => Err("the new driver instance gave no range"),
    }
}

/// The kernel ranges of the partitions of one volume, in the order the storage
/// manager handed them out: one at least.
#[derive(Clone, Copy)]
pub struct Ranges {
    slots: [u64; PARTS_MOST],
    /// For each, the number in its sessions' badges (`nacre_blk::part_badge`). It
    /// stays when one before it has left, for its session goes on.
    seats: [u32; PARTS_MOST],
    count: usize,
}

impl Ranges {
    pub const fn one(range: u64) -> Self {
        Self { slots: [range, 0, 0, 0], seats: [0; PARTS_MOST], count: 1 }
    }
    /// Another, if there is room for it.
    pub fn push(&mut self, range: u64) -> bool {
        let Some(seat) = self.free_seat() else { return false };
        let Some(place) = self.slots.get_mut(self.count) else { return false };
        *place = range;
        self.seats[self.count] = seat;
        self.count += 1;
        true
    }
    pub fn all(&self) -> &[u64] {
        &self.slots[..self.count]
    }
    /// The seats that are taken, a bit for each.
    fn taken(&self) -> u32 {
        self.seats[..self.count].iter().fold(0, |taken, seat| taken | 1 << seat)
    }
    /// The one that the next has.
    fn free_seat(&self) -> Option<u32> {
        (0..PARTS_MOST as u32).find(|seat| self.taken() >> seat & 1 == 0)
    }
    /// Takes the one at `at` away, if it is not the only one: its range and its
    /// seat. Those after it move up.
    fn remove(&mut self, at: usize) -> Option<(u64, u32)> {
        if at >= self.count || self.count == 1 {
            return None;
        }
        let gone = (self.slots[at], self.seats[at]);
        self.slots.copy_within(at + 1.., at);
        self.seats.copy_within(at + 1.., at);
        self.count -= 1;
        self.slots[self.count] = u64::from(user::NO_SLOT);
        Some(gone)
    }
}

/// What the storage manager said of the drive's partitions, as far as it was believed.
pub struct Partitions {
    /// Those in no volume, which `join` may take (`docs/design-strands.md` 7.1).
    pub free: Record,
    /// The numbers of the volume's, in their order; 0 is not known.
    pub numbers: [u32; PARTS_MOST],
}

impl Partitions {
    pub const UNKNOWN: Self = Self { free: Record::NONE, numbers: [0; PARTS_MOST] };
}

/// Everything the supervisor holds beyond the policy.
struct State<'a> {
    boot: &'a Boot,
    nvme: bool,
    files_ep: u64,
    driver_ep: u64,
    /// The driver's endpoint badged `RANGE_BADGE`, derived once; `None` if it
    /// could not be (a restart then gets no range, and the pair is given up).
    range_sender: Option<u64>,
    function: Option<u64>,
    events: u64,
    /// Of each partition of the volume; as many are used as there are ranges.
    extents: [Extent; PARTS_MOST],
    partitions: Partitions,
    /// The bytes of a logical block, as the first driver said; 0 if it did not.
    logical: u32,
    /// The ranges given to the current files instance.
    ranges: Ranges,
    latch: Latch,
    /// Whether the disk has a flush, as its driver says (`nacre_supervise::off::flushes`).
    flushes: Option<bool>,
    /// Badges whose session at the driver could not be released yet.
    pending: Pending,
    /// The driver's endpoint was deleted (the pair was given up).
    closed: bool,
    driver: Option<Driver>,
    files: Option<FilesInstance>,
    client: Option<u64>,
    /// A second client that only reads, in a rewire test: its session is kept too.
    reader: Option<u64>,
    /// What a driver's end does to the file service (`files-rewire=`).
    rewire: Rewire,
    /// The files endpoint badged `REWIRE_BADGE`, which only this task holds,
    /// derived once; `None` if it could not be (no rewire is tried then).
    rewire_cap: Option<u64>,
}

impl State<'_> {
    fn extents(&self) -> impl Iterator<Item = Extent> + '_ {
        self.extents.iter().copied().take(self.ranges.count)
    }

    /// What a driver that has just started says of the disk.
    fn observe(&mut self, info: Option<[u64; 4]>) {
        let has = |flag| info.map(|words| words[3] & flag != 0);
        self.latch.observe_report(has(info_flag::WRITES_REFUSED));
        self.flushes = nacre_supervise::off::flushes(has(info_flag::FLUSH).zip(has(info_flag::VOLATILE)));
    }
}

/// How the supervised run ended.
pub struct Outcome {
    /// The driver instance that is running, if any (the caller shuts it down).
    pub driver: Option<Driver>,
    /// The partitions' ranges from the last instance, for the caller to delete.
    pub ranges: Ranges,
    /// The driver's endpoint was deleted: nothing can be sent through it.
    pub closed: bool,
}

/// The file service on the data partition, through the driver, supervised while
/// its client runs: the second reader, or with the `restart-test` kernel (the
/// boot options file names `kill-seed`) a client that has the service, or the
/// driver, ended among its commits. A death restarts what died as instance 2,
/// 3, and so on, by `nacre_supervise`'s policy; a driver's death restarts the
/// file service with it. Whatever happens, the file service and the client are
/// ended and reaped before this returns; the driver is handed back running.
/// With something in `terminal` the client is the shell, which does
/// not end.
pub fn run(
    boot: &Boot,
    nvme: bool,
    files_ep: u64,
    grants: u64,
    driver_ep: u64,
    function: Option<u64>,
    first: Driver,
    ranges: Ranges,
    partitions: Partitions,
    terminal: &Cell<Option<Terminal>>,
) -> (Result<(), &'static str>, Outcome) {
    let events = match create_notification(BUDGET) {
        Ok(events) => events,
        Err(_) => return (Err("could not make a notification"), Outcome { driver: Some(first), ranges, closed: false }),
    };
    let mut st = State {
        boot,
        nvme,
        files_ep,
        driver_ep,
        range_sender: derive(driver_ep, SEND, nacre_blk::RANGE_BADGE).ok(),
        function,
        events,
        extents: [Extent { start: 0, blocks: 0, write: false }; PARTS_MOST],
        partitions,
        logical: 0,
        ranges,
        latch: Latch::new(),
        flushes: None,
        pending: Pending::new(),
        closed: false,
        driver: Some(first),
        files: None,
        client: None,
        reader: None,
        rewire: Rewire::On,
        rewire_cap: derive(files_ep, SEND | GRANT, nacre_files::proto::REWIRE_BADGE).ok(),
    };
    let result = supervise(&mut st, grants, terminal);
    for client in [st.client.take(), st.reader.take()].into_iter().flatten() {
        let _ = domain_end(client);
        let _ = delete(client);
    }
    if let Some(running) = st.files.take() {
        let alive = running_driver(st.driver.as_ref(), driver_ep);
        end_and_reap(running, alive, &mut st.pending);
    }
    let _ = delete(st.events);
    if let Some(sender) = st.range_sender.take() {
        let _ = delete(sender);
    }
    if let Some(cap) = st.rewire_cap.take() {
        let _ = delete(cap);
    }
    (result, Outcome { driver: st.driver.take(), ranges: st.ranges, closed: st.closed })
}

/// Waits for the instance of the driver in `st` to say it serves, or end.
fn wait_serving(st: &State<'_>) -> bool {
    let give_up = clock().saturating_add(DRIVER_PATIENCE);
    let Some(driver) = st.driver.as_ref() else { return false };
    loop {
        super::check_stack();
        let bits = match wait_until(st.events, ev::DRIVER_READY | ev::DRIVER_ENDED, give_up) {
            Ok(bits) => bits,
            Err(_) => return false,
        };
        if bits & ev::DRIVER_READY != 0 {
            return true;
        }
        // A bit left by an instance that was reaped earlier proves nothing.
        if ended(driver.domain) {
            return false;
        }
    }
}

fn supervise(st: &mut State<'_>, grants: u64, terminal: &Cell<Option<Terminal>>) -> Result<(), &'static str> {
    use user::files::wiring;
    let (boot, events, files_ep, driver_ep) = (st.boot, st.events, st.files_ep, st.driver_ep);
    // The first start's range client (`bound`) and the storage manager held the
    // driver's session under the badge every client held then, the first start of
    // the file service under its own and `bound` a second under another. Root
    // released them when `bound` ended; whatever it could not is let go again
    // here. The file service's instances are clients of their own badges.
    let first_parts = (1..st.ranges.count as u32).map(|part| nacre_blk::part_badge(nacre_blk::FIRST_FILES_BADGE, part));
    for badge in nacre_blk::FIRST_START_BADGES.into_iter().chain(first_parts) {
        st.pending.push(badge);
    }
    if release_pending(driver_ep, &mut st.pending) != 0 {
        println!("root: the driver did not release the first start's session; it is tried again before each start");
    }
    // Whether the first instance takes writes: a refusal is sticky for the
    // boot, and no answer counts as a refusal (the latch fails closed).
    let said = driver_info(driver_ep);
    st.logical = said.map_or(0, |words| words[0] as u32);
    st.observe(said);
    // With the latch set the service is given a range that takes no writes.
    // Whether it does is a field of the kernel's range object, which the driver
    // goes by, and not a right of the capability: a copy with fewer rights is
    // the same range. So a range of its own is derived, and if that fails none
    // is handed out.
    let (mut writes, mut told) = (true, false);
    for (slot, extent) in st.ranges.slots.iter_mut().zip(&mut st.extents).take(st.ranges.count) {
        let info = user::range_info(*slot).map_err(|_| "could not look at the partition's range")?;
        if info.write && !st.latch.write_right(info.write) {
            if !told {
                println!("root: the driver takes no writes, or did not say: read-only for the rest of the boot");
                told = true;
            }
            let read = user::range_derive(*slot, info.start, info.blocks, 0)
                .map_err(|_| "could not make a range that takes no writes")?;
            let _ = delete(*slot);
            *slot = read;
        }
        // What the kernel says of the range that is handed out, which is what the
        // shell and every later range go by.
        let handed = user::range_info(*slot).map_err(|_| "could not look at the partition's range")?;
        if handed.write && !st.latch.write_right(info.write) {
            return Err("the partition's range still takes writes");
        }
        *extent = Extent { start: info.start, blocks: info.blocks, write: handed.write };
        writes &= handed.write;
    }
    if super::SHELL_SAYS.load(Relaxed) != 0 && !writes {
        super::SHELL_SAYS.fetch_or(user::link::shell::READ_ONLY, Relaxed);
    }
    let driver_domain = st.driver.as_ref().map(|d| d.domain).ok_or("no driver")?;
    user::domain_notify(driver_domain, events, ev::DRIVER_ENDED).map_err(|_| "could not ask to be told of the driver's end")?;
    // Both drivers' pair: `files` depends on the driver, which is service 0.
    let specs = [
        Spec { max_instance: DRIVER_MAX_INSTANCE, depends_on: 0 },
        Spec { max_instance: FILES_MAX_INSTANCE, depends_on: 1 },
    ];
    let mut policy = Supervisor::<2>::new_firsts(specs, FIRST_INSTANCE).ok_or("no supervisor")?;
    st.rewire = match kills::parse_files_rewire(test_options(boot)) {
        Ok(rewire) => rewire,
        Err(why) => {
            println!("root: WRONG, the boot options for the restart test: {why}");
            return Err("bad restart-test options");
        }
    };
    // `files` is put on the new driver, not restarted with it, unless the test
    // says otherwise (`docs/restart-w2.md`). Without the capability to ask,
    // there is nothing to try.
    if st.rewire != Rewire::Off && st.rewire_cap.is_some() {
        policy.set_rewirable(FILES, DRIVER);
    }
    st.files = Some(start_files(st, FIRST_INSTANCE[FILES]).ok_or("the file service did not start again")?);
    let options = match kills::parse_options(test_options(boot)) {
        Ok(options) => options,
        Err(why) => {
            println!("root: WRONG, the boot options for the restart test: {why}");
            return Err("bad restart-test options");
        }
    };
    let grant = give(grants, wiring::SERVICE, SEND | GRANT, FILES_GRANT);
    let (argument, caps): (u64, &[Give]) = match options {
        None => (wiring::ROLE_REREAD as u64, &[grant]),
        Some(o) if o.stale => (wiring::client_argument(wiring::ROLE_STALE, 1, o.seed), &[grant, give(events, wiring::KILL, SIGNAL, ev::KILL)]),
        Some(o) => {
            // A client of a driver kill that the service survives keeps its session.
            let keep = if o.driver && !o.giveup && st.rewire == Rewire::On && st.rewire_cap.is_some() { wiring::KEEP_SESSION } else { 0 };
            (
                wiring::client_argument(wiring::ROLE_RESTART, if o.giveup { kills::MOST_KILLS + 1 } else { o.kills }, o.seed) | keep,
                &[grant, give(events, wiring::KILL, SIGNAL, ev::KILL)],
            )
        }
    };
    // The shell, where there is a terminal for it (`docs/design-shell-files.md`),
    // is the client that never ends.
    let shell = terminal.take();
    let answers = match shell {
        Some(_) => Some(create_notification(BUDGET).map_err(|_| "could not make a notification")?),
        None => None,
    };
    // Without it the shell is told nothing of partitions, and runs as well.
    let parts = answers.and_then(|_| create_endpoint(BUDGET).ok());
    let client = match shell {
        Some(terminal) => start_shell(boot, terminal, Some(grants), answers.map(|answer| Off { ask: events, answer, parts }))?,
        None => start(boot, "files", argument, caps, PAGES).ok_or("the second reader did not start")?,
    };
    st.client = Some(client);
    user::domain_notify(client, events, ev::CLIENT_ENDED).map_err(|_| "could not ask to be told of the client's end")?;
    if argument & wiring::KEEP_SESSION != 0 {
        // Another client, on a session of its own, that reads while the driver is ended.
        st.reader = start(boot, "files", wiring::ROLE_READER as u64, &[grant], PAGES);
    }
    let give_up = if shell.is_some() { NEVER } else { clock().saturating_add(10 * VIRTIO_PATIENCE) };
    let (mut restarts, mut driver_restarts, mut given_up, mut kill_number) = (0u32, 0u32, false, 0u32);
    let seed = options.map_or(0, |o| o.seed);
    let kill_driver = options.is_some_and(|o| o.driver);
    // A run that has the driver end itself (`driver-stuck=N`) ends nothing
    // else: the client's asks for a kill are not acted on, and the end it sees
    // is the driver's own.
    let mut armed = false;
    let stuck_run = kills::parse_driver_stuck(test_options(boot)).is_ok_and(|at| at != 0);
    loop {
        let bits = wait_until(events, 0, give_up).map_err(|_| "the second reader did not end")?;
        if bits & ev::SERVING != 0 {
            policy.ready(1, clock());
            let_go(st);
        }
        if bits & ev::KILL != 0 && stuck_run && !armed {
            // The churn has begun: the driver counts its writes from here.
            armed = true;
            let arm = DRIVER_ARM.load(core::sync::atomic::Ordering::Relaxed);
            if arm != 0 && user::signal(arm).is_ok() {
                println!("root: the driver's end is armed");
            }
            if arm != 0 {
                let _ = delete(arm);
            }
        }
        if bits & ev::KILL != 0 && !stuck_run {
            // Not at once: the client commits meanwhile, so that where the end
            // lands among its requests differs from kill to kill.
            kill_number += 1;
            if kill_driver {
                // The driver is ended when it says a request is in flight (it
                // holds the request for a while then), not after a delay that
                // may or may not land in one. A bit left from before is not
                // taken: the loop's wait cleared it. No request within
                // `INFLIGHT_PATIENCE` (the client has nothing to ask): ended
                // anyway, and the matrix sees that none was in flight.
                let in_flight = wait_until(st.events, ev::DRIVER_INFLIGHT, clock().saturating_add(INFLIGHT_PATIENCE)).is_ok();
                if let Some(running) = &st.driver {
                    let _ = domain_end(running.domain);
                    println!("root: ended the storage driver, as the test asked{}", if in_flight { "" } else { " (no request in flight)" });
                }
            } else if let Some(running) = &st.files {
                sleep_until(clock().saturating_add(kills::delay_us(seed, kill_number) * 1000));
                let _ = domain_end(running.domain);
                println!("root: ended the file service, as the test asked");
            }
        }
        #[cfg(feature = "usb-crash-test")]
        if bits & ev::END_DRIVER != 0 && let Some(running) = &st.driver {
            let _ = domain_end(running.domain);
            println!("root: ended the storage driver, as the test asks");
        }
        #[cfg(feature = "usb-crash-test")]
        if bits & ev::OFF != 0 {
            end_driver_at(st, nacre_supervise::off::Fault::Restart);
        }
        let driver_dead = st.driver.as_ref().is_some_and(|d| ended(d.domain));
        let files_dead = st.files.as_ref().is_some_and(|f| ended(f.domain));
        if driver_dead {
            // The driver first, whether or not `files` has noticed: it is the
            // cause, and `files` restarts with it (uncounted).
            driver_died(st, &mut policy, &mut restarts, &mut driver_restarts, &mut given_up);
        } else if files_dead && !files_died(st, &mut policy, &mut restarts, &mut given_up) {
            // The driver has ended since: it is the cause, and the cascade is its.
            driver_died(st, &mut policy, &mut restarts, &mut driver_restarts, &mut given_up);
        }
        // The matrix compares these from one restart to the next.
        #[cfg(feature = "usb-crash-test")]
        if driver_dead || files_dead {
            println!("root: {} slots are free after the restart", user::slots::free());
        }
        if bits & ev::PARTS != 0 && let Some(parts) = parts {
            answer_parts(st, parts);
        }
        // After what had ended before was started again: what the file service
        // had taken is finished on the new driver. Nothing is started from here on.
        if bits & ev::OFF != 0 && let Some(answers) = answers {
            let report = finish_all(st, grants);
            println!("root: off: {}; {}", report.lines()[0], report.lines()[1]);
            if let Err(error) = answer_off(answers, report) {
                // The shell's wait ends with its capability, and it says that nobody knows.
                println!("root: off could not be answered: {error:?}");
                let _ = revoke(answers);
            }
        }
        if bits & ev::CLIENT_ENDED != 0 {
            break;
        }
    }
    for held in [answers, parts].into_iter().flatten() {
        let _ = delete(held);
    }
    if restarts != 0 {
        println!("root: the file service was restarted {restarts} times");
    }
    if driver_restarts != 0 {
        println!("root: the storage driver was restarted {driver_restarts} times");
    }
    if given_up {
        return Err("the file service was given up on");
    }
    Ok(())
}

/// Starts files instance `instance`, after trying again every release that
/// timed out: a session of a dead instance left at the driver would answer the
/// new instance's `OPEN` `FULL`.
fn start_files(st: &mut State<'_>, instance: u32) -> Option<FilesInstance> {
    let driver_ep = st.driver_ep;
    if !st.pending.is_empty() && let Some(driver_ep) = running_driver(st.driver.as_ref(), driver_ep) {
        let left = release_pending(driver_ep, &mut st.pending);
        if left != 0 {
            println!("root: {left} sessions at the driver are still not released");
        }
    }
    // The partitions it may read and write, whichever is less of the partition's and what the driver and the boot allow.
    let client = nacre_blk::client_badge(instance);
    let started = if pin_parts(st, client) {
        start_files_instance(st.boot, st.files_ep, st.driver_ep, st.driver.as_ref(), &st.ranges, st.events, instance, &mut st.pending)
    } else {
        None
    };
    // A pin whose start did not happen (or whose answer was late) is taken back, so that failed starts do not fill the
    // driver's table; what cannot be released now is tried again before the next start.
    if started.is_none() && let Some(driver_ep) = running_driver(st.driver.as_ref(), driver_ep) {
        release_parts(driver_ep, client, st.ranges.taken(), &mut st.pending);
    }
    started
}

/// Why files restarts, for the line that says so.
#[derive(Clone, Copy)]
enum Cause {
    /// Its own end, of this kind.
    Own(u64),
    /// The cascade of the driver's end.
    Driver,
}

/// Runs `action` for files (`policy.died(1)` said so, or the cascade did) until
/// an instance starts or the policy gives up. A start that fails is a death of
/// that instance, to the policy: it retries after the backoff, and gives up with
/// the endpoint closed, so that clients get `GONE` and do not wait out a deadline.
fn restart_files(
    st: &mut State<'_>,
    policy: &mut Supervisor<2>,
    mut action: Action,
    cause: Cause,
    restarts: &mut u32,
    given_up: &mut bool,
) {
    loop {
        match action {
            Action::Restart { instance, not_before_ns, .. } => {
                sleep_until(not_before_ns);
                st.files = start_files(st, instance);
                policy.started(1);
                if st.files.is_some() {
                    *restarts += 1;
                    match cause {
                        Cause::Own(how) => println!("root: files restarted (instance {instance}, after an end of kind {how})"),
                        Cause::Driver => println!("root: files restarted (instance {instance}, after the storage driver's end)"),
                    }
                    return;
                }
                action = policy.died(1, clock())[1];
            }
            Action::GiveUp(why) => {
                println!("root: files given up after {restarts} restarts ({why:?})");
                *given_up = true;
                // The endpoint closes with its last `RECEIVE`: every client's call is `GONE`.
                close_files(st);
                return;
            }
            // A rewire is issued by `driver_died`, not here.
            Action::None | Action::Rewire { .. } => return,
        }
    }
}

/// The file service died of itself. `false`, with nothing done, if the driver
/// has ended too: a release sent to it would wait for an answer that cannot
/// come, and files would be started on a dead driver; the caller takes the
/// driver's path.
fn files_died(st: &mut State<'_>, policy: &mut Supervisor<2>, restarts: &mut u32, given_up: &mut bool) -> bool {
    if st.driver.as_ref().is_some_and(|d| ended(d.domain)) {
        return false;
    }
    let Some(dead) = st.files.take() else { return true };
    let how = domain_info(dead.domain).map(|info| info.how).unwrap_or(0);
    let alive = running_driver(st.driver.as_ref(), st.driver_ep);
    reap_files_instance(dead, alive, &mut st.pending);
    let action = policy.died(1, clock())[1];
    restart_files(st, policy, action, Cause::Own(how), restarts, given_up);
    true
}

/// The shell has signalled that it calls about the drive's partitions: takes one
/// call and answers it. There is none if the shell gave up waiting before this
/// task came to it.
#[inline(never)]
fn answer_parts(st: &mut State<'_>, parts: u64) {
    let Ok(to) = create_reply(BUDGET) else { return };
    let got = receive(parts, to, 0, clock().saturating_add(strand::CALL_NS));
    if let Ok(got) = got && got.message.called() {
        let words = got.message.words;
        let (label, words) = match got.message.label {
            strand::op::LIST => match partition_line(st, words[0]) {
                Some(line) => (strand::LINE, line.words()),
                None => (strand::END, [0; 4]),
            },
            strand::op::JOIN => {
                let asked = u32::try_from(words[0]).map(|number| Free { number, start: words[1], blocks: words[2] });
                let joined = asked.map_or(Joined::NotFree, |asked| join_partition(st, asked));
                println!("root: partition {} was to join the volume: {joined:?}", words[0]);
                let (label, word) = joined.answer();
                (label, [word, 0, 0, 0])
            }
            what @ (strand::op::ROOM | strand::op::BEGIN | strand::op::STOP | strand::op::GIVE_UP) => {
                let asked = u32::try_from(words[0]).map(|number| Free { number, start: words[1], blocks: words[2] });
                let said = asked.map_or(Leaving::NotPart, |asked| separate_partition(st, what, asked, words[3]));
                println!("root: partition {} was asked about leaving ({what}): {said:?}", words[0]);
                said.answer()
            }
            _ => (strand::END, [0; 4]),
        };
        let _ = reply(to, &Message::new(label, words));
    }
    let _ = delete(to);
}

/// The `at`th line of what the shell is told: the volume's partitions, and then
/// those that may join it.
fn partition_line(st: &State<'_>, at: u64) -> Option<Line> {
    let at = usize::try_from(at).ok()?;
    let logical = st.logical;
    match at.checked_sub(st.ranges.count) {
        None => {
            let extent = st.extents[at];
            Some(Line { number: st.partitions.numbers[at], kind: Kind::Volume, start: extent.start, blocks: extent.blocks, logical })
        }
        Some(at) => {
            let Free { number, start, blocks } = *st.partitions.free.all().get(at)?;
            Some(Line { number, kind: Kind::Free, start, blocks, logical })
        }
    }
}

/// A free partition, which a person has confirmed by its number and its size,
/// joins the volume while the file service runs (`docs/design-strands.md` 7.1).
///
/// It is noted as the volume's **before** the service is asked: one that is
/// started again is given it too, and leaves it out if it has no label yet
/// (`nacre_fs::OpenOptions::leave_out_strangers`). It is taken back only where the
/// service says that it has let go of it. Where nothing is heard it stays noted,
/// for it may be a part.
#[inline(never)]
fn join_partition(st: &mut State<'_>, asked: Free) -> Joined {
    if !st.partitions.free.has(asked) {
        return Joined::NotFree;
    }
    if !st.extents().all(|extent| st.latch.write_right(extent.write)) {
        return Joined::ReadOnly;
    }
    let place = st.ranges.count;
    if place >= PARTS_MOST {
        // The service would say the same.
        return Joined::Refused(0);
    }
    let Some(cap) = st.rewire_cap else { return Joined::NotNow };
    let Some(driver_ep) = running_driver(st.driver.as_ref(), st.driver_ep) else { return Joined::NotNow };
    let Some((instance, driver_node)) = st.files.as_ref().filter(|files| !ended(files.domain)).map(|files| (files.instance, files.driver_node)) else {
        return Joined::NotNow;
    };
    // A badge that is still to be released may be the one that is given now, from
    // a try before this one: it must not be released later, under the service.
    if !st.pending.is_empty() && release_pending(driver_ep, &mut st.pending) != 0 {
        return Joined::NotNow;
    }
    let extent = Extent { start: asked.start, blocks: asked.blocks, write: true };
    let Ok(range) = fresh_range(st.range_sender, extent, true) else { return Joined::NotNow };
    st.ranges.push(range);
    let badge = nacre_blk::part_badge(nacre_blk::client_badge(instance), st.ranges.seats[place]);
    st.extents[place] = extent;
    st.partitions.numbers[place] = asked.number;
    st.partitions.free.take(asked);
    if let Some(files) = st.files.as_mut() {
        files.parts = st.ranges.taken();
    }
    let asks = || -> Result<Message, user::Error> {
        let driver = derive(driver_node, SEND | GRANT, badge)?;
        let answer = derive(range, READ, 0).and_then(|range| {
            #[cfg(not(feature = "usb-crash-test"))]
            let test = 0;
            // Where the service is to end, in the test build alone.
            #[cfg(feature = "usb-crash-test")]
            let test = u64::from(OFF_FAULT.load(core::sync::atomic::Ordering::Relaxed));
            let message = Message::new(nacre_files::proto::op::JOIN, [test, 0, 0, 0]).with_capabilities(&[driver as u16, range as u16], false);
            let answer = call(cap, &message, 0, clock().saturating_add(nacre_files::attach::JOIN_ANSWER_NS));
            let _ = delete(range);
            answer
        });
        let _ = delete(driver);
        answer
    };
    let joined = if pin_session(driver_ep, badge, extent.start, extent.blocks, true) {
        #[cfg(feature = "usb-crash-test")]
        end_driver_at(st, nacre_supervise::off::Fault::JoinDriver);
        match asks() {
            Ok(said) if said.label == nacre_files::proto::status::OK => return Joined::Done,
            Ok(said) if said.words[0] == 0 => match (said.label, said.words[1]) {
                (nacre_files::proto::status::READ_ONLY, _) => Joined::ReadOnly,
                (_, 0) => Joined::Failed,
                (_, why) => Joined::Refused(u32::try_from(why - 1).unwrap_or(u32::MAX)),
            },
            _ => return Joined::Unknown,
        }
    } else {
        Joined::NotNow
    };
    // The service holds nothing of it.
    take_back(st, place);
    joined
}

/// The partition at `at` is the volume's no more, and the file service holds
/// nothing of it: its range and its session at the driver go, and it may join again.
fn take_back(st: &mut State<'_>, at: usize) {
    let Some((range, seat)) = st.ranges.remove(at) else { return };
    let _ = delete(range);
    let extent = st.extents[at];
    st.extents.copy_within(at + 1.., at);
    let number = st.partitions.numbers[at];
    st.partitions.numbers.copy_within(at + 1.., at);
    st.partitions.numbers[st.ranges.count] = 0;
    if number != 0 && extent.write {
        st.partitions.free.give_back(Free { number, start: extent.start, blocks: extent.blocks });
    }
    if let Some(files) = st.files.as_mut() {
        files.parts = st.ranges.taken();
        st.pending.push(nacre_blk::part_badge(nacre_blk::client_badge(files.instance), seat));
    }
    if let Some(driver_ep) = running_driver(st.driver.as_ref(), st.driver_ep) {
        release_pending(driver_ep, &mut st.pending);
    }
}

/// The file service has signalled. It does so when it serves, and when it has a
/// partition that is not the volume's: one that has left, or that was to join
/// when the service before it ended. It is asked for each, and lets go of it.
#[inline(never)]
fn let_go(st: &mut State<'_>) {
    use nacre_files::proto::separate::LET_GO;
    while st.ranges.count > 1 {
        let Some([1, place, ..]) = ask_files(st, LET_GO, 0, 0).ok().filter(|said| said.label == nacre_files::proto::status::OK).map(|said| said.words) else { return };
        let Some(at) = st.extents().position(|extent| extent.start.checked_mul(u64::from(st.logical)) == Some(place)) else {
            println!("root: WRONG, the file service let go of a partition at {place}, which it was not given");
            return;
        };
        println!("root: partition {} is in no volume any more", st.partitions.numbers[at]);
        take_back(st, at);
    }
}

/// One of `proto::separate`, asked of the file service about the partition that
/// begins at `place` of the drive, in bytes. `shown` is for `GIVE_UP`.
fn ask_files(st: &State<'_>, what: u64, place: u64, shown: u64) -> Result<Message, user::Error> {
    let cap = st.rewire_cap.filter(|_| st.files.as_ref().is_some_and(|files| !ended(files.domain))).ok_or(user::Error::NoCapability)?;
    let message = Message::new(nacre_files::proto::op::SEPARATE, [what, place, shown, 0]);
    call(cap, &message, 0, clock().saturating_add(nacre_files::attach::JOIN_ANSWER_NS))
}

/// What the shell asks about a partition of the volume that is to leave it, or to
/// stay (`docs/design-strands.md` 5), passed on to the file service: only for a
/// partition that the shell names by its number, its start and its size. `shown` is
/// the shell's fourth word.
#[inline(never)]
fn separate_partition(st: &State<'_>, what: u32, asked: Free, shown: u64) -> Leaving {
    use nacre_files::proto::{separate, status};
    let same = |(extent, number): (Extent, u32)| number != 0 && (number, extent.start, extent.blocks) == (asked.number, asked.start, asked.blocks);
    if !st.extents().zip(st.partitions.numbers).any(same) {
        return Leaving::NotPart;
    }
    let Some(place) = asked.start.checked_mul(u64::from(st.logical)) else { return Leaving::NotPart };
    if st.files.as_ref().is_none_or(|files| ended(files.domain)) || running_driver(st.driver.as_ref(), st.driver_ep).is_none() {
        return Leaving::NotNow;
    }
    let what = match what {
        strand::op::ROOM => separate::ROOM,
        strand::op::BEGIN => separate::BEGIN,
        strand::op::STOP => separate::STOP,
        _ => separate::GIVE_UP,
    };
    match ask_files(st, what, place, shown) {
        Ok(said) if said.label == status::OK && what == separate::ROOM => Leaving::Room(said.words),
        Ok(said) if said.label == status::OK || said.label == status::FAILED => Leaving::Said([said.words[0], said.words[1]]),
        Ok(said) if said.label == status::NOT_FOUND => Leaving::NotPart,
        Ok(_) | Err(user::Error::NoCapability) => Leaving::NotNow,
        Err(_) => Leaving::Unknown,
    }
}

/// Gives the shell its answer: the bits go with a badge of their own.
fn answer_off(answers: u64, report: Report) -> Result<(), user::Error> {
    #[cfg(feature = "usb-crash-test")]
    if ends_at(nacre_supervise::off::Fault::Answer) {
        return Err(user::Error::TimedOut);
    }
    let answer = derive(answers, SIGNAL, report.bits())?;
    let given = user::signal(answer);
    let _ = delete(answer);
    given.map(drop)
}

/// `off`: the file service finishes and is ended, then the driver makes the
/// disk ready for the power to go and is ended. Both are out of `st` when this
/// returns, whatever became of them, so that their ends are nobody's death and
/// nothing is started again; and asked again there is nothing left to do.
fn finish_all(st: &mut State<'_>, grants: u64) -> Report {
    #[cfg(feature = "usb-crash-test")]
    end_driver_at(st, nacre_supervise::off::Fault::Files);
    let files = finish_files(st, grants);
    let alive = st.driver.as_ref().is_some_and(|d| !ended(d.domain));
    if let Some(running) = st.files.take() {
        end_and_reap(running, alive.then_some(st.driver_ep), &mut st.pending);
    }
    close_files(st);
    #[cfg(feature = "usb-crash-test")]
    end_driver_at(st, nacre_supervise::off::Fault::Shutdown);
    let first = st.driver.as_ref().is_some_and(|driver| driver.instance == FIRST_INSTANCE[DRIVER]);
    let asked = match &st.driver {
        Some(driver) if !ended(driver.domain) => ask_shutdown(st.driver_ep),
        _ => Asked::Failed,
    };
    if let Some(running) = st.driver.take() {
        // One that shut its drive down ends by itself.
        if asked != Asked::Done {
            let _ = domain_end(running.domain);
        }
        wait_end(running.domain);
        if !ended(running.domain) {
            let _ = domain_end(running.domain);
            wait_end(running.domain);
        }
        reap_driver(running, st.function);
    }
    Report { files, disk: Disk::after(asked, st.nvme, cfg!(feature = "nvme-write"), st.flushes, first) }
}

/// Has the file service make all it still holds durable, and finds out whether
/// anything it accepted since the start may be lost. Its one client
/// that can change anything, the shell, sends nothing more. A question that was given
/// up on leaves no session behind: the service closes it when it finds nobody to answer.
fn finish_files(st: &State<'_>, grants: u64) -> Files {
    let (Some(files), Some(driver)) = (&st.files, &st.driver) else { return Files::Unconfirmed };
    let Ok(grant) = derive(grants, SEND | GRANT, SHELL_GRANT) else { return Files::Unconfirmed };
    // The generation of a later instance, of one that was put on a new driver, and of a
    // pool that failed is another.
    let writes = !st.nvme || cfg!(feature = "nvme-write");
    let mut generation = if writes { nacre_files::attach::first_generation(FIRST_INSTANCE[FILES]) } else { 0 };
    let mut lost = writes && first_in_doubt();
    let give_up = clock().saturating_add(FINISH_PATIENCE);
    let finished = loop {
        // Without its driver the service waits for a new one, and there will be none.
        if ended(files.domain) || ended(driver.domain) || clock() >= give_up {
            break Files::Unconfirmed;
        }
        match user::files::finish(grant, generation, clock().saturating_add(FINISH_ONE)) {
            // A build that has no way to write the disk cannot have lost anything.
            Ok(user::files::Finished::Durable) if !writes => break Files::Unconfirmed,
            Ok(_) => break Files::Finished,
            // From here on: what is left, as the pool is now.
            Err(user::files::Error::Status(nacre_files::proto::status::LOST)) if generation != 0 => (lost, generation) = (true, 0),
            Err(user::files::Error::Call(user::Error::TimedOut)) => {
                #[cfg(feature = "usb-crash-test")]
                end_driver_at(st, nacre_supervise::off::Fault::Sync);
                #[cfg(feature = "usb-crash-test")]
                if ends_at(nacre_supervise::off::Fault::Service) {
                    let _ = domain_end(files.domain);
                    wait_end(files.domain);
                    println!("root: ended the file service in an off, as the test asks");
                }
            }
            // It is without its driver, or has no session free yet.
            Err(user::files::Error::Status(nacre_files::proto::status::FULL)) => sleep_until(clock().saturating_add(100_000_000)),
            Err(error) => {
                println!("root: off: the file service did not finish: {error:?}");
                break Files::Unconfirmed;
            }
        }
    };
    let _ = delete(grant);
    if lost { Files::Lost } else { finished }
}

/// Asks the driver to make the disk ready for the power to go. The badge that
/// may is this task's alone.
fn ask_shutdown(driver_ep: u64) -> Asked {
    let Ok(sender) = derive(driver_ep, SEND, nacre_blk::SHUTDOWN_BADGE) else { return Asked::Failed };
    let answer = call(sender, &Message::new(op::SHUTDOWN, [0; 4]), 0, clock().saturating_add(nacre_blk::DRIVER_CALL_WAIT_NS));
    let _ = delete(sender);
    match answer {
        Ok(a) if a.label == answer::OK => Asked::Done,
        Ok(a) if a.label == answer::UNSUPPORTED => Asked::Unsupported,
        _ => Asked::Failed,
    }
}

fn drop_probe(probe: &mut Option<u64>) {
    if let Some(probe) = probe.take() {
        let _ = delete(probe);
    }
}

/// Tells the file service its driver was replaced and waits for its answer,
/// which comes after it joined the new driver, flushed and opened the pool
/// again. `true` only for `OK`. The service's own work gives up before this
/// call does (`nacre_files::attach`), so a service that fails says so; a
/// service that ended, or one that does not answer, is the caller's cascade.
fn rewire_files(st: &State<'_>, driver_instance: u32) -> bool {
    let Some(cap) = st.rewire_cap else { return false };
    if st.files.as_ref().is_none_or(|f| ended(f.domain)) {
        return false;
    }
    // The service's capabilities may be read, nothing more. Whether a range
    // takes writes is the range's own field (`fresh_range`).
    let mut given = [0u16; PARTS_MOST];
    let mut count = 0;
    for &range in st.ranges.all() {
        let Ok(range) = derive(range, READ, 0) else { break };
        given[count] = range as u16;
        count += 1;
    }
    let words = [u64::from(st.latch.is_set()), u64::from(driver_instance), 0, 0];
    let answer = if count == st.ranges.count {
        let message = Message::new(nacre_files::proto::op::REWIRE, words).with_capabilities(&given[..count], false);
        call(cap, &message, 0, clock().saturating_add(nacre_files::attach::REWIRE_ANSWER_NS))
    } else {
        Err(user::Error::Full)
    };
    for &range in &given[..count] {
        let _ = delete(u64::from(range));
    }
    matches!(answer, Ok(a) if a.label == nacre_files::proto::status::OK)
}

/// The driver died. With the file service rewirable (`files-rewire`, the
/// default) it is **not** ended: the driver's budget is destroyed (windows
/// unmapped, bus mastering off, tables freed) while it runs and waits, the
/// new driver is started, and the service is put on it (`rewire_files`); if
/// that fails, or is not tried, the cascade is the fallback: the service is
/// ended and restarted, uncounted. Otherwise, as in R5, the service is ended
/// first and restarted with the driver. The driver's budget goes before the
/// service's in every case (`docs/restart-r5.md`). It may block for a long
/// time (`docs/restart-r5.md`), the rewire for at most
/// `nacre_files::attach::REWIRE_ANSWER_NS` more.
fn driver_died(
    st: &mut State<'_>,
    policy: &mut Supervisor<2>,
    restarts: &mut u32,
    driver_restarts: &mut u32,
    given_up: &mut bool,
) {
    let Some(dead) = st.driver.take() else { return };
    let how = domain_info(dead.domain).map(|info| info.how).unwrap_or(0);
    println!("root: the storage driver (instance {}) ended (kind {how})", dead.instance);
    // The sessions of the dead driver went with it.
    st.pending.clear();
    let mut plan = policy.died(DRIVER, clock());
    // The file service is to be put on the new driver: it is left running.
    // One that has ended meanwhile is not rewired (it is its own death, below).
    let mut rewiring = matches!(plan[FILES], Action::Rewire { .. }) && st.files.as_ref().is_some_and(|f| !ended(f.domain));
    // A capability of the old file service to the driver, kept to see that it
    // answers nothing once the driver is back. It proves that revoking the
    // instance's node took what hung from it, no more. Only when it is ended.
    let mut probe = if rewiring { None } else { st.files.as_ref().and_then(|f| derive(f.driver_node, SEND, 0).ok()) };
    // The file service is stopped, not yet destroyed.
    if !rewiring && let Some(running) = st.files.as_ref() {
        let _ = domain_end(running.domain);
    }
    // Without a function of the supervisor's own (the driver claimed it) the
    // function is spent with the driver: nothing is attached to it again.
    let reaped = reap_driver(dead, st.function);
    let mut function_clean = reaped && st.function.is_some();
    if !rewiring && let Some(running) = st.files.take() {
        // No release: the driver it would be sent to is gone.
        end_and_reap(running, None, &mut st.pending);
    }
    // What the file service is owed when the driver serves again: what the
    // first plan said of it (a later plan, after a start that failed, finds
    // it already decided).
    let mut owed_plan = plan[FILES];
    if matches!(plan[FILES], Action::Rewire { .. }) && !rewiring {
        // The file service ended on its own at about the time its driver did:
        // its own death, counted, not a rewire.
        println!("root: the file service had ended on its own before the driver; restarting it");
        if let Some(dead) = st.files.take() {
            end_and_reap(dead, None, &mut st.pending);
        }
        owed_plan = policy.died(FILES, clock())[FILES];
    }
    // Starts of this incident that did not serve. The policy's window does not
    // bound them (`nacre_supervise::MAX_FAILED_STARTS`): a driver that never
    // serves would be started again for as long as it takes, and the file
    // service, waiting for it, would outlast its patience.
    let mut failed_starts = 0u32;
    loop {
        if nacre_supervise::starts_exhausted(failed_starts) && matches!(plan[DRIVER], Action::Restart { .. }) {
            println!("root: the storage driver did not serve in {failed_starts} starts in a row: given up");
            drop_probe(&mut probe);
            end_waiting_files(st);
            give_up_driver(st, given_up, function_clean);
            return;
        }
        match plan[DRIVER] {
            Action::Restart { instance, not_before_ns, .. } if function_clean => {
                sleep_until(not_before_ns);
                st.driver = start_driver(st.boot, st.nvme, st.driver_ep, st.function, Some(st.events), instance, st.latch.is_set(), driver::SERVE);
                policy.started(DRIVER);
                let Some(running) = st.driver.as_ref() else {
                    println!("root: the storage driver did not start (instance {instance})");
                    failed_starts += 1;
                    plan = policy.died(DRIVER, clock());
                    continue;
                };
                let _ = user::domain_notify(running.domain, st.events, ev::DRIVER_ENDED);
                if !wait_serving(st) {
                    println!("root: the storage driver (instance {instance}) did not serve");
                    failed_starts += 1;
                    if let Some(running) = st.driver.take() {
                        let _ = domain_end(running.domain);
                        let until = clock().saturating_add(10_000_000_000);
                        while !ended(running.domain) && clock() < until {
                            sleep_until(clock().saturating_add(1_000_000));
                        }
                        // A function whose space did not go is not attached again.
                        function_clean &= reap_driver(running, st.function);
                    }
                    plan = policy.died(DRIVER, clock());
                    continue;
                }
                *driver_restarts += 1;
                policy.ready(DRIVER, clock());
                println!("root: driver restarted (instance {instance})");
                let before = st.latch.is_set();
                // No answer counts as a refusal: read-only for the rest of the boot.
                let said = driver_info(st.driver_ep);
                st.observe(said);
                if !st.partitions.free.all().is_empty() && !st.partitions.free.driver_restarted(said.map(|words| words[1])) {
                    println!("root: the new driver does not say the same size of the drive: no partition can be joined until the next start");
                }
                if st.latch.is_set() && !before {
                    println!("root: the driver takes no writes, or did not say: read-only for the rest of the boot");
                }
                // Ranges from the new instance: the old ones went with the old budget.
                let mut fresh = Ok(());
                for (slot, extent) in st.ranges.slots.iter_mut().zip(&st.extents).take(st.ranges.count) {
                    let _ = delete(*slot);
                    *slot = u64::from(user::NO_SLOT);
                    match fresh_range(st.range_sender, *extent, st.latch.write_right(extent.write)) {
                        Ok(range) => *slot = range,
                        // One is as bad as all, and the others would be
                        // waited for as long.
                        Err(why) => {
                            fresh = Err(why);
                            break;
                        }
                    }
                }
                match fresh {
                    Ok(()) => {}
                    Err(why) => {
                        println!("root: {why}");
                        // Nothing for the file service to run on: the pair is
                        // given up, and its clients get `GONE`.
                        drop_probe(&mut probe);
                        *given_up = true;
                        close_files(st);
                        return;
                    }
                }
                if let Some(probe) = probe.take() {
                    stale_check(probe);
                }
                // The file service, left running, is put on the new driver. A
                // service that is not there (it ended while the driver was
                // restarted) is its own death; a refusal, a failure and a
                // timeout are the cascade, the next instance, uncounted.
                if rewiring {
                    rewiring = false;
                    if !matches!(owed_plan, Action::Rewire { .. }) {
                        // The plan changed under it: the cascade, then.
                        end_waiting_files(st);
                    } else if st.files.as_ref().is_none_or(|f| ended(f.domain)) {
                        // It ended while it waited for this driver (it gave up
                        // waiting, or it failed): the rewire did not happen, it
                        // is not a death of its own. A service that gives up
                        // waiting is a failed rewire; the cascade's restart, uncounted.
                        println!("root: the file service ended while it waited for the new driver; restarting it, as the cascade does");
                        if let Some(dead) = st.files.take() {
                            let alive = running_driver(st.driver.as_ref(), st.driver_ep);
                            reap_files_instance(dead, alive, &mut st.pending);
                        }
                        let action = policy.rewire_failed(FILES, clock())[FILES];
                        restart_files(st, policy, action, Cause::Driver, restarts, given_up);
                        return;
                    }
                    if st.rewire == Rewire::On && st.files.as_ref().is_some_and(|f| pin_parts(st, nacre_blk::client_badge(f.instance))) && rewire_files(st, instance) {
                        policy.rewired(FILES);
                        println!("root: files rewired (driver instance {instance})");
                        return;
                    }
                    println!("root: the file service did not take the new driver; ending it, as the cascade does");
                    if let Some(running) = st.files.take() {
                        let alive = running_driver(st.driver.as_ref(), st.driver_ep);
                        end_and_reap(running, alive, &mut st.pending);
                    }
                    let action = policy.rewire_failed(FILES, clock())[FILES];
                    restart_files(st, policy, action, Cause::Driver, restarts, given_up);
                    return;
                }
                if let Action::Restart { instance, counted, .. } = owed_plan {
                    let action = Action::Restart { instance, not_before_ns: clock(), counted };
                    restart_files(st, policy, action, Cause::Driver, restarts, given_up);
                }
                return;
            }
            Action::Restart { .. } => {
                println!("root: the driver's DMA space did not go, or there is no function of ours: the function is not attached again this boot");
                drop_probe(&mut probe);
                end_waiting_files(st);
                give_up_driver(st, given_up, false);
                return;
            }
            Action::GiveUp(why) => {
                println!("root: the storage driver given up after {driver_restarts} restarts ({why:?})");
                drop_probe(&mut probe);
                end_waiting_files(st);
                give_up_driver(st, given_up, function_clean);
                return;
            }
            Action::None | Action::Rewire { .. } => {
                drop_probe(&mut probe);
                return;
            }
        }
    }
}

/// The file service that was left running for a rewire that will not come
/// (the pair is given up): it is ended, with no driver to release anything
/// at, before its clients' endpoint is closed.
fn end_waiting_files(st: &mut State<'_>) {
    if let Some(running) = st.files.take() {
        end_and_reap(running, None, &mut st.pending);
    }
}

/// A capability of a dead instance answers nothing: not `OK`, not the new
/// instance's answer.
fn stale_check(probe: u64) {
    let answer = call(probe, &Message::new(op::INFO, [0; 4]), 0, clock().saturating_add(5_000_000_000));
    match answer {
        Err(error) => println!("root: stale driver capability of the dead file service: refused ({error:?})"),
        Ok(a) => println!("root: WRONG, a stale driver capability of the dead file service was answered ({})", a.label),
    }
    let _ = delete(probe);
}

/// Closes the file service's endpoint, once: by the next time its slot may hold
/// something else.
fn close_files(st: &mut State<'_>) {
    let endpoint = core::mem::replace(&mut st.files_ep, u64::from(user::NO_SLOT));
    if endpoint != u64::from(user::NO_SLOT) {
        let _ = delete(endpoint);
    }
}

/// The pair is given up. The file service's endpoint closes, so every client's
/// call is `GONE`. An NVMe driver is started once more, with no clients, only
/// to flush and shut the drive down (`docs/design-restart.md` decision 6), if
/// its function is intact.
fn give_up_driver(st: &mut State<'_>, given_up: &mut bool, shutdown_start: bool) {
    *given_up = true;
    close_files(st);
    st.closed = true;
    if !(st.nvme && shutdown_start) {
        if st.nvme {
            println!("root: the NVMe drive is NOT shut down: its function is not safe to start a driver on");
        }
        let _ = delete(st.driver_ep);
        return;
    }
    println!("root: starting the NVMe driver once more, to flush and shut the drive down");
    let Some(last) = start_driver(st.boot, true, st.driver_ep, st.function, None, SHUTDOWN_INSTANCE, true, driver::SHUTDOWN_ONLY) else {
        println!("root: the NVMe driver for the shutdown did not start: the drive is NOT shut down");
        let _ = delete(st.driver_ep);
        return;
    };
    let until = clock().saturating_add(DRIVER_PATIENCE);
    while !ended(last.domain) && clock() < until {
        sleep_until(clock().saturating_add(10_000_000));
    }
    if !ended(last.domain) {
        println!("root: the NVMe driver for the shutdown did not end in time: stopping it; the drive may NOT be shut down");
        let _ = domain_end(last.domain);
        sleep_until(clock().saturating_add(100_000_000));
    }
    let _ = reap_driver(last, st.function);
    let _ = delete(st.driver_ep);
}
