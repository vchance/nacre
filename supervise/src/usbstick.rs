//! What the root task decides about the stick on a port and about `xhci`'s
//! signals (`docs/design-usb.md` 6.5): what counts as a failure, when the
//! record of one is cleared, and which signal wins.
//!
//! A device's generation is new after every reset, so it says nothing of
//! whether the stick was taken out. The port's count of connections does. A
//! failure is counted against the connection, whatever ended the driver, and a
//! new connection starts with a clean record: a stick pulled out is never more
//! than one failure, which the next one does not inherit.

use crate::{Action, Spec, Supervisor};

/// Ends of the controller's driver with DMA faults at which a port is turned
/// off: few enough that the third device's turn comes before the driver's own
/// limit. With one stick, no other end of the driver in those ten minutes and
/// no device that comes back, all three ports are off before USB is.
pub const FAULTS: usize = 3;
/// How long one of them counts, as [`crate`]'s own window.
const FAULTS_NS: u64 = 600_000_000_000;

/// What follows a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// Another driver, no sooner than this.
    Retry(u64),
    /// The port is to be turned off. The record is clean again.
    TurnOff,
}

/// The record of the stick on one port.
pub struct Stick {
    policy: Supervisor<1>,
    /// The connection the record is of; `None`: the next one seen.
    connection: Option<u32>,
}

/// When the controller's driver ended with DMA faults, the latest last. One
/// record for the controller, whatever was bound: nothing that happens to a
/// device or its port clears it.
#[derive(Default)]
pub struct Faults {
    at: [u64; FAULTS],
}

/// A device whose port DMA faults can turn off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Device {
    /// The stick on this place.
    Stick(u32),
    /// The network adapter.
    Adapter,
    /// The named keyboard.
    Keyboard,
    /// The named mouse.
    Mouse,
}

/// Which of them had a session bound when the driver ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bound {
    /// A stick's driver was: the place of the last one bound, whichever is
    /// chosen by now.
    pub stick: Option<u32>,
    /// The network adapter was.
    pub adapter: bool,
    /// The keyboard was.
    pub keyboard: bool,
    /// The mouse was.
    pub mouse: bool,
}

impl Faults {
    /// The controller's driver ended with DMA faults. Nothing says whose
    /// transfer faulted, so from the [`FAULTS`]th end in ten minutes on, each
    /// turns one port off: the stick's, else the adapter's, else the mouse's,
    /// else the keyboard's, which is what a person has left to see and act
    /// with.
    pub fn ended(&mut self, now: u64, bound: Bound) -> Option<Device> {
        self.at.rotate_left(1);
        self.at[FAULTS - 1] = now.max(1);
        let oldest = self.at[0];
        if oldest == 0 || now.saturating_sub(oldest) >= FAULTS_NS {
            return None;
        }
        bound
            .stick
            .map(Device::Stick)
            .or(bound.adapter.then_some(Device::Adapter))
            .or(bound.mouse.then_some(Device::Mouse))
            .or(bound.keyboard.then_some(Device::Keyboard))
    }
}

fn policy() -> Option<Supervisor<1>> {
    Supervisor::new([Spec { max_instance: 0xfffe, depends_on: 0 }])
}

impl Stick {
    /// A clean record. `None` if there is no policy.
    pub fn new() -> Option<Stick> {
        Some(Stick { policy: policy()?, connection: None })
    }

    /// Its port is turned off: the record is clean again.
    pub fn clear(&mut self) {
        // It was made once from the same, so it can be made.
        if let Some(clean) = policy() {
            self.policy = clean;
        }
    }

    /// The stick listed now came on `connection`. `true`: it is another than
    /// the record's, which starts anew.
    pub fn listed(&mut self, connection: u32) -> bool {
        let new = self.connection.is_some_and(|c| c != connection);
        if new {
            self.clear();
        }
        self.connection = Some(connection);
        new
    }

    /// A new controller's driver counts connections from the start: the next
    /// one seen is taken for the one the record is of.
    pub fn new_instance(&mut self) {
        self.connection = None;
    }

    /// A driver is started.
    pub fn started(&mut self) {
        self.policy.started(0);
    }

    /// It serves.
    pub fn ready(&mut self, now: u64) {
        self.policy.ready(0, now);
    }

    /// The driver ended, did not start or could not serve.
    pub fn failed(&mut self, now: u64) -> Next {
        // `xhci` can end before the driver that follows a failure was started:
        // that is one more failure, not the limit.
        self.policy.started(0);
        if let Action::Restart { not_before_ns, .. } = self.policy.died(0, now)[0] {
            return Next::Retry(not_before_ns);
        }
        self.clear();
        Next::TurnOff
    }
}

/// The ports whose device's slot the controller would not disable, which ends
/// the controller's driver. They are counted against the port, and at
/// [`FAULTS`] in ten minutes the port is to be off: before the driver's own
/// limit, so that one device does not take USB away.
pub struct LostSlots {
    /// The times for each port, from 1 at place 0, the latest last.
    at: [[u64; FAULTS]; 64],
}

impl Default for LostSlots {
    fn default() -> Self {
        LostSlots::NEW
    }
}

impl LostSlots {
    /// Nothing lost. 1.5 KiB: a program with a small stack keeps it in a
    /// static.
    pub const NEW: LostSlots = LostSlots { at: [[0; FAULTS]; 64] };

    /// The driver ends for a slot of `port`. `true`: turn the port off; its
    /// record is clean again.
    pub fn lost(&mut self, port: u8, now: u64) -> bool {
        let Some(times) = usize::from(port).checked_sub(1).and_then(|at| self.at.get_mut(at)) else {
            return false;
        };
        times.rotate_left(1);
        times[FAULTS - 1] = now.max(1);
        let full = times[0] != 0 && now.saturating_sub(times[0]) < FAULTS_NS;
        if full {
            *times = [0; FAULTS];
        }
        full
    }
}

/// The signals of one instance of `xhci` that were taken and not yet acted on.
/// A wait takes every bit, so what is not looked at at once is kept here.
#[derive(Default)]
pub struct Signals {
    pending: u64,
}

impl Signals {
    /// Keeps what a wait returned.
    pub fn take(&mut self, bits: u64) {
        self.pending |= bits;
    }

    /// Whether any of `mask` has come, ever: for the bits that end the
    /// instance.
    pub fn has(&self, mask: u64) -> bool {
        self.pending & mask != 0
    }

    /// Whether any of `mask` has come since the last time this said so.
    pub fn consume(&mut self, mask: u64) -> bool {
        let had = self.has(mask);
        self.pending &= !mask;
        had
    }
}

/// The most sticks that are looked at to choose one: as many as `xhci` lists
/// devices.
pub const PLACES: usize = 16;

/// A stick in the list: its place (a controller's port, or a port of a hub as
/// one number) and the place's count of connections, which together say
/// whether it is the same one.
pub type Listed = (u32, u32);

/// The ports of hubs that are turned off, for the instances of the
/// controller's driver to come: it says which of its own ports are off, and
/// not which of a hub's.
#[derive(Default)]
pub struct OffPlaces {
    /// 0 for none.
    places: [u32; PLACES],
    /// Where the next goes when all are taken: the oldest is forgotten.
    next: usize,
}

impl OffPlaces {
    pub fn add(&mut self, place: u32) {
        if place == 0 || self.places.contains(&place) {
            return;
        }
        let at = match self.places.iter().position(|&p| p == 0) {
            Some(at) => at,
            None => {
                self.next = (self.next + 1) % PLACES;
                self.next
            }
        };
        self.places[at] = place;
    }

    /// The device at `place` is listed: the port is on again.
    pub fn listed(&mut self, place: u32) {
        for kept in &mut self.places {
            if *kept == place {
                *kept = 0;
            }
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.places.iter().copied().filter(|&p| p != 0)
    }
}

/// Which stick is served where any may be, and only one at a time
/// (`docs/design-one-kernel.md` 3.6): the one listed first, and one that cannot
/// be read makes way for one that waits. `there` is the sticks that may be
/// driven, in the list's order.
#[derive(Default)]
pub struct Choice {
    /// The sticks that made way, while they are listed.
    passed: [Option<Listed>; PLACES],
}

impl Choice {
    /// The list was read: a stick that is not there any more starts anew when
    /// it comes back.
    pub fn listed(&mut self, there: &[Listed]) {
        for place in &mut self.passed {
            if place.is_some_and(|stick| !there.contains(&stick)) {
                *place = None;
            }
        }
    }

    fn waits(&self, stick: Listed) -> bool {
        !self.passed.contains(&Some(stick))
    }

    /// The stick to drive: `current`, the one that was chosen last, while it
    /// is there and did not make way; else the first that did not; else, as all
    /// of them did, one is served so that it is said why it cannot be read.
    pub fn pick(&self, there: &[Listed], current: Option<Listed>) -> Option<Listed> {
        let current = current.filter(|stick| there.contains(stick));
        current
            .filter(|&stick| self.waits(stick))
            .or_else(|| there.iter().copied().find(|&stick| self.waits(stick)))
            .or(current)
            .or_else(|| there.first().copied())
    }

    /// `current` cannot be read. `true`: another waits that did not make way,
    /// and `current` now did; its driver is to be ended.
    pub fn make_way(&mut self, there: &[Listed], current: Listed) -> bool {
        if !there.iter().any(|&stick| stick != current && self.waits(stick)) {
            return false;
        }
        if self.waits(current)
            && let Some(place) = self.passed.iter_mut().find(|place| place.is_none())
        {
            *place = Some(current);
        }
        true
    }
}

/// How often a stick may be listed anew, by a rule of the controller's driver:
/// `most` times in `within`. It turns off a port that lists more, and resets
/// no stick more often: whoever wants it is told to wait.
#[derive(Clone, Copy)]
pub struct Often {
    pub most: usize,
    pub within: u64,
    /// What is kept free after a save, for a stick put in anew and for drivers
    /// that fail.
    pub spare: usize,
}

/// A save lists its stick anew twice: for `usbput`, and for `usbread` again.
const PER_SAVE: usize = 2;
/// Of all ports together. With more ports in turn the oldest are forgotten,
/// and only the driver's own rule is left.
const KEPT: usize = 64;

/// When sticks were listed, so that no save is begun that could turn its port
/// off (`docs/design-stick-write.md` 3).
pub struct Listings {
    /// Place and time, the oldest at `next`; place 0 for none.
    kept: [(u32, u64); KEPT],
    next: usize,
    /// The device listed last: place and generation.
    last: (u32, u32),
}

impl Default for Listings {
    fn default() -> Self {
        Listings { kept: [(0, 0); KEPT], next: 0, last: (0, 0) }
    }
}

impl Listings {
    /// The stick at `place` is the device `generation`.
    pub fn listed(&mut self, place: u32, generation: u32, now: u64) {
        if self.last != (place, generation) {
            self.last = (place, generation);
            self.kept[self.next] = (place, now);
            self.next = (self.next + 1) % KEPT;
        }
    }

    /// A new controller's driver may use a generation again.
    pub fn new_instance(&mut self) {
        self.last = (0, 0);
    }

    /// Until when no save may be begun at `place`; 0 if one may. The driver
    /// counts from a first listing on, this from now back, which is never less;
    /// and a stick is reset before it is listed for that.
    pub fn no_saves_before(&self, place: u32, often: Often, now: u64) -> u64 {
        let (newer, older) = self.kept.split_at(self.next);
        let counts = |&&(at, time): &&(u32, u64)| at == place && now.saturating_sub(time) < often.within;
        let count = older.iter().chain(newer).filter(counts).count();
        match (count + PER_SAVE + often.spare).checked_sub(often.most) {
            None | Some(0) => 0,
            // Once so many of the oldest count no more.
            Some(over) => {
                let last = older.iter().chain(newer).filter(counts).nth(over - 1);
                last.map_or(0, |&(_, time)| time.saturating_add(often.within))
            }
        }
    }
}

/// `usbread` makes way for `usbput`, which writes one file to its stick, and
/// takes its place again (`docs/design-stick-write.md`). A save is of one
/// stick **as it was put in**: another one, or the same one put in again, is
/// never what a driver that may write is started on.
#[derive(Default)]
pub struct Switch {
    state: Way,
    /// Since when the stick is not listed.
    missing: Option<u64>,
}

#[derive(Default, Clone, Copy)]
enum Way {
    #[default]
    Reading,
    /// `until`: by when `usbput` must run; `None` once it does.
    Writing { stick: Listed, until: Option<u64> },
    /// The save is over, and `usbread` is not back yet.
    Back { stick: Listed, until: u64 },
}

/// How long the two may take to change places. A caller waits as long.
pub const SWITCH_NS: u64 = 60_000_000_000;
/// A stick that is reset is out of the list until it answers again. As long as
/// one try of `xhci` takes: nothing is started meanwhile, and whatever comes in
/// its place has another connection.
const MISSING_NS: u64 = 10_000_000_000;

impl Switch {
    /// The `usbread` of `stick` makes way.
    pub fn begin(&mut self, stick: Listed, now: u64) {
        self.state = Way::Writing { stick, until: Some(now.saturating_add(SWITCH_NS)) };
        self.missing = None;
    }

    /// `usbput` is done.
    pub fn done(&mut self, now: u64) {
        if let Way::Writing { stick, .. } = self.state {
            self.state = Way::Back { stick, until: now.saturating_add(SWITCH_NS) };
            self.missing = None;
        }
    }

    /// Something failed: there is no save any more.
    pub fn cancel(&mut self) {
        *self = Switch::default();
    }

    /// The program beside the driver runs.
    pub fn served(&mut self) {
        match &mut self.state {
            Way::Writing { until, .. } => *until = None,
            Way::Back { .. } => self.cancel(),
            Way::Reading => {}
        }
    }

    /// The one stick a driver may be started on for the save; `None` while
    /// there is no save, when any may be read.
    pub fn only(&self) -> Option<Listed> {
        match self.state {
            Way::Writing { stick, .. } => Some(stick),
            _ => None,
        }
    }

    /// The stick that is waited for, there and back, whatever else is put in:
    /// after a save it is the one that is read, though it leaves the list for
    /// a moment.
    pub fn awaited(&self) -> Option<Listed> {
        match self.state {
            Way::Reading => None,
            Way::Writing { stick, .. } | Way::Back { stick, .. } => Some(stick),
        }
    }

    /// Whether the shell is told to ask again, while neither program runs.
    pub fn switching(&self) -> bool {
        !matches!(self.state, Way::Reading)
    }

    /// Looks at the sticks that are `there`: a save whose stick has left, or
    /// that takes too long, is none any more.
    pub fn look(&mut self, there: &[Listed], now: u64) {
        let (stick, until) = match self.state {
            Way::Reading => return,
            Way::Writing { stick, until } => (stick, until),
            Way::Back { stick, until } => (stick, Some(until)),
        };
        if there.contains(&stick) {
            self.missing = None;
        } else if there.iter().any(|other| other.0 == stick.0)
            || now.saturating_sub(*self.missing.get_or_insert(now)) >= MISSING_NS
        {
            return self.cancel();
        }
        if until.is_some_and(|until| now >= until) {
            self.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MS;

    fn off(next: Next) -> bool {
        next == Next::TurnOff
    }

    #[test]
    fn a_stick_that_is_reset_keeps_its_record_and_the_port_goes_off() {
        let mut stick = Stick::new().unwrap();
        let mut now = 1;
        let mut failures = 0;
        loop {
            // The same connection under one name after another.
            assert!(!stick.listed(7));
            stick.started();
            stick.ready(now);
            now += 5_000 * MS;
            failures += 1;
            if off(stick.failed(now)) {
                break;
            }
            assert!(failures < 20);
        }
        assert_eq!(failures, crate::MAX_RESTARTS + 1);
    }

    #[test]
    fn a_new_connection_starts_clean() {
        let mut stick = Stick::new().unwrap();
        for connection in 0..50 {
            stick.listed(connection);
            assert!(!off(stick.failed(u64::from(connection) * MS + 1)), "{connection}");
        }
    }

    #[test]
    fn a_new_instance_takes_the_first_it_sees_for_the_same() {
        let mut stick = Stick::new().unwrap();
        stick.listed(9);
        stick.new_instance();
        assert!(!stick.listed(1));
        assert!(stick.listed(2));
    }

    const OFTEN: Often = Often { most: 30, within: 600_000 * MS, spare: 4 };
    const RESETS: Often = Often { most: 5, within: 60_000 * MS, spare: 0 };

    /// The rule of `xhci/src/bus/mod.rs`, `listing`: whether the port is off.
    #[derive(Default)]
    struct Port(usize, u64);

    impl Port {
        fn listing(&mut self, now: u64) -> bool {
            if self.0 == 0 || now - self.1 >= OFTEN.within {
                *self = Port(0, now);
            }
            self.0 += 1;
            self.0 > OFTEN.most
        }
    }

    #[test]
    fn no_save_turns_the_port_off_and_one_more_stick_may_come() {
        for pause in [0, 1, 7_000, 24_000, 40_000, 49_999, 60_000, 299_000] {
            let (mut listings, mut port, mut now, mut generation) = (Listings::default(), Port::default(), 5, 0);
            let mut list = |listings: &mut Listings, now| {
                generation += 1;
                listings.listed(2, generation, now);
                // Seen again and again, it counts once.
                listings.listed(2, generation, now + 1);
                port.listing(now)
            };
            assert!(!list(&mut listings, now));
            let (mut saves, mut first) = (0, 0);
            for _ in 0..100 {
                let closed = listings.no_saves_before(2, OFTEN, now);
                if closed > 0 {
                    // To the nanosecond, and then it may.
                    assert!(closed > now && closed <= now + OFTEN.within);
                    assert!(listings.no_saves_before(2, OFTEN, closed - 1) > 0);
                    assert_eq!(listings.no_saves_before(2, OFTEN, closed), 0);
                    first = if first == 0 { saves } else { first };
                    now = closed;
                }
                for _ in 0..PER_SAVE {
                    assert!(!list(&mut listings, now), "pause {pause}: off after {saves} saves");
                }
                saves += 1;
                now += pause * MS;
            }
            // Without a pause: 1 + 2 * 12 = 25 listings, and 2 + 4 more are over 30.
            assert!(pause > 0 || first == 12, "{first}");
            // Whenever a save was begun, so many more would have been taken.
            let end = now;
            assert!((0..OFTEN.spare).all(|_| !list(&mut listings, end)), "pause {pause}");
        }
    }

    /// The other rule there, `open`: a reset is refused while the last five are
    /// all of the last minute. A stick is reset first and listed some time after.
    #[test]
    fn no_save_waits_for_a_reset() {
        for (pause, late) in [(0, 0), (0, 900), (1, 3_000), (9_000, 200), (14_000, 0), (29_999, 1), (31_000, 1)] {
            let (mut listings, mut resets, mut now) = (Listings::default(), [0u64; 5], 5);
            let mut generation = 1;
            listings.listed(2, generation, now);
            let mut quick = 0;
            for save in 0..50 {
                let closed = listings.no_saves_before(2, RESETS, now);
                assert!(closed <= now + RESETS.within);
                if closed > 0 {
                    quick = if quick == 0 { save } else { quick };
                    now = closed;
                    assert_eq!(listings.no_saves_before(2, RESETS, now), 0);
                }
                for _ in 0..PER_SAVE {
                    assert!(resets[0] == 0 || now - resets[0] >= RESETS.within, "pause {pause}: save {save} waits");
                    resets.rotate_left(1);
                    resets[4] = now;
                    now += late * MS;
                    generation += 1;
                    listings.listed(2, generation, now);
                }
                now += pause * MS;
            }
            // Two at once, also right after the stick was put in.
            assert!(pause > 0 || quick == 2, "{quick}");
        }
    }

    #[test]
    fn listings_of_another_port_or_long_ago_do_not_count() {
        let mut listings = Listings::default();
        for n in 1..=24 {
            listings.listed(2, n, u64::from(n));
        }
        assert_eq!(listings.no_saves_before(2, OFTEN, 100), 0);
        listings.listed(2, 25, 25);
        assert_eq!(listings.no_saves_before(2, OFTEN, 100), 1 + OFTEN.within);
        assert_eq!(listings.no_saves_before(3, OFTEN, 100), 0);
        // The same number from a new instance is another listing.
        listings.new_instance();
        listings.listed(2, 25, 26);
        assert_eq!(listings.no_saves_before(2, OFTEN, 100), 2 + OFTEN.within);
        assert_eq!(listings.no_saves_before(2, OFTEN, 26 + OFTEN.within), 0);
    }

    const ALL: Bound = Bound { stick: Some(2), adapter: true, keyboard: true, mouse: false };
    const STICK: Option<Device> = Some(Device::Stick(2));

    #[test]
    fn every_port_is_off_in_turn_before_the_controllers_driver_is_given_up() {
        let (mut faults, mut xhci) = (Faults::default(), policy().unwrap());
        let mut bound = ALL;
        let turns = [None, None, STICK, Some(Device::Adapter), Some(Device::Keyboard)];
        for (death, turn) in (1u64..).zip(turns) {
            let now = death * 5_000 * MS;
            xhci.started(0);
            assert!(matches!(xhci.died(0, now)[0], Action::Restart { .. }), "xhci was given up at death {death}");
            assert_eq!(faults.ended(now, bound), turn, "death {death}");
            match turn {
                Some(Device::Stick(_)) => bound.stick = None,
                Some(Device::Adapter) => bound.adapter = false,
                Some(Device::Keyboard) => bound.keyboard = false,
                Some(Device::Mouse) => bound.mouse = false,
                None => {}
            }
        }
    }

    #[test]
    fn the_third_turns_off_the_first_of_those_bound() {
        for n in 0..8 {
            let bound = Bound { stick: (n & 1 != 0).then_some(2), adapter: n & 2 != 0, keyboard: n & 4 != 0, mouse: false };
            let first = if bound.stick.is_some() {
                STICK
            } else if bound.adapter {
                Some(Device::Adapter)
            } else {
                bound.keyboard.then_some(Device::Keyboard)
            };
            let mut faults = Faults::default();
            // Two are none's, whoever is bound.
            assert_eq!(faults.ended(MS, bound), None);
            assert_eq!(faults.ended(2 * MS, bound), None);
            assert_eq!(faults.ended(3 * MS, bound), first, "{bound:?}");
        }
    }

    #[test]
    fn faults_count_whoever_was_bound_and_a_device_bound_later_goes_at_the_next() {
        let mut faults = Faults::default();
        for n in 1..=3 {
            assert_eq!(faults.ended(n * MS, Bound::default()), None);
        }
        // Put in, or back in, after that: at its first, in the same order.
        assert_eq!(faults.ended(4 * MS, Bound { keyboard: true, ..Bound::default() }), Some(Device::Keyboard));
        // The stick's place is the one that was bound.
        assert_eq!(faults.ended(5 * MS, Bound { stick: Some(9), ..ALL }), Some(Device::Stick(9)));
        assert_eq!(faults.ended(6 * MS, Bound { stick: None, ..ALL }), Some(Device::Adapter));
        // The mouse goes before the keyboard, which the person has left.
        let hands = Bound { keyboard: true, mouse: true, ..Bound::default() };
        assert_eq!(faults.ended(7 * MS, hands), Some(Device::Mouse));
    }

    #[test]
    fn a_fault_counts_for_ten_minutes() {
        let mut faults = Faults::default();
        assert_eq!(faults.ended(1, ALL), None);
        assert_eq!(faults.ended(2, ALL), None);
        // The first is ten minutes old: this is the second of its ten.
        assert_eq!(faults.ended(FAULTS_NS + 1, ALL), None);
        let mut faults = Faults::default();
        assert_eq!(faults.ended(1, ALL), None);
        assert_eq!(faults.ended(2, ALL), None);
        assert_eq!(faults.ended(FAULTS_NS, ALL), STICK);
        // And long after, one is one again.
        assert_eq!(faults.ended(3 * FAULTS_NS, ALL), None);
    }

    #[test]
    fn a_port_is_off_at_the_third_slot_lost_before_the_driver_is_given_up() {
        let (mut xhci, mut lost) = (policy().unwrap(), LostSlots::default());
        for n in 1..=FAULTS as u64 {
            let now = n * 5_000 * MS;
            // Another port's are its own.
            assert!(!lost.lost(9, now));
            lost.at[8] = [0; FAULTS];
            assert_eq!(lost.lost(2, now), n == FAULTS as u64);
            assert!(matches!(xhci.died(0, now)[0], Action::Restart { .. }));
            xhci.started(0);
        }
        assert!(!lost.lost(2, 20_000 * MS), "clean after it was turned off");
    }

    #[test]
    fn slots_lost_long_apart_are_not_added_up_and_no_port_is_none() {
        let mut lost = LostSlots::default();
        for n in 0..10 {
            assert!(!lost.lost(1, n * FAULTS_NS + 1));
        }
        assert!(!lost.lost(0, 1) && !lost.lost(65, 1));
    }

    #[test]
    fn a_signal_that_is_not_looked_at_is_not_lost() {
        let mut signals = Signals::default();
        signals.take(0b101);
        assert!(signals.consume(0b001));
        assert!(!signals.consume(0b001));
        signals.take(0b010);
        assert!(signals.has(0b100));
        assert!(signals.has(0b100));
    }

    #[test]
    fn a_hubs_port_that_is_off_is_told_apart_by_its_whole_path() {
        let mut off = OffPlaces::default();
        // Port 1 of the hub on port 6, port 2 of it, and port 1 of another.
        let (first, second, third) = (0x106, 0x206, 0x105);
        off.add(first);
        off.add(first);
        off.add(second);
        assert!(off.iter().eq([first, second]));
        off.listed(third);
        off.listed(0x6);
        assert!(off.iter().eq([first, second]));
        off.listed(first);
        assert!(off.iter().eq([second]));
        off.add(third);
        assert!(off.iter().eq([third, second]));
        for n in 0..2 * PLACES as u32 {
            off.add(0x1000 + n);
        }
        assert_eq!(off.iter().count(), PLACES);
        assert!(off.iter().any(|p| p == 0x1000 + 2 * PLACES as u32 - 1));
    }

    #[test]
    fn sticks_behind_one_hub_are_told_apart() {
        let mut choice = Choice::default();
        let two = [(0x106, 1), (0x206, 1)];
        assert!(choice.make_way(&two, two[0]));
        assert_eq!(choice.pick(&two, Some(two[0])), Some(two[1]));
    }

    #[test]
    fn the_first_stick_is_served_and_stays() {
        let choice = Choice::default();
        assert_eq!(choice.pick(&[], None), None);
        assert_eq!(choice.pick(&[(2, 1), (1, 1)], None), Some((2, 1)));
        // One that was chosen stays, though another is listed before it now.
        assert_eq!(choice.pick(&[(1, 1), (2, 1)], Some((2, 1))), Some((2, 1)));
        // Taken out, or another on its port: the first of what is there.
        assert_eq!(choice.pick(&[(1, 1)], Some((2, 1))), Some((1, 1)));
        assert_eq!(choice.pick(&[(1, 1), (2, 2)], Some((2, 1))), Some((1, 1)));
    }

    #[test]
    fn a_stick_that_cannot_be_read_makes_way_for_one_that_waits() {
        let mut choice = Choice::default();
        // None waits: it is kept, so that it is said why.
        assert!(!choice.make_way(&[(1, 1)], (1, 1)));
        let both = [(1, 1), (2, 1)];
        assert!(choice.make_way(&both, (1, 1)));
        assert_eq!(choice.pick(&both, Some((1, 1))), Some((2, 1)));
        // The other cannot be read either: none is left to make way for.
        assert!(!choice.make_way(&both, (2, 1)));
        assert_eq!(choice.pick(&both, Some((2, 1))), Some((2, 1)));
        // It leaves: the first is served again, and a third would take its place.
        choice.listed(&[(1, 1)]);
        assert_eq!(choice.pick(&[(1, 1)], Some((2, 1))), Some((1, 1)));
        assert!(!choice.make_way(&[(1, 1)], (1, 1)));
        assert!(choice.make_way(&[(1, 1), (3, 1)], (1, 1)));
        assert_eq!(choice.pick(&[(1, 1), (3, 1)], Some((1, 1))), Some((3, 1)));
    }

    #[test]
    fn a_stick_put_back_starts_anew() {
        let mut choice = Choice::default();
        assert!(choice.make_way(&[(1, 1), (2, 1)], (1, 1)));
        choice.listed(&[(2, 1)]);
        assert_eq!(choice.pick(&[(1, 1), (2, 1)], None), Some((1, 1)));
    }

    #[test]
    fn where_all_made_way_the_one_chosen_last_stays() {
        let mut choice = Choice::default();
        let three = [(1, 1), (2, 1), (3, 1)];
        assert!(choice.make_way(&three, (1, 1)));
        assert!(choice.make_way(&three, (2, 1)));
        choice.listed(&three[..2]);
        assert_eq!(choice.pick(&three[..2], Some((2, 1))), Some((2, 1)));
        assert_eq!(choice.pick(&three[..2], Some((3, 1))), Some((1, 1)));
    }

    const MINE: Listed = (3, 7);

    #[test]
    fn a_save_goes_there_and_back() {
        let mut switch = Switch::default();
        assert!(switch.only().is_none() && !switch.switching());
        // Nothing begins by itself.
        switch.done(5);
        switch.served();
        switch.look(&[], 5);
        assert!(switch.only().is_none() && !switch.switching());
        switch.begin(MINE, 10);
        switch.look(&[(1, 1), MINE], 11);
        assert!(switch.only() == Some(MINE) && switch.switching());
        switch.served();
        // It may write as long as it runs: the time limit is not this one's.
        switch.look(&[MINE], 10 + 100 * SWITCH_NS);
        assert_eq!((switch.only(), switch.awaited()), (Some(MINE), Some(MINE)));
        switch.done(20);
        // It is waited for while it is reset, whoever else is there, and not
        // written.
        switch.look(&[(1, 1)], 21);
        assert!(switch.only().is_none() && switch.awaited() == Some(MINE) && switch.switching());
        switch.look(&[(1, 1), MINE], 22);
        switch.served();
        assert!(switch.awaited().is_none() && !switch.switching());
        // But not for ever.
        switch.begin(MINE, 30);
        switch.done(40);
        switch.look(&[(1, 1)], 41);
        switch.look(&[(1, 1)], 40 + MISSING_NS);
        assert_eq!(switch.awaited(), Some(MINE));
        switch.look(&[(1, 1)], 41 + MISSING_NS);
        assert!(switch.awaited().is_none() && !switch.switching());
    }

    #[test]
    fn a_save_is_of_one_connection() {
        for running in [false, true] {
            let mut switch = Switch::default();
            switch.begin(MINE, 10);
            if running {
                switch.served();
            }
            // Put in again, or another in its place: at once.
            switch.look(&[(3, 8), (4, 7)], 11);
            assert!(switch.only().is_none() && !switch.switching());
            // Another port's is no reason, a stick that stays away is.
            switch.begin(MINE, 10);
            switch.look(&[(4, 7)], 11);
            assert_eq!(switch.only(), Some(MINE));
            switch.look(&[MINE], 12);
            switch.look(&[], 12 + MISSING_NS);
            assert_eq!(switch.only(), Some(MINE));
            switch.look(&[], 12 + 2 * MISSING_NS);
            assert!(switch.only().is_none() && !switch.switching());
        }
    }

    #[test]
    fn a_switch_does_not_take_for_ever() {
        let mut switch = Switch::default();
        switch.begin(MINE, 0);
        switch.look(&[MINE], SWITCH_NS - 1);
        assert_eq!(switch.only(), Some(MINE));
        switch.look(&[MINE], SWITCH_NS);
        assert!(!switch.switching());
        switch.begin(MINE, 0);
        switch.done(5);
        switch.look(&[MINE], 5 + SWITCH_NS);
        assert!(!switch.switching());
        // One that failed is not taken up again.
        switch.begin(MINE, 0);
        switch.cancel();
        switch.served();
        assert!(switch.only().is_none() && !switch.switching());
    }
}
