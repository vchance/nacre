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
//! * **`usbdisk`** ends, does not start or cannot serve its stick: the session
//!   is unbound, the next one's bind is told to wait and resets the device.
//!   After the limit the port is turned off, until the stick is taken out and
//!   put back. What counts, and against which stick, is
//!   `nacre_supervise::usbstick`'s.
//! * **A hang.** `xhci` is asked how it is every few seconds (it looks at the
//!   controller's status then: one that stopped sends nothing), and `usbdisk`
//!   says at least once a second that it is alive.
//!
//! In the kernel `full` a stick on any port but the keyboard's is served, one
//! at a time, with `usbread` beside its driver (`docs/design-one-kernel.md` 3
//! and `usbreader.rs`); the other kernels drive the named port alone.
//!
//! In `full-save` a `usbread` may ask to make way for `usbput`, which saves one
//! file (`docs/design-stick-write.md`): the pair is ended and started again
//! with the other program, there and back, on the one stick that was asked.
//!
//! Every stick gets an endpoint of its own, and only its driver can receive on
//! it, so a client of one that is gone is told at once.

use crate::spots::CHECK_AT;
use abi::dma::quality::ATTACHED;
use nacre_supervise::usbstick::{Bound, Choice, Device, Faults, Listed, OffPlaces, LostSlots, Next, Signals, Stick, PLACES};
use nacre_supervise::{Action, Spec, Supervisor};
use user::link::usb::{
    verdict, At, Record, BAR, BELL, BIT_CHANGED, BIT_DISK, BIT_ENDED, BIT_STUCK, CHANGED, FUNCTION, GIVE_UP,
    BIT_PEARL, BIT_TEST, BIT_TEST_XHCI, BIT_UNREADABLE, KEYBOARD_PATH_SHIFT, MOUSE_FOLLOWS, NAME_MOUSE, NET_FOLLOWS,
    PORT_OFF, SERVICE, STATS,
};
#[cfg(feature = "stick-save")]
use user::link::usb::BIT_SWITCH;
use user::rights::{CONTROL, GRANT, READ, RECEIVE, SEND, SIGNAL, WAIT, WRITE};
use user::spawn::DEEP_STACK_PAGES;
use user::{
    allocate, clock, create_endpoint, create_notification, delete, derive, destroy, domain_end, domain_info,
    domain_notify, map, println, wait_until, BUDGET, NEVER,
};

use nacre_stick::list::{self, Listed as StickListed};

use super::ask::Asking;
use super::disk::{self, Running, Starting};
use super::saver::{self, Reports};
use super::kbd::{self, KeyboardPort};
use super::netlink::{self, NetLink};
use super::test::{Test, Where};
use super::{has, Boot, List, Lists, Served, Xhci, FIRST_NS, QUIET_NS, XHCI_PAGES};
use super::super::{check_stack, give, start_on_kept};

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
/// The same while it waits for a medium.
const EMPTY_LOOK_NS: u64 = 500_000_000;
/// How long a driver that ended is given for the list to say that its stick
/// left, which is no failure of the driver's.
const LEFT_NS: u64 = 500_000_000;
/// How long a new `xhci` is given to say that it is there, before it is asked
/// anything.
const FIRST_SIGN_NS: u64 = 10_000_000_000;
/// The bit of an instance's notification that `usbkbd`'s end sets, beside the
/// bits of `link::usb`.
const BIT_KEYBOARD: u64 = 16;
/// And that `usbmouse`'s end sets.
const BIT_MOUSE: u64 = 1024;
/// The bits of the signs of life that are not the two drivers'.
const OF_DISKS: u64 = !(kbd::ALIVE_BIT | kbd::MOUSE_ALIVE_BIT);

fn policy() -> Result<Supervisor<1>, &'static str> {
    Supervisor::new([Spec { max_instance: 0xfffe, depends_on: 0 }]).ok_or("no policy")
}

fn ended(domain: u64) -> bool {
    domain_info(domain).map_or(true, |i| i.state == abi::domain::state::ENDED)
}

/// Whether nothing has begun to end it. One that has exited answers nobody
/// from then on, but is `ENDING` for a while before it is `ENDED`.
fn running(domain: u64) -> bool {
    domain_info(domain).is_ok_and(|i| i.state == abi::domain::state::RUNNING)
}

fn cannot_be_served(place: u32) {
    println!("root: usb: port {}: this stick cannot be served (no disk, or a disk that cannot be read)", At(place));
}

/// A driver ended or gave up while it started, and its stick is no longer the
/// one it was started on: that is not the stick's failure.
fn left_while_starting(place: u32) {
    println!("root: usb: port {}: the stick was taken out while its driver started", At(place));
}

/// The records of the sticks.
fn sticks(records: &[[u64; 4]]) -> impl Iterator<Item = Record> + '_ {
    records.iter().map(|&w| Record::from_words(w)).filter(|r| r.verdict == verdict::STORAGE)
}

/// Whether the stick on `connection` of `place` is in the records.
fn there(records: &[[u64; 4]], place: u32, connection: u32) -> bool {
    sticks(records).any(|r| r.place() == place && r.connection == connection)
}

/// Keeps the named keyboard's port off for the instances of `xhci` to come: a
/// controller's port with the others, a hub's by its place.
fn keyboard_off(off: &mut u64, hub_off: &mut Option<u32>, place: u32) {
    match place {
        // No port: the one served was given, and has been taken back.
        0 => {}
        1..=64 => *off |= 1 << (place - 1),
        _ => *hub_off = Some(place),
    }
}

/// One running `xhci`, and what the root task made for it.
struct Instance {
    xhci: Xhci,
    domain: u64,
    budget: u64,
    changed: u64,
    signals: Signals,
}

/// Why an instance is to be ended.
enum Why {
    Ended,
    Silent,
}

/// The driver of the stick.
enum Disk {
    None,
    Starting(Starting),
    Running(Running),
}

/// Whether a stick's driver is being started. One that waits for a medium has
/// said so, and counts as started.
fn starting(disk: &Disk) -> bool {
    matches!(disk, Disk::Starting(starting) if !starting.empty)
}

/// The sticks there is a place for: one (`docs/plan-more-programs.md` 8, step U1). The pass drives the first entry alone.
const SERVED: usize = 1;

/// What is kept of one stick that is served, in the supervisor's table of them.
struct OneStick {
    /// Its failures, its own.
    stick: Stick,
    /// The place of the stick that was chosen last, whose record `stick` is, and the connection its driver was bound on.
    place: u32,
    connection: u32,
    /// The stick's driver, and what runs beside it.
    disk: Disk,
    /// When a bind may be tried, and the wait after the next "later".
    bind_at: u64,
    again: u64,
    /// The generation that is being started, and when it was first seen.
    seen: Option<(u32, u64)>,
    /// The connection whose stick was last said to be one that cannot be served.
    told: Option<u32>,
    /// `usbread` said that it cannot read its stick's volume.
    unreadable: bool,
}

impl OneStick {
    fn new() -> Option<OneStick> {
        Some(OneStick {
            stick: Stick::new()?,
            place: u32::from(disk::DISK_PORT),
            connection: 0,
            disk: Disk::None,
            bind_at: 0,
            again: AGAIN_NS,
            seen: None,
            told: None,
            unreadable: false,
        })
    }

    /// A new `xhci` counts its connections anew, and nothing of the last one's driver is left.
    fn new_instance(&mut self) {
        self.stick.new_instance();
        (self.bind_at, self.again, self.seen, self.told, self.unreadable) = (0, AGAIN_NS, None, None, false);
    }
}

/// What the shell is told of the stick of this entry when it asks for the way to it. `puts`: a `usbput` has the stick, which answers on an
/// endpoint of its own.
fn served_as(disk: &Disk, puts: bool) -> Served {
    let Disk::Running(running) = disk else {
        return Served::None;
    };
    if let Some(grants) = running.pearl {
        return Served::Pearl(grants);
    }
    if let Some(why) = running.refused {
        return Served::Refused(why);
    }
    match &running.saver {
        // Not yet looked at: it may be a Pearl stick, whose reader ends.
        Some(reader) if !puts => reader.calls().map_or(Served::Later, Served::Reader),
        _ => Served::None,
    }
}

/// What outlives every instance.
struct Held<'a> {
    boot: &'a Boot,
    function: u64,
    memory: u64,
    pages: usize,
    alive: u64,
    xhci_policy: Supervisor<1>,
    /// The ends of `xhci` with DMA faults, whatever was bound.
    dma_faults: Faults,
    /// Where any port's stick may be driven, which made way.
    choice: Choice,
    /// The place of the last stick this instance of `xhci` has had a driver
    /// of.
    drove: Option<u32>,
    /// Ports that are off, to be turned off again in a new instance.
    off: u64,
    /// The named keyboard's port of a hub, turned off: the same, for a place
    /// `xhci` does not say with its list.
    hub_off: Option<u32>,
    /// And the named mouse's.
    mouse_off: Option<u32>,
    /// The same for sticks behind hubs.
    stick_off: OffPlaces,
    /// Slots that could not be disabled, by port.
    lost: &'a mut LostSlots,
    badge: u64,
    /// The first stick has been tested.
    tested: bool,
    test: Option<Test>,
    /// `REPORT`, in a kernel whose sticks are written.
    reports: Option<Reports>,
    /// When a failure was noticed that is not yet made good.
    failed_at: Option<u64>,
    /// DMA faults the kernel has counted for the function so far.
    faults: u64,
    check: Option<u64>,
    /// The named keyboard's port (stage U9).
    keyboard: Option<KeyboardPort>,
    /// The named mouse's port, supervised as the keyboard's is.
    mouse: Option<KeyboardPort>,
    /// What is done with one on a port that is not named.
    ask: Asking,
    /// There is a console, so a keyboard that types nothing is said.
    typing: bool,
    /// The network adapter on the named port, and the link to the network's
    /// supervisor.
    adapter: Option<NetLink>,
}

pub(super) fn run<'a>(
    boot: &'a Boot,
    function: u64,
    memory: u64,
    pages: usize,
    lists: &mut Lists,
    lost: &'a mut LostSlots,
    keyboard: Option<KeyboardPort>,
    mouse: Option<KeyboardPort>,
    typing: bool,
    adapter: Option<NetLink>,
) -> Result<(), &'static str> {
    let mut held = Held {
        boot,
        function,
        memory,
        pages,
        alive: create_notification(BUDGET).map_err(|_| "no notification")?,
        xhci_policy: policy()?,
        dma_faults: Faults::default(),
        choice: Choice::default(),
        drove: None,
        off: 0,
        hub_off: None,
        mouse_off: None,
        stick_off: OffPlaces::default(),
        lost,
        badge: 0x5544_0000,
        tested: false,
        test: Test::from_options(boot)?,
        reports: Reports::new(boot)?,
        failed_at: None,
        faults: 0,
        check: None,
        keyboard,
        mouse,
        ask: Asking::new(),
        typing,
        adapter,
    };
    // Whoever reads the boot options has: the image's place in this program's
    // table is wanted for what a write build makes.
    boot.forget("options").map_err(|_| "could not delete an image")?;
    // Outside `held`: a pass borrows one entry and asks the rest of `held`.
    let mut table: [OneStick; SERVED] = [OneStick::new().ok_or("no policy")?];
    loop {
        let flags = held.test.as_mut().map_or(0, Test::xhci_flags);
        let why = match held.start(flags) {
            Ok(mut instance) => {
                table[0].new_instance();
                let why = held.follow(&mut instance, lists, &mut table);
                let clean = held.reap(instance, &mut table)?;
                let why = why?;
                if !clean {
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
    /// Whether a stick on any port may be driven, one at a time.
    fn any_port(&self) -> bool {
        self.reports.as_ref().is_some_and(Reports::any_port)
    }

    /// Which sticks are there, for the shell's question (`nacre_stick::list`): every stick of `records`, what becomes of it, and the ports that are
    /// turned off. Nothing is asked of the system for it: it is the list and the state this program already keeps.
    /// The last of what comes back: there are more than the list holds.
    fn which(&self, records: &[[u64; 4]], one: &OneStick) -> ([StickListed; list::MOST], usize, bool) {
        let keyboard = self.keyboard.as_ref().map_or(0, KeyboardPort::port);
        let any = self.any_port();
        let disks = !self.boot.image("usbdisk").is_empty();
        let running = matches!(one.disk, Disk::Running(_) | Disk::Starting(_));
        let mut out = [StickListed::default(); list::MOST];
        let mut count = 0;
        let mut more = false;
        for r in sticks(records) {
            if count == list::MOST {
                more = true;
                break;
            }
            let at = r.place();
            let (state, why) = if !disks {
                (list::state::REFUSED, list::why::NO_DRIVER)
            } else if any && at == keyboard {
                (list::state::REFUSED, list::why::KEYBOARD_PORT)
            } else if !any && at != u32::from(disk::DISK_PORT) {
                (list::state::REFUSED, list::why::NOT_NAMED)
            } else if running && at == one.place {
                (list::state::SERVED, 0)
            } else if running {
                (list::state::WAITS, 0)
            } else {
                (list::state::PENDING, 0)
            };
            out[count] = StickListed { place: at, speed: r.speed, state, why, vendor: r.vendor, product: r.product };
            count += 1;
        }
        // A port that is off has no device listed: it is said by its place, until a device is listed there again.
        // Not the keyboard's or the mouse's: no stick is put there.
        let mouse = self.mouse.as_ref().map_or(0, KeyboardPort::port);
        let off = (1..=64u32).filter(|port| self.off & 1 << (port - 1) != 0).chain(self.stick_off.iter());
        for place in off.filter(|&place| place != keyboard && place != mouse) {
            if !sticks(records).any(|r| r.place() == place) {
                if count == list::MOST {
                    more = true;
                    break;
                }
                out[count] = StickListed { place, state: list::state::PORT_OFF, ..StickListed::default() };
                count += 1;
            }
        }
        (out, count, more)
    }

    /// The sticks among `records` that may be driven, and how many.
    fn drivable(&self, records: &[[u64; 4]]) -> ([Listed; PLACES], usize) {
        let keyboard = self.keyboard.as_ref().map_or(0, KeyboardPort::port);
        let any = self.any_port();
        let mut list = [(0, 0); PLACES];
        let mut count = 0;
        let wanted = |at: u32| if any { at != keyboard } else { at == u32::from(disk::DISK_PORT) };
        for r in sticks(records).filter(|r| wanted(r.place())) {
            if count < PLACES {
                list[count] = (r.place(), r.connection);
                count += 1;
            }
        }
        (list, count)
    }

    /// The stick that is to be driven, or is, among `records`. `driven`:
    /// there is a driver, whose stick stays the chosen one.
    fn chosen(&self, records: &[[u64; 4]], one: &OneStick) -> Option<Record> {
        let (list, count) = self.drivable(records);
        let driven = !matches!(one.disk, Disk::None);
        let current = Some((one.place, one.connection));
        // A save is of the stick that was asked, whatever else waits, and that
        // one is read after it.
        #[cfg(feature = "stick-save")]
        if !driven && let Some((place, connection)) = self.reports.as_ref().and_then(|r| r.switch.awaited()) {
            return sticks(records).find(|r| r.place() == place && r.connection == connection);
        }
        let (place, connection) = if driven {
            current.filter(|c| list[..count].contains(c))?
        } else {
            self.choice.pick(&list[..count], current)?
        };
        sticks(records).find(|r| r.place() == place && r.connection == connection)
    }

    /// The stick that was chosen cannot be read: `true` if another waits for
    /// its place, which is said, and its driver is to be ended.
    fn make_way(&mut self, records: &[[u64; 4]], stick: (u32, u32)) -> bool {
        let (list, count) = self.drivable(records);
        let made = self.choice.make_way(&list[..count], stick);
        if made {
            #[cfg(feature = "stick-save")]
            self.no_save();
            println!("root: usb: port {}: this stick cannot be read; it makes way for another", At(stick.0));
        }
        made
    }

    fn start(&mut self, flags: u64) -> Result<Instance, &'static str> {
        let endpoint = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
        let bell = create_notification(BUDGET).map_err(|_| "no notification")?;
        let changed = create_notification(BUDGET).map_err(|_| "no notification")?;
        let tell = derive(changed, SIGNAL, BIT_CHANGED).map_err(|_| "no signal")?;
        let stuck = derive(changed, SIGNAL, BIT_STUCK).map_err(|_| "no signal")?;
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
        // The named one: what was given without a name was another instance's.
        let port = self.keyboard.as_ref().map_or(0, KeyboardPort::named);
        // `NAME_NET` follows: `xhci` waits for it before it looks at a port.
        let follows = if self.adapter.is_some() { NET_FOLLOWS } else { 0 }
            | if self.mouse.is_some() { MOUSE_FOLLOWS } else { 0 };
        let argument = self.pages as u64 | flags | follows | u64::from(port) << KEYBOARD_PATH_SHIFT;
        let started =
            start_on_kept(self.boot, "xhci", argument, &gives, XHCI_PAGES, DEEP_STACK_PAGES, &mut |_| {});
        for slot in [endpoint, tell, stuck] {
            delete(slot).map_err(|_| "could not delete")?;
        }
        let made = [bell, changed, service];
        let free = |slots: &[u64]| slots.iter().try_for_each(|&slot| delete(slot).map_err(|_| "could not delete"));
        let Some((domain, budget)) = started else {
            free(&made)?;
            return Err("xhci did not start");
        };
        // One whose end the root task would not be told of does not run on.
        if domain_notify(domain, changed, BIT_ENDED).is_err() {
            let _ = domain_end(domain);
            destroy(budget).map_err(|_| "could not destroy xhci's budget")?;
            free(&made)?;
            free(&[domain, budget])?;
            return Err("could not ask to be told of xhci's end");
        }
        let xhci = Xhci { service, bell, alive: self.alive };
        // Its connections are counted anew.
        #[cfg(feature = "stick-save")]
        self.no_save();
        #[cfg(feature = "stick-save")]
        if let Some(reports) = &mut self.reports {
            reports.listings.new_instance();
        }
        self.choice = Choice::default();
        self.drove = None;
        self.ask.new_instance(&self.keyboard, &self.mouse);
        for hid in [&mut self.keyboard, &mut self.mouse].into_iter().flatten() {
            hid.new_instance();
        }
        Ok(Instance { xhci, domain, budget, changed, signals: Signals::default() })
    }

    /// Ends an instance and its stick's driver. `false`: the controller is not
    /// to be given to another.
    fn reap(&mut self, instance: Instance, table: &mut [OneStick; SERVED]) -> Result<bool, &'static str> {
        let Instance { xhci, domain, budget, changed, mut signals } = instance;
        let _ = domain_end(domain);
        let give_up = clock().saturating_add(10_000_000_000);
        while !ended(domain) && clock() < give_up {
            disk::sleep(1_000_000);
        }
        // Whatever it said and nobody has looked at yet.
        signals.take(wait_until(changed, 0, clock()).unwrap_or(0));
        // The DMA space goes with the budget: bus mastering is off and nothing
        // is mapped before anything is used again.
        destroy(budget).map_err(|_| "could not destroy xhci's budget")?;
        let (mark, faults, windows) = user::dma_info(self.function).map_err(|_| "the function cannot be looked at")?;
        let clean = mark & ATTACHED == 0 && windows == 0 && !signals.has(BIT_STUCK);
        println!(
            "root: usb: xhci reaped: the function is {}, {windows} windows, {faults} DMA faults on it",
            if mark & ATTACHED != 0 { "STILL ATTACHED" } else { "detached" }
        );
        for hid in [&mut self.keyboard, &mut self.mouse].into_iter().flatten() {
            hid.reap()?;
        }
        for one in table.iter_mut() {
            let running = match core::mem::replace(&mut one.disk, Disk::None) {
                Disk::None => None,
                Disk::Starting(starting) => Some(starting.abandon()?),
                Disk::Running(running) => Some(running),
            };
            if let Some(running) = running {
                disk::reap(running)?;
            }
        }
        // The controller's driver had faults, which may be any bound device's
        // doing: in the end one port goes off for each such end.
        let off = if faults > self.faults {
            let bound = Bound {
                stick: self.drove,
                adapter: self.adapter.as_ref().is_some_and(NetLink::drove),
                keyboard: self.keyboard.as_ref().is_some_and(KeyboardPort::typed),
                mouse: self.mouse.as_ref().is_some_and(KeyboardPort::typed),
            };
            self.dma_faults.ended(clock(), bound)
        } else {
            None
        };
        if let Some(adapter) = &mut self.adapter {
            adapter.reaped(off == Some(Device::Adapter));
        }
        match off {
            Some(Device::Stick(place)) => {
                println!(
                    "root: usb: port {}: turned off: DMA faults of the controller's driver, again and again; take the \
                     stick out, wait a few seconds and put it back to try again",
                    At(place)
                );
                // Another stick's record stays as it is.
                for one in table.iter_mut().filter(|one| one.place == place) {
                    one.stick.clear();
                }
                self.port_off(place, None)?;
            }
            Some(Device::Keyboard) => {
                if let Some(keyboard) = &mut self.keyboard {
                    keyboard.turn_off();
                    keyboard_off(&mut self.off, &mut self.hub_off, keyboard.port());
                }
            }
            Some(Device::Mouse) => {
                if let Some(mouse) = &mut self.mouse {
                    mouse.turn_off();
                    keyboard_off(&mut self.off, &mut self.mouse_off, mouse.port());
                }
            }
            _ => {}
        }
        self.faults = faults;
        for slot in [domain, budget, xhci.service, xhci.bell, changed] {
            delete(slot).map_err(|_| "could not delete")?;
        }
        Ok(clean)
    }

    /// A save that was asked for is given up: what is started next reads.
    #[cfg(feature = "stick-save")]
    fn no_save(&mut self) {
        if let Some(reports) = &mut self.reports {
            reports.switch.cancel();
            reports.hear();
        }
    }

    /// The driver may write its stick, and there is no save for it to do.
    #[cfg(feature = "stick-save")]
    fn writes_for_none(&self, disk: &Disk) -> bool {
        let writes = match disk {
            Disk::None => false,
            Disk::Starting(starting) => starting.running.writes,
            Disk::Running(running) => running.writes,
        };
        writes && self.reports.as_ref().is_none_or(|r| r.switch.only().is_none())
    }

    /// `usbread` makes way for a save, or the `usbput` of one is done.
    #[cfg(feature = "stick-save")]
    fn switched(&mut self, stick: (u32, u32), writes: bool) {
        if let Some(reports) = &mut self.reports {
            if writes {
                println!("root: usb: port {}: usbput is done; the stick is read again", At(stick.0));
                reports.switch.done(clock());
            } else {
                println!("root: usb: port {}: usbread makes way for a save", At(stick.0));
                reports.switch.begin(stick, clock());
            }
        }
    }

    /// Counts a failure of the stick's driver: when to start the next one. At
    /// the limit the port is turned off.
    fn disk_failed(&mut self, one: &mut OneStick, xhci: &Xhci) -> Result<u64, &'static str> {
        #[cfg(feature = "stick-save")]
        self.no_save();
        let next = one.stick.failed(clock());
        self.counted(next, one.place, Some(xhci))
    }

    fn counted(&mut self, next: Next, place: u32, xhci: Option<&Xhci>) -> Result<u64, &'static str> {
        self.failed_at.get_or_insert(clock());
        if let Next::Retry(not_before_ns) = next {
            return Ok(not_before_ns);
        }
        println!(
            "root: usb: port {}: turned off: the stick's driver failed too often; take the stick out, wait a few \
             seconds and put it back to try again",
            At(place)
        );
        self.port_off(place, xhci)?;
        Ok(clock())
    }

    /// Keeps a stick's port off, and tells `xhci` if there is one.
    fn port_off(&mut self, place: u32, xhci: Option<&Xhci>) -> Result<(), &'static str> {
        match place {
            1..=64 => self.off |= 1 << (place - 1),
            _ => self.stick_off.add(place),
        }
        if let Some(xhci) = xhci {
            xhci.call(PORT_OFF, u64::from(place))?;
        }
        self.failed_at = None;
        if let Some(test) = &mut self.test {
            test.port_off();
        }
        Ok(())
    }

    /// `xhci` is about to end because slots of these ports' devices could not
    /// be disabled: counted against each port, which after the limit the next
    /// instance is told to keep off.
    /// Counts a lost slot against each of `ports`; returns those turned off.
    fn count_lost(&mut self, ports: u64) -> u64 {
        let mut turned_off = 0;
        for port in (1..=64u8).filter(|&p| ports & 1 << (p - 1) != 0) {
            println!("root: usb: port {port}: xhci could not disable its device's slot");
            if self.lost.lost(port, clock()) {
                println!(
                    "root: usb: port {port}: turned off: its device's slot could not be disabled too often; take \
                     the device out, wait a few seconds and put it back to try again"
                );
                turned_off |= 1 << (port - 1);
            }
        }
        turned_off
    }

    /// Follows one instance until it is to be ended. An `Err` is a test that
    /// failed, or a system call.
    fn follow(&mut self, instance: &mut Instance, lists: &mut Lists, table: &mut [OneStick; SERVED]) -> Result<Why, &'static str> {
        // Nothing is asked of a new one before its first sign of life.
        let give_up = clock().saturating_add(FIRST_SIGN_NS);
        while !instance.signals.has(BIT_CHANGED | BIT_ENDED | BIT_STUCK) {
            if clock() >= give_up {
                return Ok(Why::Silent);
            }
            let bits = wait_until(instance.changed, 0, give_up).unwrap_or(0);
            instance.signals.take(bits);
        }
        if instance.signals.has(BIT_ENDED | BIT_STUCK) {
            return Ok(Why::Ended);
        }
        match self.serve(instance, lists, table) {
            // It has stopped answering only if it is still running.
            Err("xhci does not answer") => Ok(if running(instance.domain) { Why::Silent } else { Why::Ended }),
            other => other,
        }
    }

    fn serve(&mut self, instance: &mut Instance, lists: &mut Lists, table: &mut [OneStick; SERVED]) -> Result<Why, &'static str> {
        let one = &mut table[0];
        let Instance { xhci, domain, changed: note, signals, .. } = instance;
        let (domain, note) = (*domain, *note);
        // Before anything that looks at a port.
        if let Some(adapter) = &mut self.adapter {
            adapter.new_instance(xhci)?;
        }
        // Whether the list of this instance has been read whole.
        let mut read = false;
        for port in 1..=64u8 {
            if self.off & 1 << (port - 1) != 0 {
                xhci.call(PORT_OFF, u64::from(port))?;
            }
        }
        // The mouse's port, before `xhci` looks at one: it waits for this.
        if let Some(mouse) = &self.mouse {
            xhci.call(NAME_MOUSE, u64::from(mouse.named()))?;
        }
        for place in self.hub_off.into_iter().chain(self.mouse_off).chain(self.stick_off.iter()) {
            xhci.call(PORT_OFF, u64::from(place))?;
        }
        let disks = !self.boot.image("usbdisk").is_empty();
        let mice = !self.boot.image("usbmouse").is_empty();
        let keyboard = self.keyboard.as_ref().map_or(0, KeyboardPort::port);
        let any = self.any_port().then_some(keyboard);
        let mut listed =
            List { lists, count: 0, since: clock(), lines: 0, off: self.off, lost: 0, typing: self.typing, mice, disks, any };
        // When the list was last read: `xhci` lists one device after another.
        let mut listed_at = clock();
        // Whether this instance's lost slots have been counted.
        let mut counted_lost = false;
        let mut turned_off = 0;
        // When the list is next read without a signal.
        let mut quiet_at = clock().saturating_add(FIRST_NS);
        // Whether the last reading was of one list; and, while the idleness of
        // `xhci` is measured, what it said when the measurement began.
        let mut whole = false;
        let mut before: Option<([u64; 4], u64)> = None;
        let mut beat_at = clock().saturating_add(BEAT_NS);
        let mut missed = 0;
        let mut answered = false;
        loop {
            check_stack();
            let records = &listed.lists.printed[..listed.count];
            #[cfg(feature = "stick-save")]
            {
                let (there, count) = self.drivable(records);
                if let Some(reports) = &mut self.reports {
                    reports.switch.look(&there[..count], clock());
                }
                // Never left for another stick, or for nothing.
                if self.writes_for_none(&one.disk) {
                    match core::mem::replace(&mut one.disk, Disk::None) {
                        Disk::Running(running) => disk::end(xhci, running)?,
                        Disk::Starting(starting) => disk::end(xhci, starting.abandon()?)?,
                        Disk::None => {}
                    }
                    (one.bind_at, one.again) = (0, AGAIN_NS);
                }
            }
            let stick = self.chosen(records, one).filter(|_| disks);
            #[cfg(feature = "stick-save")]
            if let (Some(stick), Some(reports)) = (&stick, &mut self.reports) {
                reports.listings.listed(stick.place(), stick.generation, clock());
            }
            if let Some(stick) = stick {
                // Another port's stick: its record starts anew.
                if stick.place() != one.place {
                    one.place = stick.place();
                    one.connection = stick.connection;
                    one.stick = Stick::new().ok_or("no policy")?;
                    (self.failed_at, one.bind_at, one.again) = (None, 0, AGAIN_NS);
                }
                if one.stick.listed(stick.connection) {
                    (self.failed_at, one.bind_at, one.again) = (None, 0, AGAIN_NS);
                }
            }
            let mut deadline = quiet_at.min(beat_at);
            // A named keyboard that is not listed is waited for, until the list
            // has been still, before a stick's driver is started: it may come
            // after the stick.
            let stick_from = match &self.keyboard {
                Some(keyboard) if keyboard.awaited(&listed.lists.printed[..listed.count]) => {
                    listed_at.saturating_add(QUIET_NS)
                }
                _ => 0,
            };
            // The stick's file service has been made safe at the shell's asking: it is ended below, outside the borrow of the reports.
            let mut ejecting = false;
            let (which, which_count, which_more) = self.which(&listed.lists.printed[..listed.count], one);
            if let Some(reports) = &mut self.reports {
                let (driver, fat) = match &one.disk {
                    Disk::None => (None, None),
                    Disk::Starting(starting) => (Some(starting.running.domain), None),
                    Disk::Running(running) => (Some(running.domain), running.saver.as_ref().map(|s| s.domain())),
                };
                // A `usbput` answers on the save endpoint alone.
                #[cfg(feature = "stick-save")]
                let puts = fat.is_some() && matches!(&one.disk, Disk::Running(running) if running.writes);
                #[cfg(not(feature = "stick-save"))]
                let puts = false;
                // The shell's questions (`nacre_stick`): which sticks are there, the way to the one that is served, and an eject.
                reports.answer_stick(served_as(&one.disk, puts), &which[..which_count], which_more, &listed.lists.printed[..listed.count]);
                if let Disk::Running(running) = &mut one.disk
                    && running.pearl.is_some()
                {
                    ejecting = reports.eject(running);
                }
                #[cfg(feature = "stick-save")]
                if !puts {
                    deadline = deadline.min(reports.refuse_saves());
                }
                reports.tick(instance.domain, driver, fat);
                deadline = deadline.min(reports.wake(fat.is_some()));
            }
            if ejecting && let Disk::Running(running) = core::mem::replace(&mut one.disk, Disk::None) {
                // A planned end, counted against nobody: the disk is ended first, and only then is the port turned off, or the list would show the
                // stick gone and the pass would count a failure (`docs/design-pearl-sticks.md` 7.1, (b) 3).
                disk::end(xhci, running)?;
                self.port_off(one.place, Some(xhci))?;
                println!("root: usb: port {}: ejected; wait a few seconds before plugging it in again", At(one.place));
                (one.bind_at, one.again, one.unreadable) = (0, AGAIN_NS, false);
                continue;
            }
            match &one.disk {
                Disk::None if stick.is_some() && !self.keyboard_starting() => {
                    deadline = deadline.min(one.bind_at.max(stick_from));
                }
                Disk::Starting(starting) => {
                    let look = if starting.empty { EMPTY_LOOK_NS } else { STARTING_NS };
                    deadline = deadline.min(clock().saturating_add(look));
                }
                _ => {}
            }
            if let Some(test) = &self.test {
                deadline = deadline.min(test.deadline());
            }
            for hid in [&self.keyboard, &self.mouse].into_iter().flatten() {
                let may = !starting(&one.disk) && !self.keyboard_starting();
                deadline = deadline.min(hid.deadline(&listed.lists.printed[..listed.count], may));
            }
            if self.adapter.is_some() {
                deadline = deadline.min(clock().saturating_add(netlink::LOOK_NS));
            }
            if !starting(&one.disk) && !self.keyboard_starting() {
                deadline = deadline.min(self.ask.deadline());
            }
            // Either may have come during the wait after a driver's end.
            if signals.has(BIT_CHANGED | BIT_DISK) {
                deadline = 0;
            }
            match wait_until(note, 0, deadline) {
                Ok(bits) => signals.take(bits),
                Err(user::Error::TimedOut) => {}
                Err(_) => return Err("could not wait for the list"),
            }
            // A controller that did not halt ends the instance whatever else
            // has come; `reap` sees which it was.
            if signals.has(BIT_STUCK | BIT_ENDED) || ended(domain) {
                return Ok(Why::Ended);
            }
            // One call of the network's supervisor, whatever else the pass
            // brings. No new session while a driver is started.
            let busy = self.keyboard_starting() || starting(&one.disk);
            // Whether one of the two drivers has ended.
            let hid_ended = [&self.keyboard, &self.mouse].into_iter().flatten().any(KeyboardPort::ended);
            if let (Some(adapter), Some(reports)) = (&mut self.adapter, &self.reports) {
                adapter.look(xhci, &listed.lists.printed[..listed.count], read, busy, reports.answer())?;
            }
            // Both are planned, and count against nobody.
            #[cfg(feature = "stick-save")]
            let switch = signals.consume(BIT_SWITCH);
            #[cfg(feature = "stick-save")]
            if switch && let Some(reports) = &mut self.reports {
                reports.hear();
            }
            #[cfg(feature = "stick-save")]
            if switch && matches!(one.disk, Disk::Running(_)) {
                if let Disk::Running(running) = core::mem::replace(&mut one.disk, Disk::None) {
                    self.switched((one.place, one.connection), running.writes);
                    disk::end(xhci, running)?;
                }
                (one.bind_at, one.again, one.unreadable) = (0, AGAIN_NS, false);
                continue;
            }
            let _ = signals.consume(BIT_DISK);
            let mut changed = signals.consume(BIT_CHANGED);
            // The driver ended: because its stick left, or for itself?
            let disk_over = match &one.disk {
                Disk::Running(running) => running.over(),
                _ => false,
            };
            let over = disk_over || hid_ended;
            if over && !changed {
                signals.take(wait_until(note, 0, clock().saturating_add(LEFT_NS)).unwrap_or(0));
                if signals.has(BIT_STUCK | BIT_ENDED) {
                    return Ok(Why::Ended);
                }
                changed = signals.consume(BIT_CHANGED);
            }
            let quiet = clock() >= quiet_at;
            if changed || over || (quiet && !whole) {
                before = None;
                whole = listed.refresh(xhci)?;
                listed_at = clock();
                quiet_at = clock().saturating_add(QUIET_NS);
                if !answered {
                    answered = true;
                    self.xhci_policy.ready(0, clock());
                }
                if whole {
                    if listed.lost != 0 && !counted_lost {
                        counted_lost = true;
                        turned_off = self.count_lost(listed.lost);
                    }
                    // What this program turned off for this instance stays,
                    // whatever `xhci` says of it.
                    listed.off |= turned_off;
                    self.off = listed.off;
                    let records = &listed.lists.printed[..listed.count];
                    let generation = match &one.disk {
                        Disk::Running(running) => Some(running.generation),
                        _ => None,
                    };
                    let gone = generation.is_some_and(|g| !has(records, g));
                    // Another connection's stick is there: the one that was
                    // bound was taken out, and there is nothing to count.
                    let taken = sticks(records).any(|s| s.place() == one.place && s.connection != one.connection);
                    // Whatever is there now: a new connection turned it on.
                    for &words in records {
                        self.stick_off.listed(Record::from_words(words).place());
                    }
                    let (list, count) = self.drivable(records);
                    self.choice.listed(&list[..count]);
                    // The keyboard's driver ending is nothing of the stick's.
                    if (gone || disk_over)
                        && let Disk::Running(running) = core::mem::replace(&mut one.disk, Disk::None)
                    {
                        if gone {
                            disk::left(xhci, running)?;
                        } else {
                            // Ending either ends both: which it was.
                            let which = match &running.saver {
                                Some(saver) if !ended(running.domain) => saver.name(),
                                _ => "the stick's driver",
                            };
                            println!("root: usb: port {}: {which} ended", At(one.place));
                            disk::end(xhci, running)?;
                        }
                        // Reset or taken out, it is one failure of its stick,
                        // which the next connection does not inherit.
                        if !taken {
                            one.bind_at = self.disk_failed(one, xhci)?;
                        }
                    }
                    // Its keyboard is listed again: `xhci` has turned the port
                    // on, after a new connection.
                    if self.keyboard.as_ref().is_some_and(|k| Some(k.port()) == self.hub_off && k.wanted(records).is_some()) {
                        self.hub_off = None;
                    }
                    if let Some(keyboard) = &mut self.keyboard
                        && keyboard.listed(xhci, records)?
                    {
                        keyboard_off(&mut self.off, &mut self.hub_off, keyboard.port());
                    }
                    if self.mouse.as_ref().is_some_and(|m| Some(m.port()) == self.mouse_off && m.wanted(records).is_some()) {
                        self.mouse_off = None;
                    }
                    if let Some(mouse) = &mut self.mouse
                        && mouse.listed(xhci, records)?
                    {
                        keyboard_off(&mut self.off, &mut self.mouse_off, mouse.port());
                    }
                    read = true;
                    self.ask.listed();
                    if let Some(adapter) = &mut self.adapter {
                        adapter.listed(xhci, records)?;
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
                let bits = wait_until(self.alive, OF_DISKS, clock()).unwrap_or(0);
                let spoke = bits & 1 != 0;
                let watched = match &one.disk {
                    Disk::Running(running) => Some(running.domain),
                    // Not while a keyboard starts: one that has a medium again
                    // waits then for its report to be taken.
                    Disk::Starting(starting) if starting.empty && !self.keyboard_starting() => {
                        Some(starting.running.domain)
                    }
                    _ => None,
                };
                missed = if watched.is_some() && !spoke { missed + 1 } else { 0 };
                if missed >= MISSED
                    && let Some(domain) = watched
                {
                    println!("root: usb: port {}: the stick's driver stopped answering", At(one.place));
                    self.failed_at.get_or_insert(clock());
                    let _ = domain_end(domain);
                    missed = 0;
                }
                if let Disk::Running(running) = &mut one.disk
                    && let Some(saver) = &mut running.saver
                    && saver.silent(bits)
                {
                    self.failed_at.get_or_insert(clock());
                    let _ = domain_end(saver.domain());
                }
            }
            // A keyboard or mouse on a port that is not named: not while a
            // driver starts, as it may end the one of a port.
            if read && !starting(&one.disk) && !self.keyboard_starting() {
                let records = &listed.lists.printed[..listed.count];
                self.ask.tick(xhci, records, &mut self.keyboard, &mut self.mouse)?;
            }
            // One program is started at a time: two would need more places
            // than this program has (`docs/design-one-kernel.md` 4.2). The
            // keyboard comes first: a stick whose driver hangs as it starts
            // would keep it waiting a minute.
            if let Some(keyboard) = &mut self.keyboard {
                let records = &listed.lists.printed[..listed.count];
                let may = !starting(&one.disk) && !self.mouse.as_ref().is_some_and(KeyboardPort::starting);
                if keyboard.tick(self.boot, xhci, records, note, BIT_KEYBOARD, may)? {
                    keyboard_off(&mut self.off, &mut self.hub_off, keyboard.port());
                }
            }
            let may = !starting(&one.disk) && !self.keyboard.as_ref().is_some_and(KeyboardPort::starting);
            if let Some(mouse) = &mut self.mouse {
                let records = &listed.lists.printed[..listed.count];
                if mouse.tick(self.boot, xhci, records, note, BIT_MOUSE, may)? {
                    keyboard_off(&mut self.off, &mut self.mouse_off, mouse.port());
                }
            }
            // A stick that cannot be read makes way for one that waits: said by
            // its `usbread`, or an empty drive.
            one.unreadable |= signals.consume(BIT_UNREADABLE);
            // `usbread` found one Pearl partition: a file service serves it, or the stick makes way.
            if signals.consume(BIT_PEARL)
                && let Disk::Running(running) = &mut one.disk
                && let Some(reports) = &mut self.reports
                && !reports.pearl(self.boot, running, self.alive, note, BIT_DISK)?
            {
                one.unreadable = true;
            }
            #[cfg(feature = "usb-crash-test")]
            if signals.consume(BIT_TEST)
                && let Disk::Running(running) = &one.disk
            {
                println!("root: usb: ending usbdisk, as the test asks");
                let _ = domain_end(running.domain);
            }
            #[cfg(feature = "usb-crash-test")]
            if signals.consume(BIT_TEST_XHCI) {
                println!("root: usb: ending xhci, as the test asks");
                let _ = domain_end(domain);
            }
            let waits_for_medium = matches!(&one.disk, Disk::Starting(starting) if starting.empty);
            if (waits_for_medium || one.unreadable && matches!(one.disk, Disk::Running(_)))
                && self.make_way(&listed.lists.printed[..listed.count], (one.place, one.connection))
            {
                one.unreadable = false;
                match core::mem::replace(&mut one.disk, Disk::None) {
                    Disk::Running(running) => disk::end(xhci, running)?,
                    Disk::Starting(starting) => disk::end(xhci, starting.abandon()?)?,
                    Disk::None => {}
                }
                (one.bind_at, one.again) = (0, AGAIN_NS);
                continue;
            }
            if let Some(stick) = stick
                && matches!(one.disk, Disk::None)
                && !self.keyboard_starting()
                && clock() >= one.bind_at.max(stick_from)
            {
                if one.seen.is_none_or(|(generation, _)| generation != stick.generation) {
                    one.seen = Some((stick.generation, clock()));
                }
                one.connection = stick.connection;
                self.drove = Some(one.place);
                if self.test.is_none() && self.reports.is_none() && !self.tested {
                    // Once, whatever it comes to.
                    self.tested = true;
                    match disk::test(self.boot, xhci)? {
                        Some(running) => {
                            if domain_notify(running.domain, note, BIT_DISK).is_ok() {
                                one.disk = Disk::Running(running);
                            } else {
                                println!("root: usb: could not ask to be told of usbdisk's end");
                                disk::unwatched(xhci, running)?;
                                one.bind_at = self.disk_failed(one, xhci)?;
                            }
                        }
                        // An empty drive: nothing to count. It is served
                        // as any other from here, which waits for its medium.
                        None if disk::was_empty() => {}
                        // It could not be served, or left: counted as any
                        // other failure of its stick.
                        None => one.bind_at = self.disk_failed(one, xhci)?,
                    }
                    self.badge += 0x1000;
                    // What the test did was not watched.
                    let _ = wait_until(self.alive, OF_DISKS, clock());
                    beat_at = clock().saturating_add(BEAT_NS);
                } else {
                    self.badge += 1;
                    let flags = self.test.as_mut().map_or(0, Test::disk_flags);
                    one.stick.started();
                    let clients = saver::CLIENTS;
                    #[cfg(feature = "stick-save")]
                    let clients = self.reports.as_ref().map_or(clients, Reports::clients);
                    match disk::begin(self.boot, xhci, &stick, self.badge, flags, clients)? {
                        // One whose end this program would not be told of
                        // does not run on.
                        disk::Begun::Starting(starting) => {
                            if domain_notify(starting.running.domain, note, BIT_DISK).is_ok() {
                                one.disk = Disk::Starting(starting);
                            } else {
                                println!("root: usb: could not ask to be told of usbdisk's end");
                                disk::unwatched(xhci, starting.abandon()?)?;
                                one.bind_at = self.disk_failed(one, xhci)?;
                            }
                        }
                        disk::Begun::Again => {
                            one.bind_at = clock().saturating_add(one.again);
                            one.again = (one.again * 2).min(AGAIN_MOST_NS);
                        }
                        disk::Begun::Gone => one.bind_at = clock().saturating_add(AGAIN_NS),
                        disk::Begun::Failed => one.bind_at = self.disk_failed(one, xhci)?,
                    }
                }
            }
            // Its report is not taken while a keyboard starts: `usbread` is
            // started on it, and one program is started at a time.
            if matches!(one.disk, Disk::Starting(_))
                && !self.keyboard_starting()
                && let Disk::Starting(starting) = core::mem::replace(&mut one.disk, Disk::None)
            {
                // Whether the drive it was started on is in the list still.
                let records = &listed.lists.printed[..listed.count];
                let listed_still = there(records, one.place, one.connection);
                let polled = starting.poll()?;
                let ended = matches!(polled, disk::Polled::Refused(_) | disk::Polled::Died(_));
                // A driver that gave up may be quicker than the list: `xhci`
                // is given a moment to see that the stick left, and asked.
                if ended && !signals.has(BIT_CHANGED) {
                    signals.take(wait_until(note, 0, clock().saturating_add(LEFT_NS)).unwrap_or(0));
                    if signals.has(BIT_STUCK | BIT_ENDED) {
                        return Ok(Why::Ended);
                    }
                }
                let still =
                    !ended || disk::stick_on(xhci, one.place)?.is_some_and(|s| s.connection == one.connection);
                match polled {
                    disk::Polled::Pending(starting) if starting.empty && !listed_still => {
                        let running = starting.abandon()?;
                        disk::end(xhci, running)?;
                        println!("root: usb: port {}: the empty drive was taken out", At(one.place));
                    }
                    disk::Polled::Pending(starting) => one.disk = Disk::Starting(starting),
                    disk::Polled::Empty(starting) => {
                        println!("root: usb: port {}: an empty drive; its driver waits for a medium", At(one.place));
                        // Whatever is put in is not what was to be written.
                        #[cfg(feature = "stick-save")]
                        self.no_save();
                        missed = 0;
                        let _ = wait_until(self.alive, OF_DISKS, clock());
                        beat_at = clock().saturating_add(BEAT_NS);
                        one.disk = Disk::Starting(starting);
                    }
                    disk::Polled::Ready(mut running) => {
                        // Nothing the one before said counts for this one.
                        signals.take(wait_until(note, 0, clock()).unwrap_or(0));
                        let _ = signals.consume(BIT_UNREADABLE | BIT_TEST | BIT_TEST_XHCI | BIT_PEARL);
                        #[cfg(feature = "stick-save")]
                        if signals.consume(BIT_SWITCH) && let Some(reports) = &mut self.reports {
                            reports.hear();
                        }
                        one.unreadable = false;
                        if let Some(reports) = &mut self.reports
                            && !reports.join(self.boot, &mut running, self.alive, note, BIT_DISK)?
                        {
                            disk::end(xhci, running)?;
                            one.bind_at = self.disk_failed(one, xhci)?;
                            continue;
                        }
                        one.again = AGAIN_NS;
                        missed = 0;
                        let _ = wait_until(self.alive, OF_DISKS, clock());
                        beat_at = clock().saturating_add(BEAT_NS);
                        one.stick.ready(clock());
                        #[cfg(feature = "stick-save")]
                        if let Some(reports) = &mut self.reports {
                            reports.switch.served();
                        }
                        self.served(one.place, &running, one.seen.map_or(clock(), |(_, at)| at))?;
                        one.disk = Disk::Running(running);
                    }
                    disk::Polled::Again(running) => {
                        disk::end(xhci, running)?;
                        one.bind_at = clock().saturating_add(one.again);
                        one.again = (one.again * 2).min(AGAIN_MOST_NS);
                    }
                    disk::Polled::Refused(running) | disk::Polled::Died(running) if !still => {
                        left_while_starting(one.place);
                        disk::end(xhci, running)?;
                    }
                    disk::Polled::Refused(running) => {
                        if one.told != Some(one.connection) {
                            cannot_be_served(one.place);
                            one.told = Some(one.connection);
                        }
                        disk::end(xhci, running)?;
                        one.bind_at = self.failed_or_made_way(one, xhci, &listed.lists.printed[..listed.count])?;
                    }
                    disk::Polled::Died(running) => {
                        println!("root: usb: port {}: the stick's driver ended as it started", At(one.place));
                        disk::end(xhci, running)?;
                        one.bind_at = self.failed_or_made_way(one, xhci, &listed.lists.printed[..listed.count])?;
                    }
                }
            }
            if let Some(test) = &mut self.test {
                let disk = match &one.disk {
                    Disk::None => None,
                    Disk::Starting(starting) => Some(starting.running.domain),
                    Disk::Running(running) => Some(running.domain),
                };
                test.tick(&Where { xhci, xhci_domain: domain, disk, memory: self.memory, pages: self.pages })?;
            }
        }
    }

    /// A driver could not serve its stick: it makes way for one that waits,
    /// and else the failure is counted. When the next may be started.
    fn failed_or_made_way(&mut self, one: &mut OneStick, xhci: &Xhci, records: &[[u64; 4]]) -> Result<u64, &'static str> {
        if self.any_port() && self.make_way(records, (one.place, one.connection)) {
            return Ok(0);
        }
        self.disk_failed(one, xhci)
    }

    /// Whether the keyboard's driver or the mouse's is being started.
    fn keyboard_starting(&self) -> bool {
        [&self.keyboard, &self.mouse].into_iter().flatten().any(KeyboardPort::starting)
    }

    /// A stick is served: says so, and uses it.
    fn served(&mut self, place: u32, running: &Running, seen: u64) -> Result<(), &'static str> {
        println!(
            "root: usb: port {}: the stick is served, {} blocks, {} ms after it was listed",
            At(place),
            running.blocks,
            (clock() - seen) / 1_000_000
        );
        if let Some(at) = self.failed_at.take() {
            println!("root: usb: working again {} ms after the failure was noticed", (clock() - at) / 1_000_000);
        }
        if let Some(test) = &mut self.test {
            return test.ready(running);
        }
        // A stick for reports or to be read holds no pattern to look for.
        if self.reports.is_some() {
            // A program was just started: this one's places at their fewest so
            // far (`docs/design-one-kernel.md` 4.2).
            println!("root: usb: {} slots are free, {} at the least so far", user::slots::free(), user::slots::lowest());
            return Ok(());
        }
        // A stick that was put back, or whose driver was started again: read
        // here and there, against the script's pattern or zeros.
        let buffer = match self.check {
            Some(buffer) => buffer,
            None => {
                let buffer = allocate(disk::CLIENT_PAGES).map_err(|_| "no buffer")?;
                map(buffer, CHECK_AT.at(disk::CLIENT_PAGES * 4096)).map_err(|_| "the buffer could not be mapped")?;
                *self.check.insert(buffer)
            }
        };
        disk::check(running, buffer, CHECK_AT.here());
        Ok(())
    }
}
