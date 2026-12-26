//! `netroot`'s side of a USB network adapter (`docs/design-usb.md` 7.4,
//! "Joining it"): what it says to `usbroot`, and what it does with `usbnet`
//! and `net`. Pure: time is a parameter, and the caller does what
//! [`Adapter::next`] says and reports what came of it.

use crate::MS;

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
    /// `net` is attached to the running `usbnet`.
    stack: bool,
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
        self.next_call = now;
    }

    /// `net` has attached to the running `usbnet`.
    pub fn joined(&mut self) {
        if self.driver == Driver::Ready {
            self.stack = true;
            self.net_up = true;
        }
    }

    /// `net` has ended.
    pub fn net_ended(&mut self) {
        self.stack = false;
        self.net_up = false;
    }

    /// The running `usbnet` has ended, or was ended as hung or not started.
    /// `again`: it said so itself that this is no failure. `xhci_lives`: a
    /// probe says so; a driver whose controller ended has not failed.
    pub fn ended(&mut self, again: bool, xhci_lives: bool, now: u64) {
        if !self.running() {
            return;
        }
        let asked = self.stack || matches!(self.driver, Driver::Starting { .. });
        let session = self.session;
        self.driver = Driver::None;
        self.session = 0;
        self.stack = false;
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

    /// What came of [`Do::Probe`].
    pub fn probed(&mut self, xhci_lives: bool) {
        if !self.link && !xhci_lives {
            self.end_for_good();
        }
    }
}
