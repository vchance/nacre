//! The restart policy of the supervisor (design-restart note, sections 6.2
//! and 7). A pure state machine: no clock (time is a parameter, in
//! nanoseconds), no system calls, no allocation, no panics.
//!
//! The caller reports three events per service: [`Supervisor::died`] (the
//! domain ended; the caller has already destroyed its budget and revoked its
//! instance node), [`Supervisor::started`] (the caller spawned what the last
//! [`Action::Restart`] asked for) and [`Supervisor::ready`] (the readiness bit
//! came up). `died` returns a [`Plan`], one [`Action`] per service.
//!
//! Rules:
//! * Backoff of an own restart: 0 for the first, then 100 ms doubling to 10 s.
//!   Ready and up for 60 s before the next death resets it.
//! * Give up when a service dies of its own fault with 5 restarts already
//!   made in the last 10 minutes (sliding). Giving up tells the caller to
//!   close the endpoint ([`Action::GiveUp`]); dependants of a service that
//!   gave up give up too.
//! * A service that died restarts together with every transitive dependant
//!   that is running. Those restarts start at once and do not count against
//!   the dependant's own limit or backoff.
//! * Instance numbers are monotonic per service, start at 0 for the boot
//!   instance, and a restart that would exceed the service's width gives up.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod adapter;
pub mod netkill;
#[cfg(any(test, feature = "crash-names"))]
pub mod netcrash;
pub mod off;
pub mod strand;
pub mod usbstick;
pub mod usbtest;

/// One millisecond, in nanoseconds.
pub const MS: u64 = 1_000_000;
/// First non-zero backoff.
pub const BACKOFF_BASE_NS: u64 = 100 * MS;
/// Backoff ceiling.
pub const BACKOFF_MAX_NS: u64 = 10_000 * MS;
/// Up this long after ready resets the backoff.
pub const HEALTHY_NS: u64 = 60_000 * MS;
/// Length of the sliding window of the restart limit.
pub const WINDOW_NS: u64 = 600_000 * MS;
/// Own restarts allowed within one window; the next death (the sixth, in a window) gives up: `x86-full-pearl-crash` ends `xhci` four times, and a run
/// of six rounds was given up at the sixth end.
pub const MAX_RESTARTS: usize = 5;

/// Starts of one driver, one after the other, that never serve (a start that
/// fails, or one that does not serve in time) before the caller gives the
/// pair up. The policy's own limit ([`MAX_RESTARTS`] in [`WINDOW_NS`]) does not
/// bound this: it counts the deaths it is told of in a window, and a driver that
/// is started again and again, each time found not to serve after most of a
/// window, is told of once per start and sees the early ones leave the window.
pub const MAX_FAILED_STARTS: u32 = 5;

/// Whether `failed` starts in a row, none of which served, are the most there
/// are to be.
pub const fn starts_exhausted(failed: u32) -> bool {
    failed >= MAX_FAILED_STARTS
}
/// Most services one supervisor tracks.
pub const MAX_SERVICES: usize = 32;

/// Instance width of `files` (R1): the badge field.
pub const FILES_MAX_INSTANCE: u32 = (1 << 20) - 1;
/// Instance width of `net` (R1): bits 40..59 of the grant generation.
pub const NET_MAX_INSTANCE: u32 = (1 << 19) - 1;

/// The backoff before the restart that follows `level` earlier own restarts
/// without a healthy period in between: 0, 100 ms, 200 ms, ... capped.
pub const fn backoff_ns(level: u32) -> u64 {
    if level == 0 {
        return 0;
    }
    let shift = if level - 1 > 7 { 7 } else { level - 1 };
    let d = BACKOFF_BASE_NS << shift;
    if d > BACKOFF_MAX_NS { BACKOFF_MAX_NS } else { d }
}

/// What one service is, fixed at boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spec {
    /// Largest instance number its layout holds.
    pub max_instance: u32,
    /// Bit `i` set: this service depends on service `i`. Bits at or above
    /// the service count, and the service's own bit, are ignored.
    pub depends_on: u32,
}

/// Why a service was given up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GiveUpReason {
    /// Too many own restarts in the window.
    Limit,
    /// The next instance number does not fit its field.
    InstanceSpace,
    /// A service it depends on gave up.
    Dependency,
}

/// What the caller does for one service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Nothing: unaffected, already backing off, or already given up.
    None,
    /// Spawn a new instance numbered `instance` once time `not_before_ns` is
    /// reached, then call [`Supervisor::started`]. `counted`: it is an own
    /// restart (false for a cascade).
    Restart {
        /// The new instance number.
        instance: u32,
        /// Earliest time to spawn.
        not_before_ns: u64,
        /// Counted against the service's own limit.
        counted: bool,
    },
    /// Do not restart this service: keep its process and rebuild its link to
    /// `dependency`, which died (or was restarted in a cascade) and is being
    /// restarted. Only for a running dependant whose one restarted dependency
    /// is an edge marked with [`Supervisor::set_rewirable`] (with two
    /// restarted dependencies it restarts instead). The caller issues the
    /// rewire once `dependency`'s new instance serves (and its old budget is
    /// destroyed), then reports [`Supervisor::rewired`]; if it fails or times
    /// out it calls [`Supervisor::rewire_failed`], which gives the cascade.
    /// If `dependency` (or another) restarts again before that, the dependant
    /// is told to rewire again: the earlier rewire is superseded, and one
    /// report settles both. Not counted against the dependant's own limit or
    /// backoff, and the dependant's own dependants are not touched.
    Rewire {
        /// The service whose restart the dependant is to rewire to.
        dependency: usize,
    },
    /// Give up for good: close the endpoint (delete its `RECEIVE` copy), never
    /// start it again this boot.
    GiveUp(GiveUpReason),
}

/// One action per service, indexed by service number.
pub type Plan<const N: usize> = [Action; N];

/// Where a service is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Running `instance`; `ready_at_ns` once it signalled ready.
    Running {
        /// Current instance.
        instance: u32,
        /// When it became ready, if it has.
        ready_at_ns: Option<u64>,
    },
    /// Dead; `instance` is to be spawned at `not_before_ns`.
    BackingOff {
        /// Instance to spawn.
        instance: u32,
        /// Earliest spawn time.
        not_before_ns: u64,
    },
    /// Given up.
    GivenUp,
}

#[derive(Clone, Copy)]
struct Slot {
    spec: Spec,
    state: State,
    /// Own restarts since the last healthy period.
    level: u32,
    /// Times of the last own restarts (ring).
    recent: [Option<u64>; MAX_RESTARTS],
    next: usize,
    /// Highest instance number handed out.
    last_instance: u32,
    /// Bit `i` set: on a restart of service `i` this one is rewired, not
    /// restarted ([`Supervisor::set_rewirable`]).
    rewirable: u32,
    /// The running instance a [`Action::Rewire`] was issued for and that has
    /// neither been reported done ([`Supervisor::rewired`]) nor failed.
    rewire_pending: Option<u32>,
}

/// The policy for `N` services (at most [`MAX_SERVICES`]).
#[derive(Clone, Debug)]
pub struct Supervisor<const N: usize> {
    slots: [Slot; N],
}

impl core::fmt::Debug for Slot {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Slot").field("state", &self.state).field("level", &self.level).finish()
    }
}

impl<const N: usize> Supervisor<N> {
    /// All services running instance 0 (not yet ready). `None` if `N` is
    /// over [`MAX_SERVICES`].
    pub fn new(specs: [Spec; N]) -> Option<Self> {
        Self::new_at(specs, 0)
    }

    /// As [`Supervisor::new`], with every service running instance `first`:
    /// for a supervisor that takes over services after an earlier start
    /// already used the numbers below it (`None` if `first` does not fit a
    /// service's width).
    pub fn new_at(specs: [Spec; N], first: u32) -> Option<Self> {
        if N > MAX_SERVICES || specs.iter().any(|s| first > s.max_instance || first == u32::MAX) {
            return None;
        }
        let slots = specs.map(|spec| Slot {
            spec,
            state: State::Running { instance: first, ready_at_ns: None },
            level: 0,
            recent: [None; MAX_RESTARTS],
            next: 0,
            last_instance: first,
            rewirable: 0,
            rewire_pending: None,
        });
        Some(Self { slots })
    }

    /// As [`Supervisor::new_at`], with a first instance for each service:
    /// the storage supervisor starts with the driver at its boot instance
    /// and `files` at the one that follows its first start
    /// (`docs/restart-r5.md`). `None` if one does not fit its service's width.
    pub fn new_firsts(specs: [Spec; N], firsts: [u32; N]) -> Option<Self> {
        if N > MAX_SERVICES || specs.iter().zip(firsts).any(|(s, first)| first > s.max_instance || first == u32::MAX) {
            return None;
        }
        let mut slots = Self::new_at(specs, 0)?.slots;
        for (slot, first) in slots.iter_mut().zip(firsts) {
            slot.state = State::Running { instance: first, ready_at_ns: None };
            slot.last_instance = first;
        }
        Some(Self { slots })
    }

    /// Marks the edge `dependant` -> `dependency` rewirable: when
    /// `dependency` restarts, a running `dependant` gets [`Action::Rewire`]
    /// and is not restarted. Ignored unless `dependant` declares the
    /// dependency in its [`Spec`]. The default is the cascade.
    pub fn set_rewirable(&mut self, dependant: usize, dependency: usize) {
        if dependency < N && dependant != dependency {
            if let Some(s) = self.slots.get_mut(dependant) {
                if s.spec.depends_on & (1 << dependency) != 0 {
                    s.rewirable |= 1 << dependency;
                }
            }
        }
    }

    /// The state of service `id`, `None` if out of range.
    pub fn state(&self, id: usize) -> Option<State> {
        self.slots.get(id).map(|s| s.state)
    }

    /// Transitive dependants of `id` (not `id`), as a bit mask.
    fn dependants(&self, id: usize) -> u32 {
        let mut set = 1u32 << id;
        loop {
            let mut grown = set;
            for (i, s) in self.slots.iter().enumerate() {
                if s.spec.depends_on & set != 0 {
                    grown |= 1 << i;
                }
            }
            if grown == set {
                return set & !(1 << id);
            }
            set = grown;
        }
    }

    /// Give `id` and its dependants up, recording the action of each that
    /// was not already given up.
    fn give_up(&mut self, id: usize, reason: GiveUpReason, plan: &mut Plan<N>) {
        let mut set = self.dependants(id);
        plan[id] = Action::GiveUp(reason);
        self.slots[id].state = State::GivenUp;
        for i in 0..N {
            if set & 1 != 0 && i != id && self.slots[i].state != State::GivenUp {
                self.slots[i].state = State::GivenUp;
                plan[i] = Action::GiveUp(GiveUpReason::Dependency);
            }
            set >>= 1;
        }
    }

    /// The running instance of `id` died of its own fault at `now_ns` (the
    /// caller has destroyed its budget and revoked its instance node).
    /// Ignored (all `None`) unless `id` is running.
    pub fn died(&mut self, id: usize, now_ns: u64) -> Plan<N> {
        let mut plan = [Action::None; N];
        let Some(slot) = self.slots.get(id) else { return plan };
        let State::Running { instance, ready_at_ns } = slot.state else { return plan };
        let slot = &mut self.slots[id];
        if let Some(r) = ready_at_ns {
            if now_ns.saturating_sub(r) >= HEALTHY_NS {
                slot.level = 0;
            }
        }
        let in_window = slot.recent.iter().flatten().filter(|&&t| now_ns.saturating_sub(t) < WINDOW_NS).count();
        if in_window >= MAX_RESTARTS {
            self.give_up(id, GiveUpReason::Limit, &mut plan);
            return plan;
        }
        let next = instance.max(slot.last_instance).saturating_add(1);
        if next > slot.spec.max_instance || next == u32::MAX {
            self.give_up(id, GiveUpReason::InstanceSpace, &mut plan);
            return plan;
        }
        let not_before_ns = now_ns.saturating_add(backoff_ns(slot.level));
        slot.level = slot.level.saturating_add(1);
        slot.recent[slot.next] = Some(now_ns);
        slot.next = (slot.next + 1) % MAX_RESTARTS;
        slot.last_instance = next;
        slot.rewire_pending = None;
        slot.state = State::BackingOff { instance: next, not_before_ns };
        plan[id] = Action::Restart { instance: next, not_before_ns, counted: true };

        self.cascade(id, now_ns, &mut plan);
        plan
    }

    /// Restarts `i` as a cascade does: uncounted, at once, its rewire (if one
    /// was outstanding) void. Gives it up if its instance space is spent.
    fn cascade_restart(&mut self, i: usize, now_ns: u64, plan: &mut Plan<N>) {
        let s = &mut self.slots[i];
        let State::Running { instance, .. } = s.state else { return };
        s.rewire_pending = None;
        let next = instance.max(s.last_instance).saturating_add(1);
        if next > s.spec.max_instance || next == u32::MAX {
            self.give_up(i, GiveUpReason::InstanceSpace, plan);
            return;
        }
        s.last_instance = next;
        s.state = State::BackingOff { instance: next, not_before_ns: now_ns };
        plan[i] = Action::Restart { instance: next, not_before_ns: now_ns, counted: false };
    }

    /// Restarts (uncounted) the running transitive dependants of `id`, which
    /// is being restarted, except that a dependant whose only restarted
    /// dependency is a rewirable edge is told to [`Action::Rewire`] and stops
    /// the cascade there: its own dependants keep running. A dependant that
    /// is already awaiting a rewire is told again (the earlier one is
    /// superseded). A dependant with two restarted dependencies, or in a
    /// dependency cycle, restarts: every running transitive dependant gets
    /// exactly one of `Restart`, `Rewire` or `GiveUp`, or is left running
    /// because everything it depends on that restarts is rewired.
    fn cascade(&mut self, id: usize, now_ns: u64, plan: &mut Plan<N>) {
        let set = self.dependants(id);
        // `id` and the cascaded ones, whether or not they were running.
        let mut restarting = 1u32 << id;
        // Rewired, or depending only on rewired ones: untouched.
        let mut kept = 0u32;
        loop {
            let mut progressed = false;
            for i in 0..N {
                if set & (1 << i) == 0 || restarting & (1 << i) != 0 || kept & (1 << i) != 0 {
                    continue;
                }
                let s = &self.slots[i];
                let depends = s.spec.depends_on & !(1 << i);
                // Only once every dependency in the set is decided.
                if depends & set & !restarting & !kept != 0 {
                    continue;
                }
                progressed = true;
                let State::Running { instance, .. } = s.state else {
                    // Not running (backing off, given up): nothing to do for
                    // it, but what depends on it still restarts, as ever.
                    restarting |= 1 << i;
                    continue;
                };
                let hit = depends & restarting;
                if hit == 0 {
                    kept |= 1 << i;
                } else if hit.count_ones() == 1 && hit & !s.rewirable == 0 {
                    plan[i] = Action::Rewire { dependency: hit.trailing_zeros() as usize };
                    self.slots[i].rewire_pending = Some(instance);
                    kept |= 1 << i;
                } else {
                    self.cascade_restart(i, now_ns, plan);
                    restarting |= 1 << i;
                }
            }
            if !progressed {
                break;
            }
        }
        // A dependency cycle that `id` does not belong to waits for itself
        // above: it restarts, as before rewiring existed.
        for i in 0..N {
            if set & !restarting & !kept & (1 << i) != 0 {
                self.cascade_restart(i, now_ns, plan);
            }
        }
    }

    /// The rewire of `dependant` (an [`Action::Rewire`] of the last plan)
    /// succeeded: nothing is outstanding any more.
    pub fn rewired(&mut self, dependant: usize) {
        if let Some(s) = self.slots.get_mut(dependant) {
            s.rewire_pending = None;
        }
    }

    /// The rewire of `dependant` was refused, failed or ran out of time:
    /// restart it as the cascade does, uncounted and at once, with its own
    /// running dependants. All `None` unless `dependant` is running the
    /// instance an outstanding [`Action::Rewire`] was told of (so a late
    /// timeout after it died, restarted, or was rewired, does nothing).
    pub fn rewire_failed(&mut self, dependant: usize, now_ns: u64) -> Plan<N> {
        let mut plan = [Action::None; N];
        let Some(s) = self.slots.get(dependant) else { return plan };
        match (s.state, s.rewire_pending) {
            (State::Running { instance, .. }, Some(pending)) if instance == pending => {}
            _ => return plan,
        }
        self.cascade_restart(dependant, now_ns, &mut plan);
        self.cascade(dependant, now_ns, &mut plan);
        plan
    }

    /// Restarts a running `id` for a reason that is not its fault: as a
    /// cascade does, uncounted, at once, with its running dependants. A
    /// rewire it was awaiting is void. All `None` unless `id` is running.
    pub fn restart(&mut self, id: usize, now_ns: u64) -> Plan<N> {
        let mut plan = [Action::None; N];
        let Some(State::Running { .. }) = self.state(id) else { return plan };
        self.cascade_restart(id, now_ns, &mut plan);
        self.cascade(id, now_ns, &mut plan);
        plan
    }

    /// The caller spawned the pending instance of `id`.
    pub fn started(&mut self, id: usize) {
        if let Some(s) = self.slots.get_mut(id) {
            if let State::BackingOff { instance, .. } = s.state {
                s.state = State::Running { instance, ready_at_ns: None };
            }
        }
    }

    /// The running instance of `id` signalled ready at `now_ns`.
    pub fn ready(&mut self, id: usize, now_ns: u64) {
        if let Some(s) = self.slots.get_mut(id) {
            if let State::Running { instance, ready_at_ns: None } = s.state {
                s.state = State::Running { instance, ready_at_ns: Some(now_ns) };
            }
        }
    }
}

/// A one-way flag: once set it stays set. The supervisor of a drive keeps one
/// for the write gate (`docs/design-restart.md` 5.3): when an instance of the
/// driver reports that it takes no writes, every later instance of the boot is
/// started read-only, whatever its own guard would say.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Latch(bool);

impl Latch {
    /// Not set.
    pub const fn new() -> Self {
        Latch(false)
    }

    /// An instance reported whether it refuses writes. A refusal sets the
    /// latch; a report of "takes writes" never clears it.
    pub fn observe(&mut self, writes_refused: bool) {
        self.0 |= writes_refused;
    }

    /// An instance's report, which may be missing: `Some(refused)` is what
    /// the driver said of itself, `None` is no answer (a failed or timed-out
    /// `INFO`, or an instance that was killed between serving and being
    /// asked). A missing report counts as a refusal: the latch fails closed,
    /// so that later instances start read-only.
    pub fn observe_report(&mut self, writes_refused: Option<bool>) {
        self.observe(writes_refused.unwrap_or(true));
    }

    /// Whether later instances are to be started read-only.
    pub const fn is_set(&self) -> bool {
        self.0
    }

    /// Whether a partition's range handed out now may carry the write right,
    /// `had` being whether the first one did: never once the latch is set. So
    /// a driver whose answer is missing loses the right itself, and not only
    /// what is said of it.
    pub const fn write_right(&self, had: bool) -> bool {
        had && !self.0
    }
}

/// Client badges whose session at the driver could not be released, kept so
/// that the release is tried again before the next start: a timed-out
/// `RELEASE` must not leave every successor's `OPEN` answered `FULL`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pending {
    badges: [u64; Pending::MOST],
    len: usize,
}

impl Pending {
    /// Badges kept. A client is one instance at a time, with a session for each
    /// partition of its volume, four at most, so a handful is plenty;
    /// when full the oldest is dropped (its session is replaced by the next
    /// release of the same driver, or dies with the driver). A badge is put
    /// here before its release is asked for: that too may drop the oldest.
    pub const MOST: usize = 16;

    /// None kept.
    pub const fn new() -> Self {
        Pending { badges: [0; Pending::MOST], len: 0 }
    }

    /// Keeps `badge` (once).
    pub fn push(&mut self, badge: u64) {
        if self.badges[..self.len].contains(&badge) {
            return;
        }
        if self.len == Self::MOST {
            self.badges.copy_within(1.., 0);
            self.len -= 1;
        }
        self.badges[self.len] = badge;
        self.len += 1;
    }

    /// Tries `release` for each kept badge; those it answers `Some(true)` for
    /// are let go. After a `None`, no answer, the rest are kept unasked: the
    /// driver serves one call at a time, and would answer none of them
    /// either. Returns how many are left.
    pub fn retry(&mut self, mut release: impl FnMut(u64) -> Option<bool>) -> usize {
        let mut kept = 0;
        let mut answers = true;
        for i in 0..self.len {
            let badge = self.badges[i];
            let released = if answers { release(badge) } else { None };
            answers &= released.is_some();
            if released != Some(true) {
                self.badges[kept] = badge;
                kept += 1;
            }
        }
        self.len = kept;
        kept
    }

    /// Forgets all: the driver instance they were sessions of is gone.
    pub fn clear(&mut self) {
        self.len = 0;
    }

    /// How many are kept.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether none are kept.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// The kill schedule of the in-guest restart tests (`restart-test`, design
/// note 10.2): a pure function of the seed, so that a client and the root task
/// that kills for it agree without talking, and a failing run can be repeated.
pub mod kills {
    /// SplitMix64: one well-mixed word per `(seed, n)`.
    pub const fn mix(seed: u64, n: u64) -> u64 {
        let mut z = seed.wrapping_add(n.wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Commits to make after the `n`th restart (the first kill for `n` = 0)
    /// before the next kill: between 1 and `most`, inclusive. `most` 0 reads
    /// as 1.
    pub const fn gap(seed: u64, n: u32, most: u64) -> u64 {
        let most = if most == 0 { 1 } else { most };
        1 + mix(seed, n as u64) % most
    }

    /// How long the supervisor waits after the client's request for a kill
    /// before it ends the service, in microseconds, 0 to 11000: the client keeps
    /// committing meanwhile, so the end lands among its requests.
    pub const fn delay_us(seed: u64, n: u32) -> u64 {
        (mix(seed ^ 0xde1a, n as u64) % 12) * 1000
    }

    /// How long after the signal the client's next request goes out, in
    /// microseconds, so that kills land before, among and after a request:
    /// 0 to 4999.
    pub const fn skew_us(seed: u64, n: u32) -> u64 {
        mix(seed ^ 0x5eed, n as u64) % 5000
    }

    /// What the boot options file asks of the restart test.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Options {
        /// `kill-seed=N`: what the schedule is drawn from.
        pub seed: u64,
        /// `service-kills=N`: how many times the service is ended (default 3,
        /// at most [`MOST_KILLS`]).
        pub kills: u32,
        /// `restart-test=stale`: the client that calls through a session
        /// capability of a dead instance, instead of the churn.
        pub stale: bool,
        /// `kill-target=driver`: the block driver is ended (and `files`
        /// restarts with it), instead of `files` alone.
        pub driver: bool,
        /// `kill-target=giveup`: as `driver`, with one kill more than the
        /// policy allows ([`MOST_KILLS`] + 1), so that the driver is given up
        /// and the last start is the NVMe driver's shutdown-only one.
        pub giveup: bool,
    }

    /// The most kills one run asks for: the restarts the policy allows in a
    /// window ([`crate::MAX_RESTARTS`]). Each kill is an own restart, so one
    /// more death in the window would be given up on.
    pub const MOST_KILLS: u32 = crate::MAX_RESTARTS as u32;

    /// Reads the options text (words split by blanks, `#` starts a comment, as
    /// the kernel reads its own). `Ok(None)` without a `kill-seed`: no test is
    /// asked for. `Err` says what is wrong with a value that is: not a
    /// number, a seed that does not fit 32 bits (a client's argument carries
    /// no more), or more kills than [`MOST_KILLS`]. A word it does not know
    /// is ignored.
    pub fn parse_options(text: &[u8]) -> Result<Option<Options>, &'static str> {
        let mut seed = None;
        let mut kills = 3;
        let mut stale = false;
        let mut driver = false;
        let mut giveup = false;
        for line in text.split(|&b| b == b'\n' || b == b'\r') {
            let line = line.split(|&b| b == b'#').next().unwrap_or(&[]);
            for word in line.split(|&b| b == b' ' || b == b'\t' || b == 0) {
                if let Some(v) = word.strip_prefix(b"kill-seed=") {
                    let n = number(v).ok_or("kill-seed is not a number")?;
                    if n > u64::from(u32::MAX) {
                        return Err("kill-seed does not fit 32 bits");
                    }
                    seed = Some(n);
                } else if let Some(v) = word.strip_prefix(b"service-kills=") {
                    kills = number(v)
                        .and_then(|k| u32::try_from(k).ok())
                        .filter(|&k| k <= MOST_KILLS)
                        .ok_or("service-kills is not a number from 0 to 5")?;
                } else if let Some(v) = word.strip_prefix(b"restart-test=") {
                    stale = v == b"stale";
                } else if let Some(v) = word.strip_prefix(b"kill-target=") {
                    giveup = v == b"giveup";
                    driver = match v {
                        b"driver" | b"giveup" => true,
                        b"files" => false,
                        _ => return Err("kill-target is not files, driver or giveup"),
                    };
                }
            }
        }
        Ok(seed.map(|seed| Options { seed, kills, stale, driver, giveup }))
    }

    /// What the root task does when the storage driver ends
    /// (`files-rewire=`): `on` (the default) puts the file service on the new
    /// driver and keeps its sessions (`docs/restart-w2.md`), `off` ends and
    /// restarts it with the driver (`docs/restart-r5.md`), `refuse` plans a
    /// rewire and counts it refused without trying, so that the fallback runs.
    /// `Err` for any other value.
    pub fn parse_files_rewire(text: &[u8]) -> Result<crate::netkill::Rewire, &'static str> {
        use crate::netkill::Rewire;
        let mut rewire = Rewire::On;
        for line in text.split(|&b| b == b'\n' || b == b'\r') {
            let line = line.split(|&b| b == b'#').next().unwrap_or(&[]);
            for word in line.split(|&b| b == b' ' || b == b'\t' || b == 0) {
                if let Some(v) = word.strip_prefix(b"files-rewire=") {
                    rewire = match v {
                        b"on" => Rewire::On,
                        b"off" => Rewire::Off,
                        b"refuse" => Rewire::Refuse,
                        _ => return Err("files-rewire is not on, off or refuse"),
                    };
                }
            }
        }
        Ok(rewire)
    }

    /// Whether the file service groups durable commits (`files-group=`):
    /// `on` (the default) or `off`, each commit then made durable by its own
    /// checkpoint inside its request, so that an end of the driver can land
    /// under a plain request (`docs/restart-w2.md`).
    pub fn parse_files_group(text: &[u8]) -> Result<bool, &'static str> {
        let mut group = true;
        for line in text.split(|&b| b == b'\n' || b == b'\r') {
            let line = line.split(|&b| b == b'#').next().unwrap_or(&[]);
            for word in line.split(|&b| b == b' ' || b == b'\t' || b == 0) {
                if let Some(v) = word.strip_prefix(b"files-group=") {
                    group = match v {
                        b"on" => true,
                        b"off" => false,
                        _ => return Err("files-group is not on or off"),
                    };
                }
            }
        }
        Ok(group)
    }

    /// `driver-stuck=N` in the boot options: the first instance of the storage
    /// driver ends itself, as for a device that will not stop, when it is
    /// about to post its Nth write or flush (N from 1; 0 or no word: never).
    /// Test kernels only (the options image exists only there). `Err` for a
    /// value that is not a number up to 65535.
    pub fn parse_driver_stuck(text: &[u8]) -> Result<u16, &'static str> {
        let mut at = 0;
        for line in text.split(|&b| b == b'\n' || b == b'\r') {
            let line = line.split(|&b| b == b'#').next().unwrap_or(&[]);
            for word in line.split(|&b| b == b' ' || b == b'\t' || b == 0) {
                if let Some(v) = word.strip_prefix(b"driver-stuck=") {
                    at = number(v).and_then(|n| u16::try_from(n).ok()).ok_or("driver-stuck is not a number up to 65535")?;
                }
            }
        }
        Ok(at)
    }

    fn number(text: &[u8]) -> Option<u64> {
        if text.is_empty() {
            return None;
        }
        text.iter().try_fold(0u64, |n, &b| {
            let d = b.checked_sub(b'0').filter(|d| *d < 10)?;
            n.checked_mul(10)?.checked_add(u64::from(d))
        })
    }
}
