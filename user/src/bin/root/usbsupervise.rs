//! USB's supervision (`docs/design-usb.md` 6.4 and 6.5, stage U6): the root
//! task starts `xhci`, starts `usbdisk` on a stick on the named port, and
//! starts either again when it ends or stops answering, with the back-off and
//! the limit of `nacre_supervise`.
//!
//! * **`xhci`** ends: it is reaped first (its budget, and with it its DMA
//!   space, so that bus mastering is off), then `usbdisk`, which is not counted
//!   against its own limit. The next instance halts and resets the controller
//!   before it attaches a space of its own. A controller that does not halt is
//!   not given to another.
//! * **`usbdisk`** ends while its stick is listed: the session is unbound, the
//!   next one's bind is told to wait and resets the device. After the limit the
//!   port is turned off, until the stick is taken out and put back. A stick
//!   that its driver says it cannot serve is left alone.
//! * **A hang.** `xhci` is asked how it is every few seconds (it looks at the
//!   controller's status then: one that stopped sends nothing), and `usbdisk`
//!   says at least once a second that it is alive.
//!
//! Every stick gets an endpoint of its own, and only its driver can receive on
//! it, so a client of one that is gone is told at once.

use abi::dma::quality::ATTACHED;
use nacre_supervise::{Action, Spec, Supervisor};
use user::link::usb::{
    verdict, Record, BAR, BELL, BIT_CALL, BIT_CHANGED, BIT_DISK, BIT_ENDED, BIT_STUCK, CHANGED, FUNCTION, GIVE_UP,
    KEYBOARD_PORT_SHIFT, PORT_OFF, SERVICE, STATS,
};
use user::rights::{CONTROL, GRANT, READ, RECEIVE, SEND, SIGNAL, WAIT, WRITE};
use user::spawn::DEEP_STACK_PAGES;
use user::{
    allocate, clock, create_endpoint, create_notification, delete, derive, destroy, domain_end, domain_info,
    domain_notify, map, println, wait_until, BUDGET, NEVER,
};

use super::disk::{self, Running, Starting};
use super::kbd::KeyboardPort;
use super::test::{Test, Where};
use super::{has, Boot, List, Lists, Xhci, FIRST_NS, QUIET_NS, XHCI_PAGES};
use super::super::{give, start_on_kept};

/// `xhci` is asked how it is this often, and `usbdisk`'s signs of life are
/// looked for.
const BEAT_NS: u64 = 3_000_000_000;
/// Looks in a row without a sign of life after which `usbdisk` is hung.
const MISSED: u32 = 2;
/// The first wait when a bind is told to try later, and the longest.
const AGAIN_NS: u64 = 100_000_000;
const AGAIN_MOST_NS: u64 = 5_000_000_000;
/// While a driver starts, its report is looked for this often.
const STARTING_NS: u64 = 10_000_000;
/// How long a driver that ended is given for the list to say that its stick
/// left, which is no failure of the driver's.
const LEFT_NS: u64 = 500_000_000;
/// The clients' buffer for the check of a stick that is served again.
const CHECK_AT: usize = 0x4000_d700_0000;
/// The bit of an instance's notification that `usbkbd`'s end sets, beside the
/// bits of `link::usb`.
const BIT_KEYBOARD: u64 = 16;

pub(super) fn policy() -> Result<Supervisor<1>, &'static str> {
    Supervisor::new([Spec { max_instance: 0xfffe, depends_on: 0 }]).ok_or("no policy")
}

fn ended(domain: u64) -> bool {
    domain_info(domain).map_or(true, |i| i.state == abi::domain::state::ENDED)
}

fn cannot_be_served() {
    println!(
        "root: usb: port {}: this stick cannot be served (an empty drive, or a disk that cannot be read); it is left \
         alone until it is taken out and put back",
        disk::DISK_PORT
    );
}

/// After a driver could not serve: the stick that is still on the port, which
/// is left alone and said so. One that was taken out is given the time the list
/// takes to say it.
fn left_on_the_port(listed: &mut List, xhci: &Xhci, changed: u64) -> Result<Option<u32>, &'static str> {
    // What it says beside a change is looked at again by the caller's wait.
    let said = wait_until(changed, 0, clock().saturating_add(LEFT_NS)).unwrap_or(0);
    if said & BIT_STUCK != 0 {
        return Ok(None);
    }
    listed.refresh(xhci)?;
    let stick = listed.lists.printed[..listed.count]
        .iter()
        .map(|&w| Record::from_words(w))
        .find(|r| r.port == disk::DISK_PORT && r.verdict == verdict::STORAGE);
    if stick.is_some() {
        cannot_be_served();
    }
    Ok(stick.map(|r| r.generation))
}

/// One running `xhci`, and what the root task made for it.
struct Instance {
    xhci: Xhci,
    domain: u64,
    budget: u64,
    changed: u64,
}

/// Why an instance is to be ended.
enum Why {
    Ended,
    Silent,
    Stuck,
}

/// The driver of the stick.
enum Disk {
    None,
    Starting(Starting),
    Running(Running),
}

/// What outlives every instance.
struct Held<'a> {
    boot: &'a Boot,
    function: u64,
    memory: u64,
    pages: usize,
    alive: u64,
    xhci_policy: Supervisor<1>,
    disk_policy: Supervisor<1>,
    /// Ports that are off, to be turned off again in a new instance.
    off: u64,
    badge: u64,
    /// The first stick has been tested.
    tested: bool,
    test: Option<Test>,
    /// When a failure was noticed that is not yet made good.
    failed_at: Option<u64>,
    /// DMA faults the kernel has counted for the function so far.
    faults: u64,
    check: Option<u64>,
    /// The named keyboard's port (stage U9).
    keyboard: Option<KeyboardPort>,
    /// There is a console, so a keyboard that types nothing is said.
    typing: bool,
}

pub(super) fn run(
    boot: &Boot,
    function: u64,
    memory: u64,
    pages: usize,
    lists: &mut Lists,
    keyboard: Option<KeyboardPort>,
    typing: bool,
) -> Result<(), &'static str> {
    let mut held = Held {
        boot,
        function,
        memory,
        pages,
        alive: create_notification(BUDGET).map_err(|_| "no notification")?,
        xhci_policy: policy()?,
        disk_policy: policy()?,
        off: 0,
        badge: 0x5544_0000,
        tested: false,
        test: Test::from_options(boot)?,
        failed_at: None,
        faults: 0,
        check: None,
        keyboard,
        typing,
    };
    loop {
        let flags = held.test.as_mut().map_or(0, Test::xhci_flags);
        let why = match held.start(flags) {
            Ok(instance) => {
                let mut disk = Disk::None;
                let why = held.follow(&instance, lists, &mut disk);
                let clean = held.reap(instance, disk, matches!(why, Ok(Why::Ended)))?;
                let why = why?;
                if matches!(why, Why::Stuck) || !clean {
                    println!("root: usb: the controller did not stop; USB is off until the next boot");
                    break;
                }
                why
            }
            Err(what) => {
                println!("root: usb: xhci did not start: {what}");
                Why::Ended
            }
        };
        held.failed_at.get_or_insert(clock());
        let kind = match why {
            Why::Silent => "stopped answering",
            _ => "ended",
        };
        let plan = held.xhci_policy.died(0, clock());
        let Action::Restart { not_before_ns, .. } = plan[0] else {
            println!("root: usb: the controller's driver {kind} too often; USB is off until the next boot");
            break;
        };
        println!("root: usb: xhci {kind}; starting it again");
        disk::sleep(not_before_ns.saturating_sub(clock()));
        held.xhci_policy.started(0);
    }
    if let Some(test) = &mut held.test {
        test.given_up()?;
    }
    Ok(())
}

impl Held<'_> {
    fn start(&mut self, flags: u64) -> Result<Instance, &'static str> {
        let endpoint = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
        let bell = create_notification(BUDGET).map_err(|_| "no notification")?;
        let changed = create_notification(BUDGET).map_err(|_| "no notification")?;
        let tell = derive(changed, SIGNAL, BIT_CHANGED).map_err(|_| "no signal")?;
        let stuck = derive(changed, SIGNAL, BIT_STUCK).map_err(|_| "no signal")?;
        let doorbell = derive(bell, SIGNAL, BIT_CALL).map_err(|_| "no doorbell")?;
        // The root task keeps a capability to call, none to receive: a call to
        // a driver that has ended is answered at once.
        let service = derive(endpoint, SEND | GRANT, 0).map_err(|_| "no capability to call xhci")?;
        let gives = [
            give(self.function, FUNCTION, CONTROL, 0),
            give(self.memory, BAR, READ | WRITE, 0),
            give(endpoint, SERVICE, RECEIVE, 0),
            give(bell, BELL, SIGNAL | WAIT, 0),
            give(tell, CHANGED, SIGNAL, 0),
            give(stuck, GIVE_UP, SIGNAL, 0),
        ];
        let port = self.keyboard.as_ref().map_or(0, KeyboardPort::port);
        let argument = self.pages as u64 | flags | u64::from(port) << KEYBOARD_PORT_SHIFT;
        let started =
            start_on_kept(self.boot, "xhci", argument, &gives, XHCI_PAGES, DEEP_STACK_PAGES, &mut |_| {});
        for slot in [endpoint, tell, stuck] {
            delete(slot).map_err(|_| "could not delete")?;
        }
        let (domain, budget) = started.ok_or("xhci did not start")?;
        let xhci = Xhci { service, doorbell, bell, alive: self.alive };
        domain_notify(domain, changed, BIT_ENDED).map_err(|_| "could not ask to be told of xhci's end")?;
        Ok(Instance { xhci, domain, budget, changed })
    }

    /// Ends an instance and its stick's driver. `false`: the controller is not
    /// to be given to another.
    fn reap(&mut self, instance: Instance, disk: Disk, by_itself: bool) -> Result<bool, &'static str> {
        let Instance { xhci, domain, budget, changed } = instance;
        let _ = domain_end(domain);
        let give_up = clock().saturating_add(10_000_000_000);
        while !ended(domain) && clock() < give_up {
            disk::sleep(1_000_000);
        }
        // The DMA space goes with the budget: bus mastering is off and nothing
        // is mapped before anything is used again.
        destroy(budget).map_err(|_| "could not destroy xhci's budget")?;
        let (mark, faults, windows) = user::dma_info(self.function).map_err(|_| "the function cannot be looked at")?;
        let clean = mark & ATTACHED == 0 && windows == 0;
        println!(
            "root: usb: xhci reaped: the function is {}, {windows} windows, {faults} DMA faults on it",
            if mark & ATTACHED != 0 { "STILL ATTACHED" } else { "detached" }
        );
        if let Some(keyboard) = &mut self.keyboard {
            keyboard.reap()?;
        }
        let running = match disk {
            Disk::None => None,
            Disk::Starting(starting) => Some(starting.abandon()?),
            Disk::Running(running) => Some(running),
        };
        if let Some(running) = running {
            disk::reap(running)?;
            // The controller gave up with faults under a class driver: that may
            // be the driver's doing, so it counts against its limit too and in
            // the end only its port is off.
            if by_itself && faults > self.faults {
                self.disk_failed(None)?;
            }
        }
        self.faults = faults;
        for slot in [domain, budget, xhci.service, xhci.doorbell, xhci.bell, changed] {
            delete(slot).map_err(|_| "could not delete")?;
        }
        Ok(clean)
    }

    /// Counts a failure of the stick's driver: when to start the next one. At
    /// the limit the port is turned off.
    fn disk_failed(&mut self, xhci: Option<&Xhci>) -> Result<u64, &'static str> {
        self.failed_at.get_or_insert(clock());
        if let Action::Restart { not_before_ns, .. } = self.disk_policy.died(0, clock())[0] {
            return Ok(not_before_ns);
        }
        println!(
            "root: usb: port {}: turned off: the stick's driver failed too often; take the stick out, wait a few \
             seconds and put it back to try again",
            disk::DISK_PORT
        );
        self.off |= 1 << (disk::DISK_PORT - 1);
        if let Some(xhci) = xhci {
            xhci.call(PORT_OFF, u64::from(disk::DISK_PORT))?;
        }
        self.disk_policy = policy()?;
        self.failed_at = None;
        if let Some(test) = &mut self.test {
            test.port_off();
        }
        Ok(clock())
    }

    /// Follows one instance until it is to be ended. An `Err` is a test that
    /// failed, or a system call.
    fn follow(&mut self, instance: &Instance, lists: &mut Lists, disk: &mut Disk) -> Result<Why, &'static str> {
        match self.serve(instance, lists, disk) {
            Err("xhci does not answer") => Ok(if ended(instance.domain) { Why::Ended } else { Why::Silent }),
            other => other,
        }
    }

    fn serve(&mut self, instance: &Instance, lists: &mut Lists, disk: &mut Disk) -> Result<Why, &'static str> {
        let xhci = &instance.xhci;
        for port in 1..=64u8 {
            if self.off & 1 << (port - 1) != 0 {
                xhci.call(PORT_OFF, u64::from(port))?;
            }
        }
        let disks = !self.boot.image("usbdisk").is_empty();
        let mut listed = List { lists, count: 0, since: clock(), lines: 0, off: self.off, typing: self.typing, disks };
        // When the list is next read without a signal.
        let mut quiet_at = clock().saturating_add(FIRST_NS);
        // Whether the last reading was of one list; and, while the idleness of
        // `xhci` is measured, what it said when the measurement began.
        let mut whole = false;
        let mut before: Option<([u64; 4], u64)> = None;
        let mut beat_at = clock().saturating_add(BEAT_NS);
        let mut missed = 0;
        let mut answered = false;
        // When a bind may be tried, the wait after the next "later", and when
        // the stick was first seen.
        let mut bind_at = 0;
        let mut again = AGAIN_NS;
        let mut seen: Option<(u32, u64)> = None;
        // A stick whose driver said that it cannot serve it: left alone until
        // it is listed anew.
        let mut refused = None;
        loop {
            let stick = listed.lists.printed[..listed.count]
                .iter()
                .map(|&w| Record::from_words(w))
                .find(|r| r.port == disk::DISK_PORT && r.verdict == verdict::STORAGE)
                .filter(|r| disks && refused != Some(r.generation));
            let mut deadline = quiet_at.min(beat_at);
            match disk {
                Disk::None if stick.is_some() => deadline = deadline.min(bind_at),
                Disk::Starting(_) => deadline = deadline.min(clock().saturating_add(STARTING_NS)),
                _ => {}
            }
            if let Some(test) = &self.test {
                deadline = deadline.min(test.deadline());
            }
            if let Some(keyboard) = &self.keyboard {
                deadline = deadline.min(keyboard.deadline(&listed.lists.printed[..listed.count]));
            }
            let bits = match wait_until(instance.changed, 0, deadline) {
                Ok(bits) => bits,
                Err(user::Error::TimedOut) => 0,
                Err(_) => return Err("could not wait for the list"),
            };
            if bits & BIT_STUCK != 0 {
                return Ok(Why::Stuck);
            }
            if bits & BIT_ENDED != 0 || ended(instance.domain) {
                // It may have said that the controller did not halt just before.
                let last = wait_until(instance.changed, 0, clock()).unwrap_or(0);
                return Ok(if last & BIT_STUCK != 0 { Why::Stuck } else { Why::Ended });
            }
            let mut changed = bits & BIT_CHANGED != 0;
            // The driver ended: because its stick left, or for itself?
            let over = match disk {
                Disk::Running(running) => ended(running.domain),
                _ => false,
            } || self.keyboard.as_ref().is_some_and(KeyboardPort::ended);
            if over && !changed {
                let waited = wait_until(instance.changed, 0, clock().saturating_add(LEFT_NS)).unwrap_or(0);
                if waited & (BIT_ENDED | BIT_STUCK) != 0 {
                    return Ok(if waited & BIT_STUCK != 0 { Why::Stuck } else { Why::Ended });
                }
                changed = waited & BIT_CHANGED != 0;
            }
            let quiet = clock() >= quiet_at;
            if changed || over || (quiet && !whole) {
                before = None;
                whole = listed.refresh(xhci)?;
                quiet_at = clock().saturating_add(QUIET_NS);
                if !answered {
                    answered = true;
                    self.xhci_policy.ready(0, clock());
                }
                if whole {
                    self.off = listed.off;
                    let records = &listed.lists.printed[..listed.count];
                    let generation = match disk {
                        Disk::Running(running) => Some(running.generation),
                        _ => None,
                    };
                    if let Some(generation) = generation
                        && !has(records, generation)
                    {
                        if let Disk::Running(running) = core::mem::replace(disk, Disk::None) {
                            disk::left(xhci, running)?;
                        }
                        // Taken out: the next stick starts with a clean record.
                        self.disk_policy = policy()?;
                        self.failed_at = None;
                        again = AGAIN_NS;
                        bind_at = 0;
                    } else if matches!(disk, Disk::Running(r) if ended(r.domain))
                        && let Disk::Running(running) = core::mem::replace(disk, Disk::None)
                    {
                        println!("root: usb: port {}: the stick's driver ended", disk::DISK_PORT);
                        disk::end(xhci, running)?;
                        bind_at = self.disk_failed(Some(xhci))?;
                    }
                    if let Some(keyboard) = &mut self.keyboard
                        && keyboard.listed(xhci, records)?
                    {
                        self.off |= 1 << (keyboard.port() - 1);
                    }
                }
                continue;
            }
            if quiet {
                // Nothing changed for a while: how idle is `xhci`?
                match before.take() {
                    None => {
                        before = Some((xhci.call(STATS, 0)?.words, clock()));
                        quiet_at = clock().saturating_add(QUIET_NS);
                    }
                    Some((then, from)) => {
                        let [wakes, busy, faults, left_out] = xhci.call(STATS, 0)?.words;
                        println!(
                            "root: usb: {} devices; xhci idle: woke {} times, {} us awake in {} ms; {faults} DMA \
                             faults, {left_out} lines left out",
                            listed.devices(),
                            wakes.wrapping_sub(then[0]),
                            busy.wrapping_sub(then[1]) / 1000,
                            (clock() - from) / 1_000_000
                        );
                        quiet_at = NEVER;
                    }
                }
            }
            if clock() >= beat_at {
                beat_at = clock().saturating_add(BEAT_NS);
                // Not while its idleness is measured.
                if before.is_none() {
                    xhci.call(STATS, 0)?;
                }
                let spoke = wait_until(self.alive, 0, clock()).is_ok_and(|bits| bits != 0);
                missed = match disk {
                    Disk::Running(_) if !spoke => missed + 1,
                    _ => 0,
                };
                if missed >= MISSED
                    && let Disk::Running(running) = disk
                {
                    println!("root: usb: port {}: the stick's driver stopped answering", disk::DISK_PORT);
                    self.failed_at.get_or_insert(clock());
                    let _ = domain_end(running.domain);
                    missed = 0;
                }
            }
            if let Some(stick) = stick
                && matches!(disk, Disk::None)
                && clock() >= bind_at
            {
                if seen.is_none_or(|(generation, _)| generation != stick.generation) {
                    seen = Some((stick.generation, clock()));
                }
                if self.test.is_none() && !self.tested {
                    match disk::test(self.boot, xhci)? {
                        Some(running) => {
                            self.tested = true;
                            domain_notify(running.domain, instance.changed, BIT_DISK)
                                .map_err(|_| "could not ask to be told of usbdisk's end")?;
                            *disk = Disk::Running(running);
                        }
                        // The test binds more than once, and a stick that is
                        // bound again is reset and listed anew: the one that is
                        // there now is the one that could not be served.
                        None => refused = left_on_the_port(&mut listed, xhci, instance.changed)?,
                    }
                    self.badge += 0x1000;
                    // What the test did was not watched.
                    let _ = wait_until(self.alive, 0, clock());
                    beat_at = clock().saturating_add(BEAT_NS);
                } else {
                    self.badge += 1;
                    let flags = self.test.as_mut().map_or(0, Test::disk_flags);
                    self.disk_policy.started(0);
                    match disk::begin(self.boot, xhci, &stick, self.badge, flags, false)? {
                        disk::Begun::Starting(starting) => {
                            domain_notify(starting.running.domain, instance.changed, BIT_DISK)
                                .map_err(|_| "could not ask to be told of usbdisk's end")?;
                            *disk = Disk::Starting(starting);
                        }
                        disk::Begun::Again => {
                            bind_at = clock().saturating_add(again);
                            again = (again * 2).min(AGAIN_MOST_NS);
                        }
                        disk::Begun::Gone => bind_at = clock().saturating_add(AGAIN_NS),
                    }
                }
            }
            if matches!(disk, Disk::Starting(_))
                && let Disk::Starting(starting) = core::mem::replace(disk, Disk::None)
            {
                match starting.poll()? {
                    disk::Polled::Pending(starting) => *disk = Disk::Starting(starting),
                    disk::Polled::Ready(running) => {
                        again = AGAIN_NS;
                        missed = 0;
                        let _ = wait_until(self.alive, 0, clock());
                        beat_at = clock().saturating_add(BEAT_NS);
                        self.disk_policy.ready(0, clock());
                        self.served(&running, seen.map_or(clock(), |(_, at)| at))?;
                        *disk = Disk::Running(running);
                    }
                    disk::Polled::Again(running) => {
                        disk::end(xhci, running)?;
                        bind_at = clock().saturating_add(again);
                        again = (again * 2).min(AGAIN_MOST_NS);
                    }
                    disk::Polled::Refused(running) => {
                        disk::end(xhci, running)?;
                        // Because its stick left?
                        refused = left_on_the_port(&mut listed, xhci, instance.changed)?;
                        self.failed_at = None;
                        quiet_at = clock();
                        whole = false;
                    }
                    disk::Polled::Died(running) => {
                        println!("root: usb: port {}: the stick's driver ended as it started", disk::DISK_PORT);
                        disk::end(xhci, running)?;
                        // Because its stick left?
                        listed.refresh(xhci)?;
                        let records = &listed.lists.printed[..listed.count];
                        if records.iter().any(|&w| Record::from_words(w).port == disk::DISK_PORT) {
                            bind_at = self.disk_failed(Some(xhci))?;
                        }
                        quiet_at = clock();
                        whole = false;
                    }
                }
            }
            if let Some(keyboard) = &mut self.keyboard {
                let records = &listed.lists.printed[..listed.count];
                if keyboard.tick(self.boot, xhci, records, instance.changed, BIT_KEYBOARD)? {
                    self.off |= 1 << (keyboard.port() - 1);
                }
            }
            if let Some(test) = &mut self.test {
                let disk = match disk {
                    Disk::None => None,
                    Disk::Starting(starting) => Some(starting.running.domain),
                    Disk::Running(running) => Some(running.domain),
                };
                test.tick(&Where { xhci, xhci_domain: instance.domain, disk, memory: self.memory })?;
            }
        }
    }

    /// A stick is served: says so, and uses it.
    fn served(&mut self, running: &Running, seen: u64) -> Result<(), &'static str> {
        println!(
            "root: usb: port {}: the stick is served, {} blocks, {} ms after it was listed",
            disk::DISK_PORT,
            running.blocks,
            (clock() - seen) / 1_000_000
        );
        if let Some(at) = self.failed_at.take() {
            println!("root: usb: working again {} ms after the failure was noticed", (clock() - at) / 1_000_000);
        }
        if let Some(test) = &mut self.test {
            return test.ready(running);
        }
        // A stick that was put back, or whose driver was started again: read
        // here and there, against the script's pattern or zeros.
        let buffer = match self.check {
            Some(buffer) => buffer,
            None => {
                let buffer = allocate(disk::CLIENT_PAGES).map_err(|_| "no buffer")?;
                map(buffer, CHECK_AT).map_err(|_| "the buffer could not be mapped")?;
                *self.check.insert(buffer)
            }
        };
        disk::check(running, buffer, CHECK_AT)
    }
}
