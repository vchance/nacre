//! `netroot`'s side of a USB network adapter (`docs/design-usb.md` 7.4,
//! "Joining it"): what it says to `usbroot`, and what it does with `usbnet`
//! and `net`. Pure: time is a parameter, and the caller does what
//! [`Adapter::next`] says and reports what came of it. `usbroot`'s side is
//! [`Port`].

use crate::MS;
use crate::usbstick::{Next, Stick};

/// The label of the call `netroot` makes. Word 0 is [`Say`], word 1 the
/// session it is about, or 0 for none.
pub const CALL: u32 = 1;

/// How often `usbroot` is asked, and a report sent again.
pub const ASK_NS: u64 = 1_000 * MS;
/// How long one call to `usbroot` may take.
pub const CALL_NS: u64 = 5_000 * MS;
/// How long `usbnet` has to say that it has started.
pub const READY_NS: u64 = 25_000 * MS;
/// The least time from one start of `usbnet` to the next.
pub const START_NS: u64 = 1_000 * MS;
/// How often `xhci` is probed once `usbroot` is gone.
pub const PROBE_NS: u64 = 1_000 * MS;

/// What `netroot` says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Say {
    /// Nothing to report.
    Ask,
    /// The session's `usbnet` has started.
    Ready,
    /// It ended: one failure.
    Count,
    /// It ended and is not counted.
    Free,
    /// The network is given up.
    Leave,
}

impl Say {
    /// Word 0 of the call.
    pub const fn word(self) -> u64 {
        self as u64
    }

    /// Reads word 0.
    pub const fn from_word(word: u64) -> Option<Say> {
        Some(match word {
            0 => Say::Ask,
            1 => Say::Ready,
            2 => Say::Count,
            3 => Say::Free,
            4 => Say::Leave,
            _ => return None,
        })
    }
}

/// What `usbroot` answers: the answer's label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    /// No adapter.
    None,
    /// The session named is the current one.
    Same,
    /// A new session, its number in word 0 and two capabilities with it.
    Here(u64),
    /// Ask again.
    Later,
    /// The port is off until a new connection.
    Off,
}

impl Answer {
    /// The answer's label.
    pub const fn label(self) -> u32 {
        match self {
            Answer::None => 0,
            Answer::Same => 1,
            Answer::Here(_) => 2,
            Answer::Later => 3,
            Answer::Off => 4,
        }
    }

    /// Reads an answer. `HERE` of session 0 is none.
    pub const fn read(label: u32, word: u64) -> Option<Answer> {
        Some(match label {
            0 => Answer::None,
            1 => Answer::Same,
            2 if word != 0 => Answer::Here(word),
            3 => Answer::Later,
            4 => Answer::Off,
            _ => return None,
        })
    }
}

/// How a call ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    /// An answer.
    Answer(Answer),
    /// No answer in time, or one that is none.
    Silent,
    /// Nobody receives: `usbroot` has ended.
    Gone,
}

/// What the caller does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Do {
    /// End the running `usbnet` and delete its session's capabilities.
    Stop,
    /// Tell `net`, if it runs, that the adapter is gone.
    NetDown,
    /// Start `usbnet` on the offered session.
    Start,
    /// Start `net` on this `usbnet`, or have the running one join it.
    Join,
    /// `usbnet` did not start in time: end it and report [`Adapter::ended`].
    Fail,
    /// Call `usbroot` and report [`Adapter::answered`].
    Call(Say, u64),
    /// Probe `xhci` and report [`Adapter::probed`].
    Probe,
    /// There is no adapter from here to the next boot. Said again and again.
    Over,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Driver {
    /// No session.
    None,
    /// A session's capabilities are held; `usbnet` is not started.
    Offered,
    /// Started, to say so by `until`.
    Starting { until: u64 },
    /// Serving.
    Ready,
    /// The session is held and nothing runs on it: `net` was given up on it.
    /// Only its end, or another session, changes that.
    Shelved,
}

/// An end of `usbnet` sooner than this after its `READY` is a failure also
/// with nothing asked of it, unless `net` ended in between: else an adapter
/// that lets it say `READY` and then ends it is nobody's for ever.
pub const EARLY_NS: u64 = 25_000 * MS;

/// Whose a failed attach of `net` to `usbnet` was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blame {
    /// The adapter's: `usbnet` ended, or its session is not current. `net` has
    /// done nothing.
    Adapter,
    /// `usbnet` gave no sign of life: it is ended as hung, which is counted.
    Hung,
    /// `net`'s own.
    Net,
}

/// Whether a session is current after what came of asking about it. Only an
/// answer says that it is not: a `usbroot` that is silent or gone leaves a
/// `usbnet` of a living `xhci` as it was.
pub fn still_current(reply: Reply) -> bool {
    !matches!(reply, Reply::Answer(answer) if answer != Answer::Same)
}

/// How long `net` itself waits for the answer to its `ATTACH`
/// (`user/src/bin/net.rs`). One that ends by itself sooner than two thirds of
/// this ended for a reason of its own: it may never have asked `usbnet`
/// anything.
pub const NET_ATTACH_NS: u64 = 30_000 * MS;

/// `ended`: `usbnet` has, within the time given it for that. `current`:
/// [`still_current`]. `net_ended`: how long after its start `net` had ended by
/// itself, if it had. `spoke`: it gave a sign of
/// life since before the attach.
pub fn blame(ended: bool, current: bool, net_ended: Option<u64>, spoke: bool) -> Blame {
    match () {
        _ if ended || !current => Blame::Adapter,
        // A healthy `usbnet` that waits for a stack gives no sign of life.
        _ if net_ended.is_some_and(|after| after < NET_ATTACH_NS / 3 * 2) => Blame::Net,
        _ if !spoke => Blame::Hung,
        _ => Blame::Net,
    }
}

/// How often in a boot `net` may use up its restarts on an adapter. Before the
/// last, the adapter's connection is set aside ([`Adapter::shelve`]); the last
/// gives the network up for the boot. So an adapter that ends `net` in failures
/// that are counted, and connects again, does not get fresh restarts without
/// end. Failures that are not counted or stay under the policy's limit are not
/// bounded by this (`docs/design-one-kernel.md` 10.3).
pub const NET_LIMITS: u32 = 3;

/// How often it has.
#[derive(Clone, Copy, Debug, Default)]
pub struct Limits(u32);

impl Limits {
    /// Never yet.
    pub const fn new() -> Self {
        Limits(0)
    }

    /// `net` has used up its restarts. `true`: the connection is to be set
    /// aside; `false`: the network is given up for the boot.
    pub fn reached(&mut self) -> bool {
        self.0 = self.0.saturating_add(1);
        self.0 < NET_LIMITS
    }
}

/// The state of it.
#[derive(Clone, Copy, Debug)]
pub struct Adapter {
    driver: Driver,
    /// The session offered or running; 0 for none.
    session: u64,
    /// `usbroot` receives.
    link: bool,
    /// A report not yet answered.
    report: Option<(Say, u64)>,
    /// `net` is attached to the running `usbnet`, or is being asked to.
    stack: bool,
    /// When `usbnet` said `READY`, until `net` ends.
    ready_at: Option<u64>,
    /// `net` was attached and has not been told that the adapter is gone.
    net_up: bool,
    stop: bool,
    down: bool,
    join: bool,
    over: bool,
    next_call: u64,
    next_start: u64,
    next_probe: u64,
}

impl Default for Adapter {
    fn default() -> Self {
        Self::new()
    }
}

impl Adapter {
    /// At the start of `netroot`: no adapter, and `usbroot` to be asked.
    pub const fn new() -> Self {
        Adapter {
            driver: Driver::None,
            session: 0,
            link: true,
            report: None,
            stack: false,
            ready_at: None,
            net_up: false,
            stop: false,
            down: false,
            join: false,
            over: false,
            next_call: 0,
            next_start: 0,
            next_probe: 0,
        }
    }

    fn running(&self) -> bool {
        matches!(self.driver, Driver::Starting { .. } | Driver::Ready)
    }

    /// `usbnet` serves: a `net` that is started now can attach to it.
    pub fn serving(&self) -> bool {
        self.driver == Driver::Ready
    }

    /// The session whose capabilities are to be kept until [`Do::Start`].
    pub fn offered(&self) -> Option<u64> {
        (self.driver == Driver::Offered).then_some(self.session)
    }

    /// Lets the session go: what runs is stopped, and `net` told.
    fn drop_session(&mut self) {
        self.stop |= self.running();
        self.driver = Driver::None;
        self.session = 0;
        self.stack = false;
        self.ready_at = None;
        self.join = false;
    }

    fn end_for_good(&mut self) {
        self.drop_session();
        self.down |= self.net_up;
        self.report = None;
        self.over = true;
    }

    /// The next thing to do at `now`; `None` if there is nothing until
    /// [`Adapter::due`] or an event.
    pub fn next(&mut self, now: u64) -> Option<Do> {
        if core::mem::take(&mut self.stop) {
            return Some(Do::Stop);
        }
        if core::mem::take(&mut self.down) {
            self.net_up = false;
            return Some(Do::NetDown);
        }
        if core::mem::take(&mut self.join) {
            return Some(Do::Join);
        }
        if self.over {
            return Some(Do::Over);
        }
        match self.driver {
            Driver::Offered if now >= self.next_start => {
                self.driver = Driver::Starting {
                    until: now.saturating_add(READY_NS),
                };
                self.next_start = now.saturating_add(START_NS);
                return Some(Do::Start);
            }
            Driver::Starting { until } if now >= until => return Some(Do::Fail),
            _ => {}
        }
        if self.link && now >= self.next_call {
            self.next_call = now.saturating_add(ASK_NS);
            let (say, session) = self.report.unwrap_or((Say::Ask, self.session));
            return Some(Do::Call(say, session));
        }
        if !self.link && self.running() && now >= self.next_probe {
            self.next_probe = now.saturating_add(PROBE_NS);
            return Some(Do::Probe);
        }
        None
    }

    /// When [`Adapter::next`] has something to say without an event.
    pub fn due(&self) -> u64 {
        let driver = match self.driver {
            Driver::Offered => self.next_start,
            Driver::Starting { until } => until,
            _ => u64::MAX,
        };
        let link = match self.link {
            true => self.next_call,
            false if self.running() => self.next_probe,
            false => u64::MAX,
        };
        driver.min(link)
    }

    /// What came of the [`Do::Call`] that said `said`.
    pub fn answered(&mut self, said: Say, reply: Reply, now: u64) {
        self.next_call = now.saturating_add(ASK_NS);
        let answer = match reply {
            Reply::Silent => return,
            Reply::Gone => {
                self.link = false;
                self.report = None;
                self.next_probe = now;
                // Nothing runs, so nothing is left to keep.
                if !self.running() {
                    self.end_for_good();
                }
                return;
            }
            Reply::Answer(answer) => answer,
        };
        // Any answer says that a report was taken.
        if self.report.is_some_and(|(say, _)| say == said) {
            self.report = None;
        }
        if said == Say::Leave {
            self.over = true;
            return;
        }
        match answer {
            Answer::Here(session) if session != self.session || self.driver == Driver::None => {
                self.drop_session();
                // What was to be said of an older session changes nothing.
                self.report = None;
                self.driver = Driver::Offered;
                self.session = session;
            }
            Answer::None | Answer::Off => {
                self.drop_session();
                self.down |= self.net_up;
            }
            // Never said of the current session: what runs is of one that is
            // over.
            Answer::Later if self.driver != Driver::None => {
                self.drop_session();
                self.down |= self.net_up;
            }
            Answer::Here(_) | Answer::Same | Answer::Later => {}
        }
    }

    /// `usbnet` said that it has started.
    pub fn ready(&mut self, now: u64) {
        if !matches!(self.driver, Driver::Starting { .. }) {
            return;
        }
        self.driver = Driver::Ready;
        self.report = Some((Say::Ready, self.session));
        self.join = true;
        self.ready_at = Some(now);
        self.next_call = now;
    }

    /// `net` is about to be asked to attach to the running `usbnet`: from
    /// here on its end is a failure, also while the attach is under way. So a
    /// `usbnet` that ends on every `ATTACH` reaches its limit, though `net` is
    /// restarted uncounted.
    pub fn asked(&mut self) {
        self.stack |= self.driver == Driver::Ready;
    }

    /// `net` has attached to it.
    pub fn joined(&mut self) {
        if self.driver == Driver::Ready {
            self.stack = true;
            self.net_up = true;
            // What `ready` asked for is done.
            self.join = false;
        }
    }

    /// `net` has ended.
    pub fn net_ended(&mut self) {
        self.stack = false;
        self.ready_at = None;
        self.net_up = false;
    }

    /// The running `usbnet` has ended, or was ended as hung or not started.
    /// `again`: it said so itself that this is no failure. `xhci_lives`: a
    /// probe says so; a driver whose controller ended has not failed.
    pub fn ended(&mut self, again: bool, xhci_lives: bool, now: u64) {
        if !self.running() {
            return;
        }
        let early = self.ready_at.is_some_and(|at| now < at.saturating_add(EARLY_NS));
        let asked = self.stack || early || matches!(self.driver, Driver::Starting { .. });
        let session = self.session;
        self.driver = Driver::None;
        self.session = 0;
        self.stack = false;
        self.ready_at = None;
        self.join = false;
        if !self.link {
            // Nobody is left to offer another.
            self.end_for_good();
            return;
        }
        let say = if xhci_lives && !again && asked {
            Say::Count
        } else {
            Say::Free
        };
        self.report = Some((say, session));
        self.next_call = now;
    }

    /// `net` has been given up: `usbnet` ends and `usbroot` is told to offer
    /// nothing more.
    pub fn given_up(&mut self, now: u64) {
        self.drop_session();
        self.net_up = false;
        self.report = Some((Say::Leave, 0));
        self.next_call = now;
        self.over |= !self.link;
    }

    /// `net` has been given up on this session: `usbnet` ends, uncounted, and
    /// nothing is started until the session is over, which for a session that
    /// nothing runs on is when the adapter leaves its port (or `xhci` ends).
    ///
    /// The port is not turned off and no failure is counted: whether `net` or
    /// `usbnet` was at fault is not known here (a `usbnet` that answers
    /// `ATTACH` wrongly ends `net` as `net`'s own fault would), so neither is
    /// left with more than this connection's end.
    pub fn shelve(&mut self) {
        // With `usbroot` gone no other connection will ever be heard of.
        if !self.link {
            self.end_for_good();
            return;
        }
        if self.driver == Driver::None {
            return;
        }
        self.stop |= self.running();
        self.driver = Driver::Shelved;
        self.stack = false;
        self.ready_at = None;
        self.net_up = false;
        self.join = false;
    }

    /// There is no adapter from here to the next boot.
    pub fn over(&self) -> bool {
        self.over
    }

    /// The session [`Adapter::shelve`] held is still there.
    pub fn shelved(&self) -> bool {
        self.driver == Driver::Shelved
    }

    /// What came of [`Do::Probe`].
    pub fn probed(&mut self, xhci_lives: bool) {
        if !self.link && !xhci_lives {
            self.end_for_good();
        }
    }
}

/// The first wait when a `BIND` is told to try later, and the longest.
pub const AGAIN_NS: u64 = 100 * MS;
const AGAIN_MOST_NS: u64 = 5_000 * MS;
/// The first session's badge is one more than this.
pub const BADGES: u64 = 0x4e00_0000;

/// What `usbroot` sees when a call comes or the list was read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    /// The adapter on the named port: its connection and generation.
    pub adapter: Option<(u32, u32)>,
    /// The list of this instance of `xhci` has been read whole.
    pub listed: bool,
    /// The keyboard's driver or a disk's is starting: no new session.
    pub busy: bool,
}

/// What a call is answered with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Serve {
    /// This.
    Answer(Answer),
    /// `BIND` with this badge, say how it went to [`Port::bound`], and answer
    /// what that says.
    Bind(u64),
}

/// How a `BIND` went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bind {
    /// Bound.
    Ok,
    /// No place, or not yet.
    Later,
    /// The device is not there.
    Gone,
    /// Refused, or nothing could be made for it.
    Failed,
}

/// `usbroot`'s record of the adapter on the named port.
pub struct Port {
    record: Stick,
    /// The current session; 0 for none.
    session: u64,
    /// The connection and generation the current session, or the last, is of.
    of: (u32, u32),
    /// The last badge used.
    badges: u64,
    /// A session to be unbound, until `xhci` says it is.
    unbind: Option<u64>,
    /// `LEAVE` was said.
    left: bool,
    /// The port was turned off, on this connection if it is one of this
    /// instance's.
    off: Option<Option<u32>>,
    /// The port is to be turned off and has not been said to `xhci`.
    turn_off: bool,
    /// It was turned off for the controller's DMA faults, not for failures.
    for_faults: bool,
    /// A session was bound in this instance of `xhci`.
    drove: bool,
    /// A session's failure was counted, and no session has said `READY`
    /// since: `xhci` may still reset the device for what that driver left
    /// under way, which is not another failure.
    reset_due: bool,
    bind_at: u64,
    again: u64,
}

impl Port {
    /// A clean one. `None` if there is no policy.
    pub fn new() -> Option<Port> {
        Some(Port {
            record: Stick::new()?,
            session: 0,
            of: (0, 0),
            badges: BADGES,
            unbind: None,
            left: false,
            off: None,
            turn_off: false,
            for_faults: false,
            drove: false,
            reset_due: false,
            bind_at: 0,
            again: AGAIN_NS,
        })
    }

    /// Lets the current session go: it is to be unbound.
    fn end(&mut self) {
        if self.session != 0 {
            self.unbind = Some(self.session);
            self.session = 0;
        }
    }

    fn counted(&mut self, next: Next) {
        match next {
            Next::Retry(not_before) => self.bind_at = not_before,
            Next::TurnOff => {
                self.for_faults = false;
                self.off = Some(Some(self.of.0));
                self.turn_off = true;
            }
        }
    }

    /// A call: `say` about session `named`.
    pub fn heard(&mut self, say: Say, named: u64, now: u64, seen: Seen) -> Serve {
        let current = self.session != 0 && named == self.session;
        let answer = match say {
            Say::Leave => {
                self.left = true;
                self.end();
                Answer::None
            }
            Say::Ready if current => {
                self.reset_due = false;
                self.record.ready(now);
                Answer::Same
            }
            Say::Count if current => {
                self.end();
                let next = self.record.failed(now);
                self.counted(next);
                self.reset_due = true;
                Answer::Later
            }
            Say::Free if current => {
                self.end();
                Answer::Later
            }
            // Of a session that is over: it says nothing. No offer answers a
            // report.
            Say::Ready | Say::Count | Say::Free => Answer::Later,
            Say::Ask if self.left => Answer::None,
            Say::Ask if self.off.is_some() => Answer::Off,
            Say::Ask if current => Answer::Same,
            // It did not get the offer.
            Say::Ask if self.session != 0 => {
                self.end();
                Answer::Later
            }
            Say::Ask if seen.adapter.is_none() && seen.listed => Answer::None,
            Say::Ask if seen.adapter.is_none() || self.unbind.is_some() || seen.busy || now < self.bind_at => {
                Answer::Later
            }
            Say::Ask => {
                self.badges += 1;
                self.of = seen.adapter.unwrap_or(self.of);
                return Serve::Bind(self.badges);
            }
        };
        Serve::Answer(answer)
    }

    /// How the `BIND` of [`Serve::Bind`] went, and what to answer.
    pub fn bound(&mut self, how: Bind, now: u64) -> Answer {
        match how {
            Bind::Ok => {
                self.session = self.badges;
                self.drove = true;
                self.again = AGAIN_NS;
                self.record.started();
                Answer::Here(self.session)
            }
            Bind::Later => {
                self.bind_at = now.saturating_add(self.again);
                self.again = (self.again * 2).min(AGAIN_MOST_NS);
                Answer::Later
            }
            Bind::Gone => {
                self.bind_at = now.saturating_add(AGAIN_NS);
                Answer::None
            }
            Bind::Failed => {
                let next = self.record.failed(now);
                self.counted(next);
                Answer::Later
            }
        }
    }

    /// `badge` was bound and nothing can be made for it: it is to be unbound.
    pub fn abandon(&mut self, badge: u64) {
        self.unbind = Some(badge);
    }

    /// The answer with the offer was not received: the session is unbound,
    /// and that is nobody's failure.
    pub fn lost(&mut self) {
        self.end();
    }

    /// The list was read whole.
    pub fn listed(&mut self, seen: Seen, now: u64) {
        if self.session != 0 && seen.adapter != Some(self.of) {
            self.end();
            let reset = core::mem::take(&mut self.reset_due);
            // Reset or taken out, it is one failure of its connection. Another
            // connection's adapter says that it was taken out: nothing to
            // count.
            if !reset && seen.adapter.is_none_or(|(connection, _)| connection == self.of.0) {
                let next = self.record.failed(now);
                self.counted(next);
            }
        }
        if let Some((connection, _)) = seen.adapter {
            if self.off.is_some_and(|on| on != Some(connection)) {
                self.off = None;
                self.turn_off = false;
            }
            if self.record.listed(connection) {
                (self.bind_at, self.again) = (0, AGAIN_NS);
            }
        }
    }

    /// Whether a session was bound in this instance of `xhci`.
    pub fn drove(&self) -> bool {
        self.drove
    }

    /// The port is to be off for the controller's DMA faults
    /// ([`crate::usbstick::Faults`]).
    pub fn turn_off(&mut self) {
        self.record.clear();
        self.counted(Next::TurnOff);
        self.for_faults = true;
    }

    /// Why the port that is off was turned off: `true` for the DMA faults.
    pub fn off_for_faults(&self) -> bool {
        self.for_faults
    }

    /// Another instance of `xhci`: its sessions are gone, its connections are
    /// counted from the start, and a port that is off is to be said again.
    pub fn new_instance(&mut self) {
        self.session = 0;
        self.unbind = None;
        self.drove = false;
        self.reset_due = false;
        self.bind_at = 0;
        self.record.new_instance();
        if self.off.is_some() {
            self.off = Some(None);
            self.turn_off = true;
        }
    }

    /// The badge that is to be unbound, until [`Port::unbound`].
    pub fn unbind(&self) -> Option<u64> {
        self.unbind
    }

    /// `xhci` is done with it.
    pub fn unbound(&mut self) {
        self.unbind = None;
    }

    /// Whether the port is to be turned off now: said once.
    pub fn take_turn_off(&mut self) -> bool {
        core::mem::take(&mut self.turn_off)
    }
}
