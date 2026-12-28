//! USB's restart tests (`docs/design-usb.md` U6), in the kernel
//! `usb-restart-test` only: the boot options name one (`usb-test=`), with the
//! seed (`kill-seed=`) and the number of kills (`service-kills=`). A client
//! thread of the root task reads the stick's disk the whole time, through a
//! capability to whichever driver serves it now; [`Test::tick`] does the harm.
//! Without the word nothing here runs.

use user::mapping::Spot;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst};

use nacre_blk::answer;
use nacre_supervise::kills;
use nacre_supervise::usbtest::{self, Moment, Target};
use user::link::usb::disk::HANG_LATER;
use user::link::usb::{FAULT, HANG, PORT_OFF, PRETEND_REFUSE, PRETEND_STUCK};
use user::rights::{GRANT, SEND};
use user::{
    allocate, call, clock, delete, derive, domain_end, map, println, signal, thread_create, thread_start, Message, BUDGET, NEVER,
};

use super::disk::{self, Running};
use super::{Boot, Xhci};

/// The client's buffer, and the controller's registers for
/// [`usbtest::Test::Halt`].
const BUFFER_AT: Spot = Spot::new(0xd900_0000, 16 << 20);
const BAR_AT: Spot = Spot::new(0xda00_0000, 16 << 20);
const PAGES: usize = 16;
/// How long the reads under way are given to end, before the controller is
/// halted with nothing to do.
const IDLE_NS: u64 = 100_000_000;
/// How long `xhci` is given to take a call.
const TAKEN_NS: u64 = 500_000_000;
/// How long a new `xhci` is watched not to serve the port that is off.
const OFF_NS: u64 = 2_000_000_000;
/// A port with nothing on it, turned off in [`usbtest::Test::Halt`], and how
/// long the root task is given to hear of it.
const EMPTY_PORT: u64 = 8;
const HEARD_NS: u64 = 500_000_000;
/// How often [`Test::tick`] looks.
const TICK_NS: u64 = 2_000_000;
/// Reads of the last driver after which a test is done.
const DONE_READS: u64 = 20;
/// How long the client may take to be told that its driver is gone.
const TOLD_NS: u64 = 5_000_000_000;

/// The client's capability, and the number of the driver it names. `DOWN` is
/// the number of the last one it was told is gone.
static CAPABILITY: AtomicU64 = AtomicU64::new(0);
static EPOCH: AtomicU32 = AtomicU32::new(0);
static DOWN: AtomicU32 = AtomicU32::new(0);
static DOWN_AT: AtomicU64 = AtomicU64::new(0);
/// Reads answered, and when the first of the driver `FIRST` was.
static GOOD: AtomicU64 = AtomicU64::new(0);
static FIRST: AtomicU32 = AtomicU32::new(0);
static FIRST_AT: AtomicU64 = AtomicU64::new(0);
static WRONG: AtomicU32 = AtomicU32::new(0);
/// The client reads nothing: the controller is to be idle.
static PAUSE: AtomicBool = AtomicBool::new(false);
static BUFFER: AtomicU64 = AtomicU64::new(0);

/// The client's stack: in the image, so that it takes no slot.
#[repr(C, align(16))]
struct Stack([u8; 0x10000]);
static mut STACK: Stack = Stack([0; 0x10000]);

/// Reads the disk, driver after driver. Only `GONE` ends its use of one.
extern "C" fn client(_: usize) -> ! {
    let buffer = BUFFER.load(SeqCst);
    let mut seen = 0;
    loop {
        let epoch = EPOCH.load(SeqCst);
        if epoch == seen {
            disk::sleep(500_000);
            continue;
        }
        let to = CAPABILITY.load(SeqCst);
        let gone = |label: u32| label == u32::MAX || label & 0xffff == answer::GONE;
        let mut opened = false;
        let mut round = 0u64;
        loop {
            if PAUSE.load(SeqCst) {
                disk::sleep(1_000_000);
                continue;
            }
            let label = if opened {
                let block = (round % 64) * 8;
                let label = disk::how(to, [block, 8, 0, 0]);
                if label == answer::OK {
                    if !disk::holds(BUFFER_AT.here(), block, 4096, 512) && !zero() {
                        WRONG.store(1, SeqCst);
                    }
                    // The time first: a reader of `GOOD` finds it.
                    if FIRST.load(SeqCst) != epoch {
                        FIRST_AT.store(clock(), SeqCst);
                        FIRST.store(epoch, SeqCst);
                    }
                    GOOD.fetch_add(1, SeqCst);
                    round += 1;
                }
                label
            } else {
                let label = disk::open(to, PAGES as u64, buffer);
                opened = label == answer::OK;
                label
            };
            if gone(label) {
                break;
            }
            if label != answer::OK {
                disk::sleep(1_000_000);
            }
        }
        seen = epoch;
        DOWN_AT.store(clock(), SeqCst);
        DOWN.store(epoch, SeqCst);
    }
}

fn zero() -> bool {
    // SAFETY: the first 4096 bytes of the client's own mapped buffer.
    (0..1024).all(|i| unsafe { ((BUFFER_AT.here() + 4 * i) as *const u32).read_volatile() } == 0)
}

/// What the supervisor shows the test.
pub(super) struct Where<'a> {
    pub xhci: &'a Xhci,
    pub xhci_domain: u64,
    /// The driver that is starting or serving.
    pub disk: Option<u64>,
    /// The controller's BAR.
    pub memory: u64,
}

pub(super) struct Test {
    kind: usbtest::Test,
    seed: u64,
    kills: u32,
    /// Kills or steps made.
    n: u32,
    /// [`GOOD`] when the driver that serves began to.
    base: u64,
    /// When the last harm was done, until it is made good.
    harmed: Option<u64>,
    last: u64,
    /// The client's copy of the serving driver's capability.
    copy: Option<u64>,
    stuck: bool,
    port_off: bool,
    /// The second session has been made.
    two: bool,
    /// Instances of `xhci` started, and, in [`usbtest::Test::Off`], when the
    /// one after the port went off was first seen; `u64::MAX`: its port was
    /// seen to be off still.
    instances: u32,
    again: u64,
    done: bool,
}

impl Test {
    pub(super) fn from_options(boot: &Boot) -> Result<Option<Test>, &'static str> {
        let text = boot.image("options");
        let Some(kind) = usbtest::parse(text)? else {
            return Ok(None);
        };
        let options = kills::parse_options(text)?.ok_or("usb-test needs a kill-seed")?;
        let buffer = allocate(PAGES).map_err(|_| "no buffer")?;
        map(buffer, BUFFER_AT.at()).map_err(|_| "the buffer could not be mapped")?;
        BUFFER.store(buffer, SeqCst);
        let thread = thread_create(BUDGET).map_err(|_| "no thread")?;
        let top = (&raw mut STACK) as usize + size_of::<Stack>();
        thread_start(thread, client, top, 0).map_err(|_| "the thread did not start")?;
        // The thread runs on; the root task's slots are few.
        delete(thread).map_err(|_| "could not delete")?;
        println!("root: usb: test: {kind:?}, seed {}, {} kills", options.seed, options.kills);
        Ok(Some(Test {
            kind,
            seed: options.seed,
            kills: options.kills,
            n: 0,
            base: 0,
            harmed: None,
            last: 0,
            copy: None,
            stuck: false,
            port_off: false,
            two: false,
            instances: 0,
            again: 0,
            done: false,
        }))
    }

    /// What the next `xhci` is started with.
    pub(super) fn xhci_flags(&mut self) -> u64 {
        self.instances += 1;
        match self.kind {
            usbtest::Test::Slot => PRETEND_REFUSE,
            _ if self.stuck => PRETEND_STUCK,
            _ => 0,
        }
    }

    /// What the next `usbdisk` is started with.
    pub(super) fn disk_flags(&mut self) -> u64 {
        if self.kind == usbtest::Test::Hang && self.n == 1 {
            // `xhci`'s, measured here: this start makes a new one of its own.
            if let Some(harmed) = self.harmed
                && DOWN_AT.load(SeqCst) > harmed
            {
                println!(
                    "root: usb: test: harm 1: the client was told after {} ms; a new usbdisk starts after {} ms",
                    (DOWN_AT.load(SeqCst) - harmed) / 1_000_000,
                    (clock() - harmed) / 1_000_000
                );
            }
            self.n = 2;
            self.last = clock();
            self.harmed = Some(self.last);
            println!("root: usb: test: this usbdisk will hang");
            return HANG_LATER;
        }
        0
    }

    pub(super) fn port_off(&mut self) {
        self.port_off = true;
        println!("root: usb: test: the port is off; the stick is to be taken out and put back");
    }

    /// A driver serves: the client reads from it.
    pub(super) fn ready(&mut self, running: &Running) -> Result<(), &'static str> {
        PAUSE.store(false, SeqCst);
        self.client_told()?;
        if let Some(copy) = self.copy.take() {
            delete(copy).map_err(|_| "could not delete")?;
        }
        let copy = derive(running.client, SEND | GRANT, 0).map_err(|_| "no capability for the client")?;
        self.copy = Some(copy);
        self.base = GOOD.load(SeqCst);
        CAPABILITY.store(copy, SeqCst);
        EPOCH.fetch_add(1, SeqCst);
        Ok(())
    }

    /// Waits until the client has been told that the driver it used is gone.
    fn client_told(&self) -> Result<(), &'static str> {
        let give_up = clock().saturating_add(TOLD_NS);
        while DOWN.load(SeqCst) != EPOCH.load(SeqCst) {
            if clock() >= give_up {
                println!("root: usb: test: WRONG, the client of a driver that is gone was not told");
                return Err("a client was not told");
            }
            disk::sleep(1_000_000);
        }
        Ok(())
    }

    pub(super) fn deadline(&self) -> u64 {
        if self.done { NEVER } else { clock().saturating_add(TICK_NS) }
    }

    pub(super) fn tick(&mut self, at: &Where) -> Result<(), &'static str> {
        if WRONG.load(SeqCst) != 0 {
            println!("root: usb: test: WRONG, a read gave wrong data");
            return Err("wrong data");
        }
        if self.done {
            return Ok(());
        }
        let epoch = EPOCH.load(SeqCst);
        let serving = epoch != DOWN.load(SeqCst);
        let reads = if serving { GOOD.load(SeqCst) - self.base } else { 0 };
        // A hung `usbdisk` does so some reads after it is served: what makes
        // that good is the driver after it.
        let early = self.kind == usbtest::Test::Hang && self.n == 2 && epoch < 3;
        if serving
            && !early
            && FIRST.load(SeqCst) == epoch
            && let Some(harmed) = self.harmed
            && FIRST_AT.load(SeqCst) > harmed
        {
            self.harmed = None;
            let again = (FIRST_AT.load(SeqCst) - harmed) / 1_000_000;
            // A harm during a recovery finds the client with no driver to lose.
            match DOWN_AT.load(SeqCst).checked_sub(harmed) {
                Some(told) => println!(
                    "root: usb: test: harm {}: the client was told after {} ms and reads again after {again} ms",
                    self.n,
                    told / 1_000_000
                ),
                None => println!("root: usb: test: harm {}: the client reads again after {again} ms", self.n),
            }
        }
        let recovered = self.harmed.is_none();
        if self.kind == usbtest::Test::Kill && !self.two && reads >= 1 {
            self.two = true;
            two_sessions(at.xhci)?;
        }
        match self.kind {
            usbtest::Test::Kill => {
                if self.n >= self.kills {
                    if recovered && reads >= DONE_READS {
                        self.finish();
                    }
                    return Ok(());
                }
                let target = usbtest::target(self.seed, self.n);
                let domain = match target {
                    Target::Xhci => Some(at.xhci_domain),
                    Target::Disk => at.disk,
                };
                let due = match usbtest::moment(self.seed, self.n) {
                    Moment::Reads(count, delay_us) if reads >= count => {
                        disk::sleep(delay_us * 1000);
                        true
                    }
                    Moment::Reads(..) => false,
                    Moment::After(ns) => clock() >= self.last.saturating_add(ns),
                };
                if due && let Some(domain) = domain {
                    println!(
                        "root: usb: test: kill {} ends {target:?}{}",
                        self.n + 1,
                        if serving { "" } else { " while it recovers" }
                    );
                    self.harm();
                    let _ = domain_end(domain);
                }
            }
            usbtest::Test::Hang => {
                if self.n == 0 && reads >= 5 {
                    println!("root: usb: test: xhci is told to hang");
                    self.harm();
                    let _ = at.xhci.ring();
                    // Never answered: the wait is only for `xhci` to take it.
                    let _ = call(at.xhci.service, &Message::new(HANG, [0; 4]), 0, clock().saturating_add(TAKEN_NS));
                } else if self.n == 2 && recovered && reads >= DONE_READS {
                    self.finish();
                }
            }
            usbtest::Test::Halt => {
                if self.n == 0 && reads >= 5 {
                    println!("root: usb: test: the controller is halted");
                    self.harm();
                    // With nothing asked of it, only a look at its status
                    // finds a controller that stopped.
                    PAUSE.store(true, SeqCst);
                    disk::sleep(IDLE_NS);
                    halt(at.memory)?;
                } else if self.n == 1 && recovered && reads >= 5 {
                    // A port that is off gives the next one a call to be
                    // under way when it says that the controller did not halt.
                    if self.again == 0 {
                        println!("root: usb: test: port {EMPTY_PORT}, which is empty, is turned off");
                        at.xhci.call(PORT_OFF, EMPTY_PORT)?;
                        self.again = clock();
                    } else if clock() >= self.again.saturating_add(HEARD_NS) {
                        println!("root: usb: test: xhci is ended; the next will say that the controller did not halt");
                        self.harm();
                        self.stuck = true;
                        let _ = domain_end(at.xhci_domain);
                    }
                }
            }
            usbtest::Test::Slot => {}
            usbtest::Test::Fault => {
                if self.port_off {
                    // The next one serves nothing on it.
                    if at.disk.is_some() {
                        println!("root: usb: test: WRONG, a port that is off is served");
                        return Err("the port came on");
                    }
                    if self.again == 0 {
                        self.again = clock();
                    } else if clock() >= self.again.saturating_add(OFF_NS) {
                        self.finish();
                    }
                } else if serving && recovered && reads >= 3 {
                    println!("root: usb: test: xhci is told to fault, time {}", self.n + 1);
                    self.harm();
                    let _ = at.xhci.call(FAULT, 0);
                }
            }
            usbtest::Test::Off => {
                if !self.port_off {
                    if reads >= 3
                        && let Some(domain) = at.disk
                    {
                        println!("root: usb: test: usbdisk is ended, time {}", self.n + 1);
                        self.harm();
                        self.base = u64::MAX / 2;
                        let _ = domain_end(domain);
                    }
                } else if self.instances < 2 {
                    println!("root: usb: test: xhci is ended, with the port off");
                    let _ = domain_end(at.xhci_domain);
                    self.instances = 2;
                } else if self.again != u64::MAX {
                    // The new one has been told; a stick that is still in
                    // stays unserved.
                    if at.disk.is_some() {
                        println!("root: usb: test: WRONG, a new xhci serves the port that is off");
                        return Err("the port came on");
                    }
                    if self.again == 0 {
                        self.again = clock();
                    } else if clock() >= self.again.saturating_add(OFF_NS) {
                        self.again = u64::MAX;
                        println!("root: usb: test: a new xhci has the port off");
                    }
                } else if serving && reads >= 5 {
                    self.finish();
                }
            }
        }
        Ok(())
    }

    fn harm(&mut self) {
        self.n += 1;
        self.last = clock();
        self.harmed = Some(self.last);
    }

    fn finish(&mut self) {
        self.done = true;
        println!("root: usb: test: done, {} reads answered", GOOD.load(SeqCst));
    }

    /// USB was given up: the halted controller's test wants that, and that the
    /// client was told.
    pub(super) fn given_up(&mut self) -> Result<(), &'static str> {
        if self.kind != usbtest::Test::Halt || !self.stuck {
            println!("root: usb: test: WRONG, USB was given up");
            return Err("USB was given up");
        }
        self.client_told()?;
        self.finish();
        Ok(())
    }
}

/// A second session with a transfer under way, beside the driver that serves,
/// which the client goes on reading from; then that one is ended.
fn two_sessions(xhci: &Xhci) -> Result<(), &'static str> {
    let Some(raw) = disk::second_session(xhci, 0x5544_ff00)? else {
        return Ok(());
    };
    let (from, give_up) = (GOOD.load(SeqCst), clock().saturating_add(TOLD_NS));
    while GOOD.load(SeqCst) < from + 5 {
        if clock() >= give_up {
            println!("root: usb: test: WRONG, no reads beside a second session");
            return Err("no reads beside a second session");
        }
        disk::sleep(1_000_000);
    }
    disk::end_in_transfer(xhci, raw)
}

/// Stops the controller behind `xhci`'s back: `USBCMD`'s run bit, cleared.
fn halt(memory: u64) -> Result<(), &'static str> {
    map(memory, BAR_AT.at()).map_err(|_| "the registers could not be mapped")?;
    // SAFETY: the capability registers begin the BAR, mapped above; their first
    // byte is the offset of the operational registers, whose first word is
    // `USBCMD`. Both are read and written whole, as registers are.
    unsafe {
        let offset = usize::from((BAR_AT.here() as *const u32).read_volatile() as u8);
        let command = (BAR_AT.here() + offset) as *mut u32;
        command.write_volatile(command.read_volatile() & !1);
    }
    Ok(())
}

const _: () = assert!(user::mapping::apart(&[BUFFER_AT, BAR_AT]));
