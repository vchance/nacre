//! Whether a keyboard or a mouse on a port the boot options do not name is
//! used (`docs/design-usb.md` 5.2, the owner's decision of 2027-01-02): without
//! a question where no other of its kind is in use, after a typed `yes` from a
//! keyboard that is in use otherwise. Nothing here does anything: the root
//! task gives [`Asking::step`] the list it has and what the console says, and
//! does the one [`Action`] that comes back.
//!
//! Three things hold whatever is plugged and pulled, and in whatever order:
//! a question never stands in the way where nobody can answer it; a device seen
//! beside a keyboard in use is not taken without a `yes` while it stays plugged
//! in, also when that keyboard drops or `xhci` restarts; and the named port has
//! its device whenever it is there, unless a person said `yes` to another.

/// The keyboard's kind, which is also its number in `GRANT_HID`.
pub const KEYBOARD: usize = 0;
/// The mouse's.
pub const MOUSE: usize = 1;
/// Questions about one kind that are put in one start, at most. After them a
/// device is listed only.
pub const QUESTIONS_MAX: u8 = 4;
/// How long after a restart of `xhci` the keyboard that was in use (and the
/// mouse) is waited for before another is looked at.
pub const RESTORE_NS: u64 = 10_000_000_000;
/// Places remembered in each list.
const PLACES: usize = 8;

/// One keyboard or mouse interface of the list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    /// Its port path's word.
    pub place: u32,
    /// Higher for one that appeared later.
    pub generation: u32,
    /// The connection of its place.
    pub connection: u32,
    pub mouse: bool,
    /// Bound: its port is the one named to `xhci` for its kind. Else it is
    /// listed as on a port that is not named.
    pub bound: bool,
}

/// The port of one kind, as the root task serves it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Slot {
    /// The one the boot options name; 0 for none.
    pub named: u32,
    /// The one served now; 0 for none.
    pub port: u32,
    /// The connection it was given on, if it was given without a name.
    pub given: Option<u32>,
}

/// What there is to decide on.
#[derive(Clone, Copy, Debug)]
pub struct World<'a> {
    pub seen: &'a [Seen],
    pub slots: [Slot; 2],
    /// Whether the built-in keyboard is there; `None` while that is not known.
    pub built_in: Option<bool>,
    /// How often the USB keyboard has typed since the console started.
    pub typed: u32,
    pub now: u64,
}

/// The one thing [`Asking::step`] wants done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Nothing until something changes.
    Nothing,
    /// Nothing yet: look again shortly.
    Wait,
    /// Name a place to `xhci` for the kind, in place of another, and serve it.
    Give {
        /// [`KEYBOARD`] or [`MOUSE`].
        kind: usize,
        /// The place to serve.
        place: u32,
        /// The connection it is given on; `None` for the named port.
        connection: Option<u32>,
        /// The place served until now; 0 for none.
        old: u32,
        /// It is taken without a question, which is to be said.
        say: bool,
    },
    /// The device given has left: the named port (or none) again.
    Back {
        /// [`KEYBOARD`] or [`MOUSE`].
        kind: usize,
        /// The named port; 0 for none.
        named: u32,
        /// The place that was served.
        old: u32,
    },
    /// Put the question; [`Asking::put`] once it is put.
    Ask {
        /// [`KEYBOARD`] or [`MOUSE`].
        kind: usize,
        /// The place asked about.
        place: u32,
        /// A yes would put it in place of the one served.
        replaces: bool,
    },
    /// Take the question off the screen. It was not answered.
    Withdraw {
        /// [`KEYBOARD`] or [`MOUSE`].
        kind: usize,
        /// The place that was asked about.
        place: u32,
    },
}

#[derive(Clone, Copy, Debug, Default)]
struct Kept {
    /// Places a person said no to: not asked about again in this start.
    refused: [u32; PLACES],
    /// Places of devices that another was used instead of: until that one
    /// leaves.
    passed: [u32; PLACES],
    /// Devices that were asked about, or seen beside a keyboard in use: never
    /// taken without a `yes` while they stay plugged in. The connection is
    /// `None` after a restart of `xhci`, until the place is listed again.
    needs_yes: [(u32, Option<u32>); PLACES],
    asked: u8,
    /// A person's `yes` put another than the named one there.
    chosen: bool,
    /// The place that was served when `xhci` restarted, and until when it is
    /// waited for.
    restore: Option<(u32, u64)>,
}

fn keep<T: Copy + Default + PartialEq>(list: &mut [T; PLACES], value: T) {
    if value == T::default() || list.contains(&value) {
        return;
    }
    if let Some(free) = list.iter_mut().find(|e| **e == T::default()) {
        *free = value;
    } else {
        // Full: the oldest goes. The limit of questions still holds.
        list.rotate_left(1);
        list[PLACES - 1] = value;
    }
}

/// What is remembered for one start.
#[derive(Clone, Copy, Debug, Default)]
pub struct Asking {
    kept: [Kept; 2],
    /// The question that is open: its kind and who it is about.
    open: Option<(usize, Seen)>,
    /// How often the USB keyboard had typed when the one served was given.
    typed_at: u32,
    /// The keyboard served is the one that was in use before a restart.
    trusted: bool,
}

/// The device served in a slot, if it is listed.
fn served<'a>(world: &World<'a>, kind: usize) -> Option<&'a Seen> {
    let slot = world.slots[kind];
    world.seen.iter().find(|s| {
        s.mouse == (kind == MOUSE)
            && s.bound
            && s.place == slot.port
            && slot.given.is_none_or(|connection| s.connection == connection)
    })
}

/// A keyboard that is an interface of a device which is a mouse too.
fn combined(world: &World<'_>, s: &Seen) -> bool {
    !s.mouse && world.seen.iter().any(|m| m.mouse && m.generation == s.generation)
}

impl Asking {
    /// A keyboard is in use: the built-in one is there, or a key has come from
    /// the USB one that is served. `None` while that is not known.
    fn keyboard_in_use(&self, world: &World<'_>) -> Option<bool> {
        if served(world, KEYBOARD).is_some() && (self.trusted || world.typed > self.typed_at) {
            return Some(true);
        }
        world.built_in
    }

    /// Whether a question is open, and about what kind.
    pub fn open(&self) -> Option<usize> {
        self.open.map(|(kind, _)| kind)
    }

    /// Whether anything is remembered that [`Asking::step`] is to look at
    /// though no device is on an unnamed port.
    pub fn watches(&self) -> bool {
        self.open.is_some() || self.kept.iter().any(|k| k.restore.is_some())
    }

    /// What was asked about and has left may be taken again when it is back.
    fn forget_the_left(&mut self, world: &World<'_>) {
        for (kind, kept) in self.kept.iter_mut().enumerate() {
            for entry in kept.needs_yes.iter_mut().filter(|e| e.0 != 0) {
                let there = |s: &&Seen| s.mouse == (kind == MOUSE) && s.place == entry.0;
                match (entry.1, world.seen.iter().find(there)) {
                    (None, Some(s)) => entry.1 = Some(s.connection),
                    (Some(connection), found) if found.is_none_or(|s| s.connection != connection) => {
                        *entry = (0, None);
                    }
                    _ => {}
                }
            }
        }
    }

    /// The one thing to do now.
    pub fn step(&mut self, world: &World<'_>) -> Action {
        self.forget_the_left(world);
        // With none served, what has typed is gone: also a named one, whose
        // port is never taken back.
        if served(world, KEYBOARD).is_none() {
            (self.typed_at, self.trusted) = (world.typed, false);
        }
        // A port that was given and whose device has left is taken back.
        for kind in [KEYBOARD, MOUSE] {
            let slot = world.slots[kind];
            if slot.given.is_some() && served(world, kind).is_none() {
                let kept = &mut self.kept[kind];
                (kept.passed, kept.chosen) = ([0; PLACES], false);
                if kind == KEYBOARD {
                    (self.typed_at, self.trusted) = (world.typed, false);
                }
                return Action::Back { kind, named: slot.named, old: slot.port };
            }
        }
        // The named port has its device back, whatever was taken meanwhile,
        // unless a person chose the other.
        for kind in [KEYBOARD, MOUSE] {
            let slot = world.slots[kind];
            let named = |s: &Seen| s.mouse == (kind == MOUSE) && !s.bound && s.place == slot.named;
            if slot.named != 0 && !self.kept[kind].chosen && world.seen.iter().any(named) {
                return self.give(world, kind, slot.named, None, false);
            }
        }
        // What was served before `xhci` restarted comes back first.
        for kind in [KEYBOARD, MOUSE] {
            let Some((place, until)) = self.kept[kind].restore else {
                continue;
            };
            if served(world, kind).is_some_and(|s| s.place == place) {
                self.kept[kind].restore = None;
                self.trusted |= kind == KEYBOARD;
            } else if let Some(s) = world.seen.iter().find(|s| s.mouse == (kind == MOUSE) && !s.bound && s.place == place)
            {
                let connection = s.connection;
                self.kept[kind].restore = None;
                // One a person said yes to is given back with that yes, and
                // without saying that no other is in use.
                let chosen = self.kept[kind].chosen;
                let action = self.give(world, kind, place, Some(connection), !chosen);
                self.kept[kind].chosen = chosen;
                self.trusted |= kind == KEYBOARD;
                return action;
            } else if world.now >= until {
                (self.kept[kind].restore, self.kept[kind].chosen) = (None, false);
            }
        }
        let in_use = self.keyboard_in_use(world);
        // A keyboard that is beside one in use needs a yes from here on.
        if in_use == Some(true) {
            for s in world.seen.iter().filter(|s| !s.mouse && !s.bound) {
                keep(&mut self.kept[KEYBOARD].needs_yes, (s.place, Some(s.connection)));
            }
        }
        if let Some((kind, about)) = self.open {
            let listed = world.seen.iter().any(|s| !s.bound && s.generation == about.generation && s.mouse == about.mouse);
            // With no keyboard in use nobody can answer it, and it must not
            // stand in the way of one that is then taken.
            if !listed || in_use == Some(false) {
                self.open = None;
                return Action::Withdraw { kind, place: about.place };
            }
            return Action::Wait;
        }
        let mut wait = false;
        // Keyboards first: without one no question can be answered.
        for kind in [KEYBOARD, MOUSE] {
            let kept = &self.kept[kind];
            if kept.restore.is_some() {
                wait = true;
                continue;
            }
            let current = served(world, kind);
            // One that another was used instead of is left alone only while one
            // is served: the named one leaves without its port being taken back.
            let candidates = || {
                world.seen.iter().filter(|s| {
                    s.mouse == (kind == MOUSE) && !s.bound && (current.is_none() || !kept.passed.contains(&s.place))
                })
            };
            let best = |list: &mut dyn Iterator<Item = &Seen>| {
                list.max_by_key(|s| (!combined(world, s), s.generation)).copied()
            };
            let in_use_here = if kind == MOUSE { Some(current.is_some()) } else { in_use };
            let Some(in_use_here) = in_use_here else {
                wait |= candidates().next().is_some();
                continue;
            };
            if !in_use_here {
                let unasked =
                    best(&mut candidates().filter(|s| !kept.needs_yes.iter().any(|&(place, _)| place == s.place)));
                if let Some(s) = unasked {
                    // One that was taken and has never typed makes way for one
                    // that appeared later, unless that is only a mouse's extra
                    // keyboard. The named one makes way for nothing unasked.
                    let replaces = current.is_none_or(|now| {
                        world.slots[kind].given.is_some()
                            && s.generation > now.generation
                            && (!combined(world, &s) || combined(world, now))
                    });
                    if replaces {
                        return self.give(world, kind, s.place, Some(s.connection), true);
                    }
                    continue;
                }
            }
            // A question needs a keyboard that can answer it.
            if in_use == Some(true)
                && kept.asked < QUESTIONS_MAX
                && let Some(s) = best(&mut candidates().filter(|s| !kept.refused.contains(&s.place)))
            {
                return Action::Ask { kind, place: s.place, replaces: current.is_some() };
            }
        }
        if wait { Action::Wait } else { Action::Nothing }
    }

    /// The question of an [`Action::Ask`] is on its way to the screen.
    pub fn put(&mut self, world: &World<'_>, kind: usize, place: u32) {
        let about = world.seen.iter().find(|s| s.mouse == (kind == MOUSE) && !s.bound && s.place == place);
        if let Some(&about) = about {
            self.open = Some((kind, about));
            let kept = &mut self.kept[kind];
            kept.asked = kept.asked.saturating_add(1);
            keep(&mut kept.needs_yes, (place, Some(about.connection)));
        }
    }

    /// The open question was answered. A `yes` counts only for the very device
    /// that was asked about.
    pub fn answered(&mut self, world: &World<'_>, yes: bool) -> Action {
        let Some((kind, about)) = self.open.take() else {
            return Action::Nothing;
        };
        if !yes {
            keep(&mut self.kept[kind].refused, about.place);
            return Action::Nothing;
        }
        let same = |s: &Seen| {
            !s.bound && s.mouse == about.mouse && s.place == about.place && s.generation == about.generation
        };
        if !world.seen.iter().any(same) {
            return Action::Nothing;
        }
        let kept = &mut self.kept[kind];
        kept.needs_yes.iter_mut().filter(|e| e.0 == about.place).for_each(|e| *e = (0, None));
        let action = self.give(world, kind, about.place, Some(about.connection), false);
        self.kept[kind].chosen = true;
        action
    }

    fn give(&mut self, world: &World<'_>, kind: usize, place: u32, connection: Option<u32>, say: bool) -> Action {
        let old = world.slots[kind].port;
        // A yes given before is not a yes for this one.
        self.kept[kind].chosen = false;
        if old != place && served(world, kind).is_some() {
            keep(&mut self.kept[kind].passed, old);
        }
        if kind == KEYBOARD {
            (self.typed_at, self.trusted) = (world.typed, false);
        }
        Action::Give { kind, place, connection, old, say }
    }

    /// A new controller's driver: `world` is what there was before it (the
    /// list is not looked at). The keyboard that was in use and the mouse are
    /// given back first, what needs a `yes` still does, and no question stays.
    pub fn restart(&mut self, world: &World<'_>) {
        let until = world.now.saturating_add(RESTORE_NS);
        for kind in [KEYBOARD, MOUSE] {
            let slot = world.slots[kind];
            let was = slot.port != 0
                && if kind == KEYBOARD {
                    self.trusted || world.typed > self.typed_at
                } else {
                    slot.given.is_some()
                };
            let kept = &mut self.kept[kind];
            kept.restore = was.then_some((slot.port, until)).or(kept.restore);
            // A yes lasts as long as the wait for the one it chose.
            (kept.passed, kept.chosen) = ([0; PLACES], kept.chosen && kept.restore.is_some());
            kept.needs_yes.iter_mut().filter(|e| e.0 != 0).for_each(|e| e.1 = None);
        }
        (self.typed_at, self.trusted) = (world.typed, false);
        self.open = None;
    }
}

#[cfg(test)]
mod tests;
