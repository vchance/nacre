//! The driver for xHCI USB controllers (`docs/design-usb.md`, stage U4). The
//! logic is in the crate `nacre-xhci`, whose documentation lists what a program
//! owes it; this program gives it the registers, memory the controller shares,
//! its interrupt and the loop around `Bus`, and serves the device list to the
//! root task.
//!
//! The root task claims the function and gives this program the function (with
//! `CONTROL` only), the BAR, an endpoint and two notifications
//! (`user::link::usb`). The program holds the only DMA space of the function and
//! maps nothing but its own memory in it, all below 4 GiB. It takes the
//! controller over and resets it with bus mastering off, then attaches the
//! space. It sleeps until the controller's message, a call of the root task or
//! the bus's next deadline; only on a machine that does not remap interrupts,
//! which gives no message, does it look on a timer, and it says so.
//!
//! Class drivers get a session to one interface each (`sessions`, stage U5):
//! the root task names it with `BIND`, the driver brings a ring and two pools
//! with `ATTACH`.
//!
//! What the controller and the devices say reaches the log only as numbers, and
//! the lines they can cause are limited in number. Hubs are walked by
//! the bus. Of the functions `Bus` knows, sticks are bound, on a port or behind
//! hubs, and a keyboard only at the port path the root task says the owner named
//! (`usb-keyboard=`).
#![no_std]
#![no_main]

use user::mapping::Addr;
use user::mapping::Spot;
use core::sync::atomic::{compiler_fence, Ordering};

use nacre_usb::bind::{Kind, Named, Outcome, PortPath, Why};
#[cfg(feature = "usb-report")]
use core::sync::atomic::AtomicU64;
#[cfg(feature = "usb-report")]
use nacre_usb::about::{About, Firmware, Ports};
use nacre_usb::Speed;
use nacre_xhci::{
    halt, hand_off, probe, reset, start, Bus, BusEvent, Caps, DeviceId, DeviceInfo, Failed, HandOff, Hw, Reset, Store,
    BUS_MEMORY_BYTES, EMPTY_NS, MAX_DEVICES, PAGE_BYTES,
};
use user::link::usb::{
    doorbell_bit, unmapped_bit, verdict, At, Record, ATTACH, BAD, BAR, BELL, BIND, BIT_CALL, BIT_INTERRUPT, CHANGED, END,
    FUNCTION, GIVE_UP, GRANT_HID, KEYBOARD_PATH_SHIFT, LIST, MOUSE_FOLLOWS, NAME_MOUSE, NAME_NET, NAME_NET_NS, NET_FOLLOWS, OK,
    PORT_OFF, PRETEND_STUCK, SERVICE, SESSIONS, STATS, UNBIND,
};
use user::sync::Mutex;
use user::window::Mapped;
use user::{
    allocate, clock, create_notification, create_reply, delete, dma_attach, dma_create, dma_info, dma_map, guarded,
    interrupt_ack, interrupt_bind, map, message, println, receive, reply, signal, slots, wait_until, Message, BUDGET,
    NEVER, NO_SLOT,
};

#[path = "xhci/sessions.rs"]
mod sessions;
use sessions::Sessions;

user::program!(main);

/// The ports `xhci` may be told of after it starts, a bit each.
const NET: u8 = 1;
const MOUSE: u8 = 2;

// Ports turned off before the first look stay so: that look comes before an
// empty one of them may be taken up again.
const _: () = assert!(NAME_NET_NS < EMPTY_NS);

/// A line for the report of the kernel `usb-report`, which keeps those that
/// begin with `usbr: `; nothing in any other kernel.
macro_rules! report {
    ($($text:tt)*) => {
        if cfg!(feature = "usb-report") {
            println!("usbr: {}", format_args!($($text)*));
        }
    };
}

const PAGE: usize = PAGE_BYTES as usize;
/// Where things are mapped in this program.
const BAR_AT: Spot = user::spot!(0x5000_0000, BAR_MOST);
const SHARED_AT: Spot = user::spot!(0x5800_0000, 16 << 20);
const SCRATCH_AT: Spot = user::spot!(0x5900_0000, 16 << 20);
/// Where the controller sees them: below 4 GiB, whatever it says it can
/// address, and the shared memory at a multiple of 64 KiB.
const SHARED_IOVA: u64 = 0x1000_0000;
const SCRATCH_IOVA: u64 = 0x2000_0000;
/// The most of a BAR that is taken: real controllers have 64 KiB or less.
const BAR_MOST: usize = 1 << 20;
/// While the call that a doorbell announced has not come, it is looked for this
/// often: the root task makes it next, but may not be running.
const OWED_NS: u64 = 10_000_000;
/// Without a message interrupt the event ring is looked at this often.
const POLL_NS: u64 = 20_000_000;
/// After this many passes in a row with nothing to sleep for, each further one
/// sleeps 1 ms all the same, so that work or a deadline that never ends takes
/// part of a core and not all of it.
const EAGER_MOST: u32 = 64;
/// A class driver's call that its doorbell announced is looked for this long.
const OWED_MOST_NS: u64 = 5_000_000_000;
/// Lines that the controller and the devices can cause, in each [`LOG_NS`].
const LOG_LINES: u32 = 16;
const LOG_NS: u64 = 60_000_000_000;

/// The bus's state, about 76 KiB: not on the stack.
static STORE: Mutex<Store> = Mutex::new(Store::new());

fn main(argument: usize) {
    for slot in [FUNCTION, BAR, SERVICE, BELL, CHANGED, GIVE_UP] {
        slots::reserve(slot);
    }
    if let Err(what) = run(argument) {
        println!("xhci: {what}");
        report!("the controller's driver gave up: {what}");
    }
}

// The barriers of `Hw`. The shared memory is ordinary cached memory that the
// controller's accesses are coherent with; the registers are uncached.

/// x86 does not reorder a store with an earlier load or store, and a store to
/// an uncached register is not passed by earlier stores: only the compiler has
/// to be held.
#[cfg(target_arch = "x86_64")]
fn barrier_release() {
    compiler_fence(Ordering::Release);
}

/// x86 does not reorder a load with a later load.
#[cfg(target_arch = "x86_64")]
fn barrier_acquire() {
    compiler_fence(Ordering::Acquire);
}

/// Arm reorders freely, and a device is an observer outside the inner shareable
/// domain that `fence` covers: `dmb osh` orders every earlier load and store
/// before every later store, to memory and to device registers.
#[cfg(target_arch = "aarch64")]
fn barrier_release() {
    compiler_fence(Ordering::Release);
    // SAFETY: a barrier instruction: it touches no memory, register or stack.
    // Without `nomem` the compiler keeps accesses on their side of it.
    unsafe { core::arch::asm!("dmb osh", options(nostack, preserves_flags)) }
}

/// `dmb oshld` orders earlier loads, those of registers too, before later
/// loads and stores.
#[cfg(target_arch = "aarch64")]
fn barrier_acquire() {
    // SAFETY: as above.
    unsafe { core::arch::asm!("dmb oshld", options(nostack, preserves_flags)) }
    compiler_fence(Ordering::Acquire);
}

/// The controller: its registers, the memory it shares, its scratchpads, and a
/// notification nothing signals, to sleep on.
struct Machine {
    bar: Mapped,
    shared: Mapped,
    scratch: Option<Mapped>,
    never: u64,
    /// The test's: every Disable Slot is spoilt.
    #[cfg(feature = "usb-crash-test")]
    refuse: bool,
}

impl Hw for Machine {
    fn read32(&mut self, offset: usize) -> u32 {
        let value = self.bar.read32(offset);
        // A load of memory must not be done before the status that says to
        // look there.
        barrier_acquire();
        value
    }

    fn write32(&mut self, offset: usize, value: u32) {
        self.bar.write32(offset, value)
    }

    fn write64(&mut self, offset: usize, value: u64) {
        self.bar.write64(offset, value)
    }

    fn write8(&mut self, offset: usize, value: u8) {
        self.bar.write8(offset, value)
    }

    fn load(&mut self, at: usize) -> u32 {
        self.shared.read32(at)
    }

    fn store(&mut self, at: usize, value: u32) {
        // The test's: a Disable Slot command on the command ring is made one
        // for a slot there is not, which the controller refuses.
        #[cfg(feature = "usb-crash-test")]
        let value = {
            use nacre_xhci::ring::{trb, COMMAND_RING};
            let ring = COMMAND_RING.0..COMMAND_RING.0 + COMMAND_RING.1;
            let kind = value >> trb::TYPE_SHIFT & 63;
            if self.refuse && ring.contains(&at) && at % 16 == 12 && kind == trb::DISABLE_SLOT {
                value | 0xff << 24
            } else {
                value
            }
        };
        self.shared.write32(at, value)
    }

    fn scratchpad(&mut self, page: u16) -> u64 {
        // The crate asks only for pages below `Caps::scratchpads`, which the
        // memory was sized for; the window's own check ends the program else.
        let at = usize::from(page) * PAGE;
        if let Some(scratch) = self.scratch {
            scratch.zero(at, PAGE);
        }
        SCRATCH_IOVA + at as u64
    }

    fn release(&mut self) {
        barrier_release()
    }

    fn acquire(&mut self) {
        barrier_acquire()
    }

    fn now(&mut self) -> u64 {
        clock()
    }

    fn idle(&mut self, deadline: u64, turn: u32) {
        // From a microsecond to a millisecond.
        let pause = 1000u64 << turn.min(10);
        let _ = wait_until(self.never, u64::MAX, clock().saturating_add(pause).min(deadline));
    }
}

/// The controller did not halt: the root task is not to start a driver on it
/// again.
fn stuck() {
    println!("xhci: the controller did not halt within 100 ms; it is not to be used again");
    let _ = signal(GIVE_UP);
}

fn run(argument: usize) -> Result<(), &'static str> {
    let pages = argument & (PRETEND_STUCK as usize - 1);
    let keyboard = PortPath::from_word((argument as u64 >> KEYBOARD_PATH_SHIFT) as u32);
    let named = Named { keyboard, net: None, mouse: None };
    // The ports that are still to be named (`NET`, `MOUSE`).
    let follows = if argument as u64 & NET_FOLLOWS != 0 { NET } else { 0 }
        | if argument as u64 & MOUSE_FOLLOWS != 0 { MOUSE } else { 0 };
    let pretend_stuck = cfg!(feature = "usb-crash-test") && argument as u64 & PRETEND_STUCK != 0;
    #[cfg(feature = "usb-crash-test")]
    let refuse = argument as u64 & user::link::usb::PRETEND_REFUSE != 0;
    let bytes = pages.checked_mul(PAGE).filter(|&n| n != 0 && n <= BAR_MOST).ok_or("the BAR's size is refused")?;
    map(BAR, BAR_AT.at(bytes)).map_err(|_| "could not map the BAR")?;
    // SAFETY: `BAR` is the function's whole BAR of `bytes` (the root task takes
    // it at the size the kernel measured), mapped at `BAR_AT` just above,
    // uncached, and not unmapped while this program runs.
    let bar = unsafe { Mapped::new(BAR_AT.here(), bytes) };
    let (quality, _, _) = dma_info(FUNCTION).map_err(|_| "no function")?;
    // A class driver's memory may go while it is read.
    guarded::arm().map_err(|_| "this kernel cannot recover a fault")?;
    if quality & abi::dma::quality::CONFINED == 0 || quality & abi::dma::quality::TRUSTED != 0 {
        return Err("the controller is not confined; refused");
    }
    let never = create_notification(BUDGET).map_err(|_| "no notification")?;
    let mut machine = Machine {
        bar,
        shared: bar,
        scratch: None,
        never,
        #[cfg(feature = "usb-crash-test")]
        refuse,
    };

    // Bus mastering is off until the space is attached, below: nothing the
    // firmware left in the controller reaches memory.
    let caps = probe(&mut machine, bytes).map_err(|why| {
        println!("xhci: the registers were refused: {why:?}");
        report!("the controller's registers were refused: {why:?}");
        "not a controller this driver serves"
    })?;
    #[cfg(feature = "usb-report")]
    let mut about = capabilities(&caps);
    let failed = |step: &'static str| {
        move |why: nacre_xhci::Failed| {
            println!("xhci: {step}: {why:?}");
            report!("the controller could not be taken over: {step}: {why:?}");
            "the controller could not be taken over"
        }
    };
    #[cfg(feature = "usb-report")]
    let asked = clock();
    let hand = hand_off(&mut machine, &caps).map_err(failed("the hand-off"))?;
    #[cfg(feature = "usb-report")]
    {
        let ms = (clock() - asked) / 1_000_000;
        about.firmware = match hand {
            HandOff::None => Firmware::None,
            HandOff::Released => Firmware::Released,
            HandOff::Taken => Firmware::Taken,
        };
        about.firmware_ms = u32::try_from(ms).unwrap_or(u32::MAX);
        about.firmware_line(|line| report!("{line}"));
        keep_details(&about);
    }
    // The test's controller that does not halt is found when the root task
    // next speaks: what is said then comes while that call is under way.
    if pretend_stuck {
        let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
        let _ = signal(CHANGED);
        let _ = receive(SERVICE, answer, 4, clock().saturating_add(OWED_MOST_NS));
    }
    report!("stage: halting and resetting the controller");
    let halted = match halt(&mut machine, &caps) {
        Ok(_) if pretend_stuck => Err(Failed::NotHalted),
        other => other,
    };
    if halted == Err(Failed::NotHalted) {
        stuck();
    }
    let halted = halted.map_err(failed("the halt"))?;
    let reset = reset(&mut machine, &caps, halted).map_err(failed("the reset"))?;
    report!("the controller is halted and reset");
    println!(
        "xhci: version {:x}.{:02x}, {} ports, {} slots, {} scratchpads, contexts of {} bytes; {}",
        caps.hci_version >> 8,
        caps.hci_version & 0xff,
        caps.max_ports,
        caps.max_slots,
        caps.scratchpads,
        caps.context_bytes,
        match hand {
            HandOff::None => "no firmware hand-off",
            HandOff::Released => "the firmware has let go",
            HandOff::Taken => "TAKEN from a firmware that did not let go",
        }
    );

    let shared = own_memory(BUS_MEMORY_BYTES.div_ceil(PAGE), SHARED_AT.at(BUS_MEMORY_BYTES.div_ceil(PAGE) * PAGE))?;
    machine.shared = shared.1;
    // Scratchpads in pieces of one window each (at most 1 023 pages: two).
    let mut scratch = [None; 2];
    let wanted = usize::from(caps.scratchpads);
    let mut done = 0;
    for piece in &mut scratch {
        let pages = (wanted - done).min(abi::dma::WINDOW_PAGES);
        if pages == 0 {
            break;
        }
        *piece = Some(own_memory(pages, SCRATCH_AT.part(done * PAGE, pages * PAGE))?);
        done += pages;
    }
    if done != wanted {
        return Err("too many scratchpads");
    }
    if wanted > 0 {
        // SAFETY: the pieces above are mapped one after the other from
        // `SCRATCH_AT`, `wanted` pages in all, writable, until the program ends.
        machine.scratch = Some(unsafe { Mapped::new(SCRATCH_AT.here(), wanted * PAGE) });
    }

    let space = dma_create(BUDGET).map_err(|_| "could not make a DMA space")?;
    // From here every way out goes through the `delete` below, which turns bus
    // mastering off before this program's memory goes anywhere.
    let result = (|| {
        dma_map(space, shared.0, SHARED_IOVA, true).map_err(|_| "could not map the rings for the controller")?;
        for (n, (memory, _)) in scratch.iter().flatten().enumerate() {
            let at = SCRATCH_IOVA + (n * abi::dma::WINDOW_PAGES * PAGE) as u64;
            dma_map(space, *memory, at, true).map_err(|_| "could not map the scratchpads for the controller")?;
        }
        dma_attach(space, FUNCTION).map_err(|_| "could not attach the DMA space")?;
        let wake = create_notification(BUDGET).map_err(|_| "no notification")?;
        STORE.with(wake, |store| serve(&mut machine, &caps, reset, store, space, named, follows))
    })();
    // A controller that was given up is halted if it will be; then its bus
    // mastering goes, whether it halted or not.
    if result.is_err() && halt(&mut machine, &caps) == Err(Failed::NotHalted) {
        stuck();
    }
    if delete(space).is_err() {
        println!("xhci: WRONG, could not delete the DMA space");
    }
    result
}

/// What `ABOUT` answers, in its words, filled as the values become known.
#[cfg(feature = "usb-report")]
static DETAILS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

#[cfg(feature = "usb-report")]
fn details() -> [u64; 4] {
    core::array::from_fn(|n| DETAILS[n].load(Ordering::Relaxed))
}

#[cfg(feature = "usb-report")]
fn keep_details(about: &About) {
    for (kept, word) in DETAILS.iter().zip(about.words()) {
        kept.store(word, Ordering::Relaxed);
    }
}

/// The values of `docs/design-usb.md` 2.6 that differ between controllers.
#[cfg(feature = "usb-report")]
fn capabilities(caps: &Caps) -> About {
    let of = |usb| {
        let ports = (1..=caps.max_ports).filter(|&p| caps.protocol(p).is_some_and(|protocol| protocol.usb == usb));
        Ports {
            count: ports.clone().count() as u8,
            first: ports.clone().next().unwrap_or(0),
            last: ports.last().unwrap_or(0),
        }
    };
    let about = About {
        version: caps.hci_version,
        ports: caps.max_ports,
        slots: caps.max_slots,
        scratchpads: caps.scratchpads,
        context_bytes: caps.context_bytes,
        addresses_64: caps.addresses_64,
        usb2: of(nacre_xhci::Usb::Two),
        usb3: of(nacre_xhci::Usb::Three),
        legacy: caps.legacy_offset().and_then(|at| u32::try_from(at).ok()),
        ..About::default()
    };
    about.capability_lines(|line| report!("{line}"));
    about
}

/// `pages` pages of this program's budget, mapped here at `at` and zeroed.
fn own_memory(pages: usize, at: Addr) -> Result<(u64, Mapped), &'static str> {
    let memory = allocate(pages).map_err(|_| "no memory for the controller")?;
    map(memory, at).map_err(|_| "could not map the controller's memory")?;
    // SAFETY: `memory` is `pages` pages, mapped writable at `at` just above and
    // kept mapped until this program ends; the controller reaches it only once
    // it has a window, after this zeroing.
    let mapped = unsafe { Mapped::new(at.get(), pages * PAGE) };
    mapped.zero(0, pages * PAGE);
    Ok((memory, mapped))
}

/// The lines that the controller and the devices can cause.
struct Log {
    since: u64,
    lines: u32,
    left_out: u64,
}

impl Log {
    /// Whether the line was printed.
    fn line(&mut self, text: core::fmt::Arguments<'_>) -> bool {
        let now = clock();
        if now.saturating_sub(self.since) >= LOG_NS {
            self.since = now;
            self.lines = 0;
        }
        if self.lines < LOG_LINES {
            self.lines += 1;
            println!("xhci: {text}");
            true
        } else {
            self.left_out += 1;
            false
        }
    }
}

/// What `STATS` answers.
#[derive(Default)]
struct Stats {
    wakes: u64,
    busy: u64,
    /// When the program last woke.
    awake: u64,
}

/// Starts the controller and runs the bus until it is given up.
fn serve(
    machine: &mut Machine,
    caps: &Caps,
    reset: Reset,
    store: &mut Store,
    space: u64,
    named: Named,
    mut follows: u8,
) -> Result<(), &'static str> {
    report!("stage: starting the controller (it runs and reaches memory from here)");
    let controller = start(machine, caps, reset, SHARED_IOVA, MAX_DEVICES as u8).map_err(|why| {
        println!("xhci: the start: {why:?}");
        report!("the controller did not start: {why:?}");
        "the controller did not start"
    })?;
    let mut bus = Bus::new(controller, store, named).map_err(|_| "the memory is not below 4 GiB")?;

    let interrupt = message(FUNCTION).ok().filter(|&i| interrupt_bind(i, BELL, BIT_INTERRUPT).is_ok());
    match interrupt {
        Some(_) => println!("xhci: the interrupt is the controller's message"),
        None => println!("xhci: no message interrupt; looking every {} ms", POLL_NS / 1_000_000),
    }
    #[cfg(feature = "usb-report")]
    {
        let message = interrupt.is_some();
        // Said whatever the root task will make of the other values.
        About { message, ..About::default() }.interrupt_line(|line| report!("{line}"));
        if let Some(mut about) = About::from_words(details(), BAR_MOST) {
            about.message = message;
            keep_details(&about);
        }
    }
    let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
    let mut log = Log { since: clock(), lines: 0, left_out: 0 };
    let mut stats = Stats { awake: clock(), ..Stats::default() };
    let mut counts = bus.controller().counts();
    let mut sequence = 1;
    let mut eager = 0;
    // The bus is polled after an interrupt and at its deadlines only, as its
    // crate asks: a call of the root task moves nothing. The first look at
    // the ports is due at once.
    let mut due = true;
    // The doorbells that have rung and whose calls have not been taken: bits
    // of `BELL`, and when the last of a class driver's rang.
    let mut owed = 0u64;
    let mut owed_since = 0;
    // Calls were left over from the last pass.
    let mut backlog = false;
    let mut sessions = Sessions::new(space, BELL);
    // Set while the port of the network adapter or of the mouse is still to be
    // named: until then no port is looked at.
    let mut held = (follows != 0).then(|| clock().saturating_add(NAME_NET_NS));
    // Set once a slot could not be disabled: when this program ends.
    let mut ending: Option<u64> = None;
    report!("stage: looking at the ports: the first port reset");
    // The first sign of life: the root task asks nothing before it.
    let _ = signal(CHANGED);
    loop {
        if held.is_some_and(|until| clock() >= until) {
            held = None;
            follows = 0;
            due = true;
        }
        let more = held.is_none() && due && {
            let mut changed = false;
            let again = bus.poll(machine, |event| match event {
                BusEvent::Added(_) | BusEvent::Removed(_) => changed = true,
                BusEvent::Failed { port, why } => {
                    if log.line(format_args!("port {port}: no device listed: {why:?}")) {
                        report!("port {port}: something is connected that could not be listed: {why:?}");
                    }
                }
                BusEvent::PortOff(port) => {
                    report!("port {port}: turned off after too many failures");
                    log.line(format_args!(
                        "port {port}: turned off after too many failures or returns; take the device out, \
                         wait a few seconds and put it back to try again"
                    ));
                    changed = true;
                }
                BusEvent::PortOn(port) => {
                    log.line(format_args!("port {port}: connected again; the port is on"));
                    changed = true;
                }
                BusEvent::Hub { at, note } => {
                    if log.line(format_args!("port {at}: {note}")) {
                        report!("port {at}: {note}");
                    }
                }
                event @ (BusEvent::Done { .. } | BusEvent::SessionGone(_) | BusEvent::Released(_)) => {
                    sessions.event(event)
                }
            });
            let again = match again {
                Ok(again) => again,
                Err(dead) => {
                    println!("xhci: the controller is given up: {dead:?}");
                    report!("the controller is given up: {dead:?}");
                    return give_up(bus, machine, caps, &mut sessions);
                }
            };
            // A slot the controller will not disable keeps its memory until the
            // controller is reset, which is the next instance's start. The root
            // task is told the port, to count it, and then this program ends.
            if ending.is_none() && bus.quarantined() != 0 {
                println!("xhci: a slot could not be disabled; ending, to have the controller reset");
                report!("the controller's driver ends: a slot could not be disabled");
                ending = Some(clock().saturating_add(LOST_NS));
                changed = true;
            }
            if changed {
                sequence += 1;
                let _ = signal(CHANGED);
            }
            if bus.controller().counts() != counts {
                counts = bus.controller().counts();
                log.line(format_args!(
                    "ignored so far: {} completions, {} port events, {} other events",
                    counts.spurious_completions, counts.bad_ports, counts.other_events
                ));
            }
            again
        };
        if ending.is_some_and(|at| clock() >= at) {
            return give_up(bus, machine, caps, &mut sessions);
        }
        sessions.settle(&mut bus);
        sessions.expire(&mut bus, machine, &mut log);
        let mut took = sessions.serve(&mut bus, machine);
        #[cfg(feature = "usb-crash-test")]
        if core::mem::take(&mut sessions.fault) {
            sessions.faulted = true;
            println!("xhci: taking the rings from the controller, as the test asks");
            let _ = user::dma_unmap(space, SHARED_IOVA);
            ending = Some(clock().saturating_add(LOST_NS / 2));
        }
        #[cfg(feature = "usb-crash-test")]
        if sessions.hang {
            println!("xhci: hanging, as the test asks");
            loop {
                machine.idle(u64::MAX, u32::MAX);
            }
        }
        if !took {
            // Asleep soon: say so, then look once more.
            sessions.arm();
            took = sessions.serve(&mut bus, machine);
        }
        let now = clock();
        let mut deadline = match held {
            _ if more || took || backlog => 0,
            Some(until) => until,
            None => bus.next_deadline().unwrap_or(NEVER),
        };
        deadline = deadline.min(sessions.next_deadline());
        deadline = deadline.min(ending.unwrap_or(NEVER));
        // Deadlines that stay in the past must not take the whole core.
        eager = if deadline <= now { eager + 1 } else { 0 };
        if eager > EAGER_MOST {
            deadline = now.saturating_add(1_000_000);
        }
        if interrupt.is_none() {
            deadline = deadline.min(now.saturating_add(POLL_NS));
        }
        if owed != 0 {
            deadline = deadline.min(now.saturating_add(OWED_NS));
        }
        let asleep = deadline > now;
        if asleep {
            stats.busy += now.saturating_sub(stats.awake);
        }
        let bits = match wait_until(BELL, 0, deadline) {
            Ok(bits) => bits,
            Err(user::Error::TimedOut) => 0,
            Err(_) => return Err("could not wait for the interrupt"),
        };
        if asleep {
            stats.awake = clock();
            stats.wakes += 1;
        }
        if bits & BIT_INTERRUPT != 0
            && let Some(interrupt) = interrupt
        {
            // Before the ring is looked at again.
            let _ = interrupt_ack(interrupt);
        }
        owed |= bits & BIT_CALL;
        for n in 0..SESSIONS {
            if bits & unmapped_bit(n) != 0 {
                sessions.unmapped(&mut bus, n);
            }
            if bits & doorbell_bit(n) != 0 && sessions.awaits(n) {
                owed |= doorbell_bit(n);
                owed_since = clock();
            }
        }
        // A doorbell whose call can no longer come.
        for n in (0..SESSIONS).filter(|&n| !sessions.awaits(n)) {
            owed &= !doorbell_bit(n);
        }
        let mut asked = Asked::default();
        if owed != 0 || backlog {
            backlog =
                answer_calls(&mut bus, machine, &mut sessions, answer, sequence, &stats, log.left_out, &mut owed, &mut asked, &mut follows);
            if asked.lost_told {
                let soon = clock().saturating_add(LOST_TOLD_NS);
                ending = ending.map(|at| at.min(soon));
            }
            if asked.named && follows == 0 {
                held = None;
            }
            #[cfg(feature = "usb-crash-test")]
            if asked.fault {
                sessions.faulted = true;
                println!("xhci: taking the rings from the controller, as the test asks");
                let _ = user::dma_unmap(space, SHARED_IOVA);
                ending = Some(clock().saturating_add(LOST_NS / 2));
            }
            if let Some(port) = asked.off {
                log.line(format_args!(
                    "port {}: turned off by the system; it is on again after a new connection",
                    At(port)
                ));
                sequence += 1;
                let _ = signal(CHANGED);
            }
            // A class driver that rang and did not call.
            if clock().saturating_sub(owed_since) > OWED_MOST_NS {
                owed &= BIT_CALL;
            }
        }
        // Without a message the timer is the interrupt.
        // A `STATS` looks at the controller's status too: one that has stopped
        // sends nothing.
        due = more
            || asked.named
            || asked.status
            || bits & BIT_INTERRUPT != 0
            || interrupt.is_none()
            || bus.next_deadline().is_some_and(|at| at <= clock());
    }
}

/// Ends the bus: its class drivers are told, with what they asked, and the
/// controller is halted if it will be.
fn give_up(
    bus: Bus<'_>,
    machine: &mut Machine,
    caps: &Caps,
    sessions: &mut Sessions,
) -> Result<(), &'static str> {
    let stopped = bus.abandon(|event| sessions.event(event));
    match halt(machine, caps) {
        Ok(halted) => stopped.release(&halted, |_| {}),
        Err(Failed::NotHalted) => stuck(),
        Err(_) => {}
    }
    // The test's faulted instance is slow to exit, answering nothing: a call of
    // the root task's is then waiting when it does, as happens by chance on a
    // loaded machine.
    #[cfg(feature = "usb-crash-test")]
    if sessions.faulted {
        let until = clock().saturating_add(3_000_000_000);
        while clock() < until {
            machine.idle(until, u32::MAX);
        }
    }
    Err("ending")
}

/// The most calls answered before the bus, the rings and the time limits are
/// looked at again: a caller that calls without pause holds nothing else up.
const CALLS_A_PASS: usize = 8;

/// What the calls asked beyond their answers.
#[derive(Default)]
struct Asked {
    status: bool,
    off: Option<u32>,
    /// The end of the list said which ports' slots could not be disabled.
    lost_told: bool,
    /// A port that was awaited was named.
    named: bool,
    /// The test's: the rings are to be taken from the controller.
    #[cfg(feature = "usb-crash-test")]
    fault: bool,
}

/// How long the root task is given to read which port's slot could not be
/// disabled, before this program ends all the same; and how long it has after
/// it was answered.
const LOST_NS: u64 = 1_000_000_000;
const LOST_TOLD_NS: u64 = 100_000_000;

/// Takes the calls that have come, which doorbells announced, and answers
/// [`CALLS_A_PASS`] of them, clearing what of `owed` they were. Whether more
/// may be waiting.
#[allow(clippy::too_many_arguments)]
fn answer_calls(
    bus: &mut Bus<'_>,
    machine: &mut Machine,
    sessions: &mut Sessions,
    answer: u64,
    sequence: u64,
    stats: &Stats,
    left_out: u64,
    owed: &mut u64,
    asked: &mut Asked,
    follows: &mut u8,
) -> bool {
    for _ in 0..CALLS_A_PASS {
        // A deadline that has passed takes a waiting caller and waits for none.
        let Ok(got) = receive(SERVICE, answer, 4, clock()) else {
            return false;
        };
        let m = got.message;
        let attaching = m.label == ATTACH && got.badge != 0;
        #[cfg(feature = "usb-crash-test")]
        if got.badge == 0 && m.label == user::link::usb::HANG {
            println!("xhci: hanging, as the test asks");
            loop {
                machine.idle(u64::MAX, u32::MAX);
            }
        }
        #[cfg(feature = "usb-crash-test")]
        if got.badge == 0 && m.label == user::link::usb::FAULT {
            asked.fault = true;
        }
        let said = match (got.badge, m.label) {
            #[cfg(feature = "usb-crash-test")]
            (0, user::link::usb::FAULT) => Message::new(OK, [0; 4]),
            (0, LIST) => match record(bus, m.words[0], sequence) {
                Some(record) => Message::new(OK, record.words()),
                None => {
                    let off = (1..=64u8).filter(|&p| bus.port_is_off(p)).fold(0u64, |m, p| m | 1 << (p - 1));
                    asked.lost_told = bus.quarantined() != 0;
                    let busy = bus.listing_port().map_or(0, u64::from);
                    Message::new(END, [off, bus.quarantined(), sequence, busy])
                }
            },
            (0, STATS) => {
                asked.status = true;
                let faults = dma_info(FUNCTION).map_or(u64::MAX, |(_, faults, _)| faults);
                let busy = stats.busy + clock().saturating_sub(stats.awake);
                Message::new(OK, [stats.wakes, busy, faults, left_out])
            }
            #[cfg(feature = "usb-report")]
            (0, user::link::usb::ABOUT) => Message::new(OK, details()),
            (0, PORT_OFF) => match u32::try_from(m.words[0]) {
                Ok(port) if bus.port_off(machine, port) => {
                    asked.off = Some(port);
                    Message::new(OK, [0; 4])
                }
                _ => Message::new(BAD, [0; 4]),
            },
            (0, what @ (NAME_NET | NAME_MOUSE)) => {
                let bit = if what == NAME_NET { NET } else { MOUSE };
                let word = u32::try_from(m.words[0]).ok();
                match word.map(|w| (w, PortPath::from_word(w))) {
                    Some((word, path)) if *follows & bit != 0 && (word == 0 || path.is_some()) => {
                        if bit == NET {
                            bus.name_net(path);
                        } else {
                            bus.name_mouse(path);
                        }
                        *follows &= !bit;
                        asked.named = true;
                        Message::new(OK, [0; 4])
                    }
                    _ => Message::new(BAD, [0; 4]),
                }
            }
            (0, GRANT_HID) => match grant(bus, m.words) {
                Some(()) => {
                    asked.named = true;
                    Message::new(OK, [0; 4])
                }
                None => Message::new(BAD, [0; 4]),
            },
            (0, BIND) => sessions.bind(bus, m.words),
            (0, UNBIND) => sessions.unbind(bus, m.words[0]),
            (badge, ATTACH) if badge != 0 => match sessions.place_of(badge) {
                Some(n) => {
                    *owed &= !doorbell_bit(n);
                    sessions.attach(bus, n, &m)
                }
                None => {
                    for slot in m.slots.into_iter().filter(|&s| s != NO_SLOT) {
                        let _ = delete(u64::from(slot));
                    }
                    Message::new(BAD, [0; 4])
                }
            },
            _ => Message::new(BAD, [0; 4]),
        };
        // Capabilities that nothing takes.
        if !attaching {
            for slot in m.slots.into_iter().filter(|&s| s != NO_SLOT) {
                let _ = delete(u64::from(slot));
            }
        }
        if got.badge == 0 {
            *owed &= !BIT_CALL;
        }
        // An answer that the caller did not get leaves what it lends here.
        if !m.called() || reply(answer, &said).is_err() {
            for slot in said.slots.into_iter().filter(|&s| s != NO_SLOT) {
                let _ = delete(u64::from(slot));
            }
        }
    }
    true
}

/// `GRANT_HID`: the port of the keyboard or of the mouse is another from now
/// on, and the devices that this changes something for are enumerated anew.
fn grant(bus: &mut Bus<'_>, words: [u64; 4]) -> Option<()> {
    let path = |word: u64| {
        let word = u32::try_from(word).ok()?;
        let path = PortPath::from_word(word);
        (word == 0 || path.is_some()).then_some((word, path))
    };
    let ((new, named), (old, _)) = (path(words[1])?, path(words[2])?);
    match words[0] {
        0 => bus.name_keyboard(named),
        1 => bus.name_mouse(named),
        _ => return None,
    }
    if old != 0 && old != new {
        bus.look_again_at(old);
    }
    if new != 0 {
        bus.look_again_at(new);
    }
    Some(())
}

/// The `wanted`-th record of the list: one for each interface of each device,
/// in the order of the ports.
fn record(bus: &Bus<'_>, wanted: u64, sequence: u64) -> Option<Record> {
    let mut devices: [Option<(DeviceId, &DeviceInfo)>; MAX_DEVICES] = [None; MAX_DEVICES];
    for (place, device) in devices.iter_mut().zip(bus.devices()) {
        *place = Some(device);
    }
    // In the order of the ports, a hub before what is behind it: a route has
    // the nearest hub's port lowest.
    let order = |id: DeviceId| (id.port, (0..5).fold(0u32, |key, tier| key << 4 | id.route >> (4 * tier) & 15));
    devices.sort_unstable_by_key(|d| d.map_or((u8::MAX, 0), |(id, _)| order(id)));
    let mut left = usize::try_from(wanted).ok()?;
    for (id, info) in devices.into_iter().flatten() {
        let interfaces = info.bindings.map_or(0, |b| b.iter().count());
        if left >= interfaces.max(1) {
            left -= interfaces.max(1);
            continue;
        }
        let descriptor = info.descriptor;
        let mut record = Record {
            port: id.port,
            route: id.route,
            generation: id.generation,
            speed: match info.speed {
                Speed::Low => 1,
                Speed::Full => 2,
                Speed::High => 3,
                Speed::Super => 4,
            },
            vendor: descriptor.vendor,
            product: descriptor.product,
            class: [descriptor.class, descriptor.subclass, descriptor.protocol],
            configuration: info.configuration,
            sequence,
            faults: info.faults,
            connection: bus.connections(u32::from(id.port) | id.route << 8),
            verdict: verdict::NONE,
            interface: 0,
        };
        if let Some((interface, outcome)) = info.bindings.and_then(|b| b.iter().nth(left)) {
            record.interface = interface;
            record.verdict = match outcome {
                Outcome::Bound(grant) => match grant.kind() {
                    Kind::Storage => verdict::STORAGE,
                    Kind::Keyboard => verdict::KEYBOARD,
                    Kind::Mouse => verdict::MOUSE,
                    Kind::Ecm => verdict::ECM,
                    Kind::Ncm => verdict::NCM,
                    Kind::Hub => verdict::HUB,
                },
                Outcome::PartOf(_) => verdict::PART,
                Outcome::Listed(Why::NotServed) => verdict::NOT_SERVED,
                Outcome::Listed(Why::PortNotNamed) => match info.bindings.and_then(|b| b.unnamed(interface)) {
                    Some(Kind::Keyboard) => verdict::UNNAMED_KEYBOARD,
                    Some(Kind::Mouse) => verdict::UNNAMED_MOUSE,
                    Some(Kind::Ecm) => verdict::UNNAMED_ECM,
                    Some(Kind::Ncm) => verdict::UNNAMED_NCM,
                    _ => verdict::PORT_NOT_NAMED,
                },
                Outcome::Listed(Why::Second) => verdict::SECOND,
                Outcome::Listed(Why::AdaptersPort) => verdict::ADAPTERS_PORT,
            };
        }
        return Some(record);
    }
    None
}

const _: () = assert!(user::mapping::apart(&[
    &[BAR_AT, SHARED_AT, SCRATCH_AT],
    sessions::SPOTS,
    user::netserve::SPOTS,
]));
