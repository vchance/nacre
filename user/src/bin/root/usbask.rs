//! A keyboard or mouse on a port the boot options do not name
//! (`docs/design-usb.md` 5.2): the root task does what `nacre_usb::ask` says of
//! the list, through `xhci` (which port is the keyboard's, and the mouse's) and
//! the console (which says whether a keyboard is there, and puts the question
//! and takes the answer from a keyboard that is in use).
//!
//! One thing is done at a time: after a port is given or taken back, nothing
//! more until the list shows the device anew.

use console::protocol::{device, Device, Reply, Request};
use nacre_usb::ask::{self, Action, Seen, Slot, World, KEYBOARD, MOUSE};
use user::link::usb::{self as wire, verdict, At, Record, GRANT_HID};
use user::terminal::{from_message, to_message};
use user::{call, clock, println, NEVER};

use super::kbd::KeyboardPort;
use super::Xhci;

const CONSOLE_NS: u64 = 2_000_000_000;
/// The console is asked this often while an answer is awaited.
const LOOK_NS: u64 = 100_000_000;
/// How long a device is given to be listed anew after its port was given.
const ANEW_NS: u64 = 5_000_000_000;
/// The keyboard and mouse interfaces of a list that are looked at.
const SEEN: usize = 32;

pub(super) struct Asking {
    rule: ask::Asking,
    /// A port that was given or taken back, until the list shows it: the
    /// generation that is to go, and how long it is waited for.
    anew: Option<(u32, u64)>,
    /// What the console said last, for a restart.
    typed: u32,
    built_in: Option<bool>,
    /// The console is to be asked again then.
    look_at: u64,
}

/// What the console says; `None` if it does not. The capability is this
/// program's alone: no driver is given it.
fn console(what: u8, mouse: bool, replaces: bool, place: u32) -> Option<(u8, u32)> {
    let request = Request::Device(Device { what, mouse, replaces, place });
    let deadline = clock().saturating_add(CONSOLE_NS);
    let answer = call(wire::SUPERVISOR_ASK, &to_message(&request.encode(), None), 0, deadline);
    match Reply::decode(&from_message(&answer.ok()?).0) {
        Ok(Reply::Device { state, typed }) => Some((state, typed)),
        _ => None,
    }
}

fn records(words: &[[u64; 4]]) -> impl Iterator<Item = Record> + '_ {
    words.iter().map(|&w| Record::from_words(w))
}

/// The keyboards and mice of the list, and how many.
fn seen(words: &[[u64; 4]]) -> ([Seen; SEEN], usize) {
    let mut out = [Seen::default(); SEEN];
    let mut n = 0;
    for r in records(words) {
        let (mouse, bound) = match r.verdict {
            verdict::KEYBOARD => (false, true),
            verdict::UNNAMED_KEYBOARD => (false, false),
            verdict::MOUSE => (true, true),
            verdict::UNNAMED_MOUSE => (true, false),
            _ => continue,
        };
        if let Some(to) = out.get_mut(n) {
            *to = Seen { place: r.place(), generation: r.generation, connection: r.connection, mouse, bound };
            n += 1;
        }
    }
    (out, n)
}

fn slot(port: &Option<KeyboardPort>) -> Slot {
    port.as_ref().map_or(Slot::default(), |p| Slot { named: p.named(), port: p.port(), given: p.given() })
}

impl Asking {
    pub(super) fn new() -> Asking {
        Asking { rule: Default::default(), anew: None, typed: 0, built_in: None, look_at: NEVER }
    }

    /// A new controller's driver. Called before the ports are set back to the
    /// named ones.
    pub(super) fn new_instance(&mut self, keyboard: &Option<KeyboardPort>, mouse: &Option<KeyboardPort>) {
        if keyboard.is_some() {
            if let Some(kind) = self.rule.open() {
                let _ = console(device::WITHDRAW, kind == MOUSE, false, 0);
            }
            if let Some((_, typed)) = console(device::KEYBOARDS, false, false, 0) {
                self.typed = typed;
            }
        }
        let slots = [slot(keyboard), slot(mouse)];
        self.rule.restart(&World { seen: &[], slots, built_in: self.built_in, typed: self.typed, now: clock() });
        (self.anew, self.look_at) = (None, NEVER);
    }

    /// The list was read: [`Asking::tick`] has something to look at.
    pub(super) fn listed(&mut self) {
        self.look_at = 0;
    }

    /// When [`Asking::tick`] is next to be called if nothing else happens.
    pub(super) fn deadline(&self) -> u64 {
        self.look_at
    }

    fn again(&mut self) {
        self.look_at = clock().saturating_add(LOOK_NS);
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
        // Where nothing types there is no console to ask: every kernel with a
        // USB mouse has the keyboard's driver too.
        if keyboard.is_none() {
            return Ok(());
        }
        if let Some((generation, until)) = self.anew {
            // The one given may still be on its way into the list.
            let there = [&*keyboard, &*mouse]
                .into_iter()
                .flatten()
                .all(|port| port.given().is_none() || port.wanted(words).is_some());
            if clock() < until && (!there || records(words).any(|r| r.generation == generation)) {
                self.again();
                return Ok(());
            }
            self.anew = None;
        }
        let (list, count) = seen(words);
        let slots = [slot(keyboard), slot(mouse)];
        // Nothing to look at: the console, and through it the built-in
        // keyboard, is left alone. A named keyboard that has left is looked
        // at: what it had typed is forgotten.
        let named_left = keyboard.as_ref().is_some_and(|k| k.port() != 0 && k.wanted(words).is_none());
        if !self.rule.watches()
            && !named_left
            && !list[..count].iter().any(|s| !s.bound)
            && slots.iter().all(|s| s.given.is_none())
        {
            return Ok(());
        }
        let Some((built_in, typed)) = console(device::KEYBOARDS, false, false, 0) else {
            self.again();
            return Ok(());
        };
        self.typed = typed;
        self.built_in = match built_in {
            device::THERE => Some(true),
            device::PENDING => None,
            _ => Some(false),
        };
        let world = World { seen: &list[..count], slots, built_in: self.built_in, typed, now: clock() };
        let mut action = Action::Nothing;
        if self.rule.open().is_some() {
            match console(device::POLL, false, false, 0) {
                Some((device::OPEN, _)) => {}
                Some((answer, _)) => {
                    let yes = answer == device::YES;
                    action = self.rule.answered(&world, yes);
                    if !yes {
                        println!("root: usb: a device on an unnamed port is not used");
                    }
                }
                None => {
                    self.again();
                    return Ok(());
                }
            }
        }
        if action == Action::Nothing {
            action = self.rule.step(&world);
        }
        match action {
            Action::Nothing => {}
            Action::Wait => self.again(),
            Action::Withdraw { kind, place } => {
                let _ = console(device::WITHDRAW, kind == MOUSE, false, place);
                self.again();
            }
            Action::Ask { kind, place, replaces } => {
                if console(device::ASK, kind == MOUSE, replaces, place).is_some() {
                    self.rule.put(&world, kind, place);
                }
                self.again();
            }
            Action::Back { kind, named, old } => {
                let port = if kind == KEYBOARD { keyboard } else { mouse };
                if let Some(port) = port {
                    port.set(xhci, named, None)?;
                    xhci.call3(GRANT_HID, [kind as u64, u64::from(named), u64::from(old)])?;
                    println!("root: usb: port {}: the device that was used there has left", At(old));
                }
                self.again();
            }
            Action::Give { kind, place, connection, old, say } => {
                let port = if kind == KEYBOARD { keyboard } else { mouse };
                let Some(port) = port else {
                    return Ok(());
                };
                if say {
                    let _ = console(device::SAY, kind == MOUSE, false, place);
                }
                port.set(xhci, place, connection)?;
                xhci.call3(GRANT_HID, [kind as u64, u64::from(place), u64::from(old)])?;
                let gone = list[..count]
                    .iter()
                    .find(|s| s.mouse == (kind == MOUSE) && s.place == place)
                    .map_or(0, |s| s.generation);
                self.anew = Some((gone, clock().saturating_add(ANEW_NS)));
                self.again();
            }
        }
        Ok(())
    }
}
