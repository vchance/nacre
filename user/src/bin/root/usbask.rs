//! A keyboard or mouse on a port the boot options do not name
//! (`docs/design-usb.md` 5.2): the root task does what `nacre_usb::ask` says of
//! the list, through `xhci` (which port is the keyboard's, and the mouse's) and
//! the console (which says whether a keyboard is there, and puts the question
//! and takes the answer from a keyboard that is in use).
//!
//! One thing is done at a time: after a port is given or taken back, nothing
//! more until the list shows the device anew.

use console::protocol::{device, Device, Reply, Request};
use nacre_usb::ask::{Candidate, Current, Rule, Step};
use user::link::usb::{verdict, Record, GRANT_HID};
use user::terminal::{from_message, to_message};
use user::{call, clock, println, NEVER};

use super::kbd::KeyboardPort;
use super::Xhci;

const CONSOLE_NS: u64 = 2_000_000_000;
/// The console is asked this often while an answer is awaited.
const LOOK_NS: u64 = 100_000_000;
/// How long a device is given to be listed anew after its port was given.
const ANEW_NS: u64 = 5_000_000_000;

const KEYBOARD: usize = 0;
const MOUSE: usize = 1;

pub(super) struct Asking {
    rules: [Rule; 2],
    /// The question that is open: its kind and who it is about.
    open: Option<(usize, Candidate)>,
    /// A port that was given or taken back, until the list shows it: the
    /// generation that is to go, and how long it is waited for.
    anew: Option<(u32, u64)>,
    /// How often the USB keyboard had typed when the one served was given.
    typed_at: u32,
    /// The console is to be asked again then.
    look_at: u64,
}

/// What the console says; `None` if it does not.
fn console(endpoint: u64, what: u8, mouse: bool, replaces: bool, place: u32) -> Option<(u8, u32)> {
    let request = Request::Device(Device { what, mouse, replaces, place });
    let answer = call(endpoint, &to_message(&request.encode(), None), 0, clock().saturating_add(CONSOLE_NS));
    match Reply::decode(&from_message(&answer.ok()?).0) {
        Ok(Reply::Device { state, typed }) => Some((state, typed)),
        _ => None,
    }
}

fn records(words: &[[u64; 4]]) -> impl Iterator<Item = Record> + '_ {
    words.iter().map(|&w| Record::from_words(w))
}

/// The device of `generation` is a mouse too.
fn combined(words: &[[u64; 4]], generation: u32) -> bool {
    records(words)
        .any(|r| r.generation == generation && matches!(r.verdict, verdict::MOUSE | verdict::UNNAMED_MOUSE))
}

impl Asking {
    pub(super) fn new() -> Asking {
        Asking { rules: Default::default(), open: None, anew: None, typed_at: 0, look_at: NEVER }
    }

    /// A new controller's driver: what was given without a name is decided
    /// again, and no question stays.
    pub(super) fn new_instance(&mut self, keyboard: Option<&KeyboardPort>) {
        if let (Some((kind, c)), Some(keyboard)) = (self.open.take(), keyboard) {
            let _ = console(keyboard.console(), device::WITHDRAW, kind == MOUSE, false, c.place);
        }
        (self.anew, self.look_at) = (None, NEVER);
        self.rules.iter_mut().for_each(Rule::left);
    }

    /// The list was read: [`Asking::tick`] has something to look at.
    pub(super) fn listed(&mut self) {
        self.look_at = 0;
    }

    /// When [`Asking::tick`] is next to be called if nothing else happens.
    pub(super) fn deadline(&self) -> u64 {
        self.look_at
    }

    /// Looks at the list, which was read whole, and does one thing at most.
    /// `keyboard` and `mouse`: the two ports that are served.
    pub(super) fn tick(
        &mut self,
        xhci: &Xhci,
        words: &[[u64; 4]],
        keyboard: &mut Option<KeyboardPort>,
        mouse: &mut Option<KeyboardPort>,
    ) -> Result<(), &'static str> {
        self.look_at = NEVER;
        // The console is reached by the keyboard's capability: every kernel
        // with a USB mouse has the keyboard's driver too.
        let Some(endpoint) = keyboard.as_ref().map(KeyboardPort::console) else {
            return Ok(());
        };
        if let Some((generation, until)) = self.anew {
            if records(words).any(|r| r.generation == generation) && clock() < until {
                self.look_at = clock().saturating_add(LOOK_NS);
                return Ok(());
            }
            // The one given may still be on its way into the list.
            let there = [&*keyboard, &*mouse].into_iter().flatten().all(|slot| {
                slot.given().is_none() || slot.wanted(words).is_some()
            });
            if !there && clock() < until {
                self.look_at = clock().saturating_add(LOOK_NS);
                return Ok(());
            }
            self.anew = None;
        }
        // A port that was given without a name and has no device of that
        // connection is taken back, to the named one.
        for (kind, slot) in [(KEYBOARD, &mut *keyboard), (MOUSE, &mut *mouse)] {
            let Some(slot) = slot else { continue };
            if slot.given().is_some() && slot.wanted(words).is_none() {
                let (old, named) = (slot.port(), slot.named());
                slot.set(xhci, named, None)?;
                xhci.call3(GRANT_HID, [kind as u64, u64::from(named), u64::from(old)])?;
                self.rules[kind].left();
                return Ok(());
            }
        }
        let unnamed = |kind: usize| if kind == MOUSE { verdict::UNNAMED_MOUSE } else { verdict::UNNAMED_KEYBOARD };
        if let Some((kind, c)) = self.open {
            let listed = records(words).any(|r| r.verdict == unnamed(kind) && r.generation == c.generation);
            if !listed {
                let _ = console(endpoint, device::WITHDRAW, kind == MOUSE, false, c.place);
                self.open = None;
                return Ok(());
            }
            let Some((state, typed)) = console(endpoint, device::POLL, kind == MOUSE, false, c.place) else {
                self.look_at = clock().saturating_add(LOOK_NS);
                return Ok(());
            };
            match state {
                device::YES => {
                    self.open = None;
                    let slot = if kind == MOUSE { mouse } else { keyboard };
                    if let Some(slot) = slot {
                        self.give(xhci, kind, slot, words, c, typed)?;
                    }
                }
                device::OPEN => self.look_at = clock().saturating_add(LOOK_NS),
                _ => {
                    self.open = None;
                    self.rules[kind].refuse(c.place);
                    println!("root: usb: port {}: not used", user::link::usb::At(c.place));
                }
            }
            return Ok(());
        }
        for kind in [KEYBOARD, MOUSE] {
            let slot = if kind == MOUSE { &mut *mouse } else { &mut *keyboard };
            let Some(slot) = slot else { continue };
            if !records(words).any(|r| r.verdict == unnamed(kind)) {
                continue;
            }
            let Some((built_in, typed)) = console(endpoint, device::KEYBOARDS, false, false, 0) else {
                self.look_at = clock().saturating_add(LOOK_NS);
                return Ok(());
            };
            let current = slot.wanted(words).map(|r| Current {
                generation: r.generation,
                combined: kind == KEYBOARD && combined(words, r.generation),
                named: slot.given().is_none(),
            });
            let in_use = if kind == MOUSE {
                Some(current.is_some())
            } else if current.is_some() && typed > self.typed_at || built_in == device::THERE {
                Some(true)
            } else if built_in == device::PENDING {
                self.look_at = clock().saturating_add(LOOK_NS);
                None
            } else {
                Some(false)
            };
            let candidates = records(words).filter(|r| r.verdict == unnamed(kind)).map(|r| Candidate {
                place: r.place(),
                generation: r.generation,
                connection: r.connection,
                combined: kind == KEYBOARD && combined(words, r.generation),
            });
            match self.rules[kind].step(candidates, current, in_use) {
                Step::Nothing => {}
                Step::Take(c) => {
                    let _ = console(endpoint, device::SAY, kind == MOUSE, false, c.place);
                    return self.give(xhci, kind, slot, words, c, typed);
                }
                Step::Ask(c) => {
                    if console(endpoint, device::ASK, kind == MOUSE, current.is_some(), c.place).is_some() {
                        self.rules[kind].asked();
                        self.open = Some((kind, c));
                    }
                    self.look_at = clock().saturating_add(LOOK_NS);
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// The port of `c` is the one that is served from now on.
    fn give(
        &mut self,
        xhci: &Xhci,
        kind: usize,
        slot: &mut KeyboardPort,
        words: &[[u64; 4]],
        c: Candidate,
        typed: u32,
    ) -> Result<(), &'static str> {
        let old = slot.port();
        if slot.wanted(words).is_some() && old != c.place {
            self.rules[kind].pass_over(old);
        }
        slot.set(xhci, c.place, Some(c.connection))?;
        xhci.call3(GRANT_HID, [kind as u64, u64::from(c.place), u64::from(old)])?;
        if kind == KEYBOARD {
            self.typed_at = typed;
        }
        let until = clock().saturating_add(ANEW_NS);
        (self.anew, self.look_at) = (Some((c.generation, until)), clock().saturating_add(LOOK_NS));
        Ok(())
    }
}
