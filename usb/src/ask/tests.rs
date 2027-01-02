//! The choice in single orders, and a model that plugs, pulls, restarts, types
//! and answers at random.

extern crate std;

use std::vec::Vec;

use super::*;

fn kbd(place: u32, generation: u32) -> Seen {
    Seen { place, generation, connection: 1, mouse: false, bound: false }
}

fn mouse(place: u32, generation: u32) -> Seen {
    Seen { mouse: true, ..kbd(place, generation) }
}

fn bound(s: Seen) -> Seen {
    Seen { bound: true, ..s }
}

fn given(port: u32) -> Slot {
    Slot { named: 0, port, given: Some(1) }
}

fn world<'a>(seen: &'a [Seen], slots: [Slot; 2], built_in: bool, typed: u32) -> World<'a> {
    World { seen, slots, built_in: Some(built_in), typed, now: 0 }
}

const NONE: [Slot; 2] = [Slot { named: 0, port: 0, given: None }; 2];

fn take(kind: usize, place: u32) -> Action {
    Action::Give { kind, place, connection: Some(1), old: 0, say: true }
}

#[test]
fn the_only_one_is_taken_and_another_is_asked_about() {
    let seen = [kbd(2, 1)];
    assert_eq!(Asking::default().step(&world(&seen, NONE, false, 0)), take(KEYBOARD, 2));
    let asked = Action::Ask { kind: KEYBOARD, place: 2, replaces: false };
    assert_eq!(Asking::default().step(&world(&seen, NONE, true, 0)), asked);
    let pending = World { built_in: None, ..world(&seen, NONE, false, 0) };
    assert_eq!(Asking::default().step(&pending), Action::Wait);
    let two = [bound(mouse(3, 1)), mouse(4, 2)];
    let slots = [Slot::default(), given(3)];
    let asked = Action::Ask { kind: MOUSE, place: 4, replaces: true };
    assert_eq!(Asking::default().step(&world(&two, slots, true, 0)), asked);
}

#[test]
fn a_keyboard_alone_goes_before_a_mouses_extra_one_and_a_later_one_replaces_the_untyped() {
    let seen = [kbd(2, 1), kbd(3, 9), mouse(3, 9)];
    assert_eq!(Asking::default().step(&world(&seen, NONE, false, 0)), take(KEYBOARD, 2));
    let later = [bound(kbd(2, 1)), kbd(3, 9)];
    let slots = [given(2), Slot::default()];
    let replaced = Action::Give { kind: KEYBOARD, place: 3, connection: Some(1), old: 2, say: true };
    assert_eq!(Asking::default().step(&world(&later, slots, false, 0)), replaced);
}

#[test]
fn a_mouse_question_nobody_can_answer_does_not_stand_in_the_way() {
    // No built-in keyboard, two mice: the second is not asked about.
    let seen = [bound(mouse(3, 1)), mouse(4, 2)];
    let slots = [Slot::default(), given(3)];
    let mut asking = Asking::default();
    assert_eq!(asking.step(&world(&seen, slots, false, 0)), Action::Nothing);
    // A keyboard plugged in then is taken.
    let seen = [bound(mouse(3, 1)), mouse(4, 2), kbd(5, 3)];
    assert_eq!(asking.step(&world(&seen, slots, false, 0)), take(KEYBOARD, 5));
}

#[test]
fn a_keyboard_that_drops_wins_over_the_one_asked_about() {
    let mut asking = Asking::default();
    let seen = [bound(kbd(2, 1)), kbd(3, 2)];
    let slots = [given(2), Slot::default()];
    let w = world(&seen, slots, false, 5);
    assert_eq!(asking.step(&w), Action::Ask { kind: KEYBOARD, place: 3, replaces: true });
    asking.put(&w, KEYBOARD, 3);
    // The one in use leaves: its port is taken back, and the question goes.
    let seen = [kbd(3, 2)];
    assert_eq!(asking.step(&world(&seen, slots, false, 5)), Action::Back { kind: KEYBOARD, named: 0, old: 2 });
    assert_eq!(asking.step(&world(&seen, NONE, false, 5)), Action::Withdraw { kind: KEYBOARD, place: 3 });
    // The one asked about is not taken unasked.
    assert_eq!(asking.step(&world(&seen, NONE, false, 5)), Action::Nothing);
    let back = [kbd(3, 2), Seen { connection: 2, ..kbd(2, 7) }];
    let taken = Action::Give { kind: KEYBOARD, place: 2, connection: Some(2), old: 0, say: true };
    assert_eq!(asking.step(&world(&back, NONE, false, 5)), taken);
}

#[test]
fn after_a_restart_the_one_in_use_comes_back_first_and_stays_in_use() {
    let mut asking = Asking::default();
    let seen = [bound(kbd(6, 1)), kbd(8, 2)];
    let slots = [given(6), Slot::default()];
    let w = world(&seen, slots, false, 5);
    asking.put(&w, KEYBOARD, 8);
    asking.restart(&w);
    // Only the other is listed yet: nothing, for a while.
    let other = [kbd(8, 1)];
    assert_eq!(asking.step(&world(&other, NONE, false, 5)), Action::Wait);
    let both = [kbd(8, 1), kbd(6, 2)];
    assert_eq!(asking.step(&world(&both, NONE, false, 5)), take(KEYBOARD, 6));
    // It has not typed since, and the other is asked about all the same.
    let served = [kbd(8, 1), bound(kbd(6, 3))];
    let asked = Action::Ask { kind: KEYBOARD, place: 8, replaces: true };
    assert_eq!(asking.step(&world(&served, slots, false, 5)), asked);
    // And if the one in use never comes back, the other is still not taken.
    let mut asking = Asking::default();
    asking.put(&w, KEYBOARD, 8);
    asking.restart(&w);
    let late = World { now: RESTORE_NS, ..world(&other, NONE, false, 5) };
    assert_eq!(asking.step(&late), Action::Nothing);
}

#[test]
fn a_yes_over_the_named_one_lasts_over_a_restart() {
    let mut asking = Asking::default();
    let named = |port, given| [Slot { named: 2, port, given }, Slot::default()];
    let seen = [bound(kbd(2, 1)), kbd(8, 2)];
    let w = world(&seen, named(2, None), false, 5);
    asking.put(&w, KEYBOARD, 8);
    let yes = Action::Give { kind: KEYBOARD, place: 8, connection: Some(1), old: 2, say: false };
    assert_eq!(asking.answered(&w, true), yes);
    let chosen = [kbd(2, 3), bound(kbd(8, 4))];
    asking.restart(&world(&chosen, named(8, Some(1)), false, 9));
    let listed = [bound(kbd(2, 1)), kbd(8, 2)];
    let back = Action::Give { kind: KEYBOARD, place: 8, connection: Some(1), old: 2, say: false };
    assert_eq!(asking.step(&world(&listed, named(2, None), false, 9)), back);
}

#[test]
fn the_named_port_has_its_keyboard_back() {
    let named = Slot { named: 0x31, port: 0x31, given: None };
    let mut asking = Asking::default();
    // Another is taken while the named one is out.
    let seen = [kbd(8, 1)];
    let w = world(&seen, [named, Slot::default()], false, 0);
    let taken = Action::Give { kind: KEYBOARD, place: 8, connection: Some(1), old: 0x31, say: true };
    assert_eq!(asking.step(&w), taken);
    // It arrives, listed as unnamed, and gets its port back at once.
    let seen = [bound(kbd(8, 2)), kbd(0x31, 3)];
    let slots = [Slot { named: 0x31, port: 8, given: Some(1) }, Slot::default()];
    let back = Action::Give { kind: KEYBOARD, place: 0x31, connection: None, old: 8, say: false };
    assert_eq!(asking.step(&world(&seen, slots, false, 9)), back);
}

#[test]
fn a_yes_counts_only_for_the_device_asked_about() {
    let mut asking = Asking::default();
    let seen = [kbd(3, 1)];
    let w = world(&seen, NONE, true, 0);
    asking.put(&w, KEYBOARD, 3);
    let swapped = [Seen { connection: 2, ..kbd(3, 2) }];
    assert_eq!(asking.answered(&world(&swapped, NONE, true, 0), true), Action::Nothing);
}

#[test]
fn a_no_holds_and_questions_are_bounded() {
    let mut asking = Asking::default();
    for n in 0..u32::from(QUESTIONS_MAX) {
        let seen = [kbd(2 + n, n + 1)];
        let w = world(&seen, NONE, true, 0);
        assert!(matches!(asking.step(&w), Action::Ask { .. }));
        asking.put(&w, KEYBOARD, 2 + n);
        assert_eq!(asking.answered(&w, false), Action::Nothing);
        assert_eq!(asking.step(&w), Action::Nothing);
    }
    let seen = [kbd(20, 30)];
    assert_eq!(asking.step(&world(&seen, NONE, true, 0)), Action::Nothing);
}

// The model: what is plugged in, what `xhci` and the root task would make of
// it, and what is true whatever the rule remembers.

const PLUGS: [u32; 5] = [2, 3, 4, 5, 6];
/// The place the boot options name, where they name one.
const NAMED: u32 = 2;

#[derive(Clone, Copy, Default)]
struct Plug {
    there: bool,
    keyboard: bool,
    mouse: bool,
    generation: u32,
    connection: u32,
}

#[derive(Clone)]
struct Model {
    asking: Asking,
    plugs: [Plug; PLUGS.len()],
    slots: [Slot; 2],
    built_in: bool,
    typed: u32,
    now: u64,
    generations: u32,
    /// The connection of the served keyboard that a person has typed on, or
    /// that came back as that one: the truth `keyboard_in_use` is to match.
    in_use: Option<(u32, u32)>,
    /// The one that was in use at the last restart, while it stays plugged in
    /// and the wait lasts.
    awaited: Option<(u32, u64)>,
    chosen: bool,
    /// What was done, for a failure to say: the choice and the place drawn.
    history: Vec<(u64, usize, u64)>,
}

impl Model {
    fn new(built_in: bool, named: bool) -> Model {
        let keyboard = Slot { named: if named { NAMED } else { 0 }, port: if named { NAMED } else { 0 }, given: None };
        Model {
            asking: Asking::default(),
            plugs: Default::default(),
            slots: [keyboard, Slot::default()],
            built_in,
            typed: 0,
            now: 0,
            generations: 0,
            in_use: None,
            awaited: None,
            chosen: false,
            history: Vec::new(),
        }
    }

    fn seen(&self) -> Vec<Seen> {
        let mut out = Vec::new();
        for (plug, &place) in self.plugs.iter().zip(&PLUGS) {
            for (there, mouse) in [(plug.keyboard, false), (plug.mouse, true)] {
                if plug.there && there {
                    out.push(Seen {
                        place,
                        generation: plug.generation,
                        connection: plug.connection,
                        mouse,
                        bound: self.slots[usize::from(mouse)].port == place,
                    });
                }
            }
        }
        out
    }

    fn plug(&mut self, at: usize, kind: u64) {
        self.generations += 1;
        let plug = &mut self.plugs[at];
        (plug.there, plug.keyboard, plug.mouse) = (true, kind != 1, kind != 0);
        plug.generation = self.generations;
        plug.connection += 1;
    }

    fn pull(&mut self, at: usize) {
        self.plugs[at].there = false;
        if self.in_use.is_some_and(|(place, _)| place == PLUGS[at]) {
            self.in_use = None;
        }
        // The wait after a restart stays: a port is all that is known of the
        // device then (the gap `docs/design-usb.md` 5.2 names).
    }

    fn served_keyboard(&self) -> Option<(u32, u32)> {
        let slot = self.slots[KEYBOARD];
        self.plugs
            .iter()
            .zip(&PLUGS)
            .find(|(p, place)| {
                p.there && p.keyboard && **place == slot.port && slot.given.is_none_or(|c| c == p.connection)
            })
            .map(|(p, &place)| (place, p.connection))
    }

    fn type_a_key(&mut self) {
        if let Some(served) = self.served_keyboard() {
            self.typed += 1;
            self.in_use = Some(served);
        }
    }

    fn restart(&mut self) {
        let seen = self.seen();
        let was = self.in_use.map(|(place, _)| (place, self.now + RESTORE_NS));
        self.asking.restart(&world_of(self, &seen));
        self.awaited = was.or(self.awaited);
        self.in_use = None;
        // A yes lasts with the wait for the one it chose.
        self.chosen &= self.awaited.is_some();
        // The ports are the named ones again; connections start anew.
        for slot in &mut self.slots {
            (slot.port, slot.given) = (slot.named, None);
        }
    }

    fn step(&mut self, answer: Option<bool>) -> Action {
        let seen = self.seen();
        let slots = self.slots;
        let built_in = self.built_in;
        let w = World { seen: &seen, slots, built_in: Some(built_in), typed: self.typed, now: self.now };
        let mut action = Action::Nothing;
        if let (Some(yes), Some(_)) = (answer, self.asking.open()) {
            // Only a keyboard in use can answer.
            if built_in || self.in_use.is_some() {
                action = self.asking.answered(&w, yes);
            }
        }
        if action == Action::Nothing {
            action = self.asking.step(&w);
        }
        // A named keyboard that was restored is in use again.
        if let Some((place, _)) = self.awaited
            && let Some(served) = self.served_keyboard()
            && served.0 == place
        {
            (self.in_use, self.awaited) = (Some(served), None);
        }
        match action {
            Action::Ask { kind, place, .. } => {
                assert!(
                    built_in || self.in_use.is_some(),
                    "a question nobody can answer: {action:?} {slots:?} {seen:?} typed {} awaited {:?} {:?}\n{:?}",
                    self.typed,
                    self.awaited,
                    self.asking,
                    self.history
                );
                self.asking.put(&w, kind, place);
            }
            Action::Back { kind, named, .. } => {
                (self.slots[kind].port, self.slots[kind].given) = (named, None);
                if kind == KEYBOARD {
                    (self.in_use, self.chosen) = (None, false);
                }
            }
            Action::Give { kind, place, connection, say, .. } => {
                let asked = answer == Some(true) && !say && connection.is_some();
                let restored = self.awaited.is_some_and(|(p, _)| p == place);
                if kind == KEYBOARD && restored {
                    // Given back, with or without saying: the wait is over.
                    self.awaited = None;
                } else if kind == KEYBOARD && say {
                    {
                        assert!(!built_in && self.in_use.is_none(), "a second keyboard unasked: {place}");
                        assert!(
                            self.awaited.is_none_or(|(_, until)| self.now >= until),
                            "another before the keyboard that was in use: {place}"
                        );
                    }
                }
                self.slots[kind] = Slot { port: place, given: connection, ..self.slots[kind] };
                if kind == KEYBOARD {
                    self.chosen = asked || restored && self.chosen;
                    self.in_use = None;
                    if restored {
                        self.in_use = connection.map(|c| (place, c));
                    }
                }
            }
            Action::Nothing | Action::Wait | Action::Withdraw { .. } => {}
        }
        action
    }

    /// Looks until there is nothing left to do.
    fn settle(&mut self) {
        for _ in 0..100 {
            match self.step(None) {
                Action::Nothing => return,
                Action::Wait if self.asking.open().is_some() => return,
                Action::Wait => self.now += RESTORE_NS,
                _ => {}
            }
        }
        panic!("it never settles");
    }

    fn check(&self) {
        let mut m = self.clone();
        m.settle();
        let slot = m.slots[KEYBOARD];
        let named_there = m.plugs[0].there && m.plugs[0].keyboard;
        if slot.named != 0 && named_there && !m.chosen {
            assert_eq!(slot.port, slot.named, "the named keyboard is not served");
        }
        if !m.built_in && m.in_use.is_none() {
            assert_ne!(m.asking.open(), Some(KEYBOARD), "a question nobody can answer stays");
        }
        // Nobody is locked out: without a keyboard to type on, plugging every
        // one in again gets one served.
        if !m.built_in && m.served_keyboard().is_none() {
            let there: Vec<usize> = (0..PLUGS.len()).filter(|&i| m.plugs[i].there && m.plugs[i].keyboard).collect();
            for &i in &there {
                let kind = if m.plugs[i].mouse { 2 } else { 0 };
                m.pull(i);
                m.settle();
                m.plug(i, kind);
            }
            m.settle();
            assert!(
                there.is_empty() || m.served_keyboard().is_some(),
                "locked out: {:?} {:?} {:?}\n{:?}",
                m.slots,
                m.seen(),
                m.asking,
                m.history
            );
        }
    }
}

fn world_of<'a>(m: &Model, seen: &'a [Seen]) -> World<'a> {
    World { seen, slots: m.slots, built_in: Some(m.built_in), typed: m.typed, now: m.now }
}

#[test]
fn whatever_is_plugged_pulled_restarted_and_answered() {
    let mut state = 0x2027_0102_u64;
    let mut random = move |below: u64| {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) % below
    };
    for run in 0..4000u64 {
        let mut m = Model::new(run % 4 == 0, run % 3 == 0);
        for _ in 0..80 {
            let choice = random(16);
            let (at, kind) = (random(PLUGS.len() as u64) as usize, random(3));
            m.history.push((choice, at, kind));
            match choice {
                0..=2 => {
                    if !m.plugs[at].there {
                        m.plug(at, kind);
                        // The list is read on every change.
                        drop(m.step(None));
                    }
                }
                3 | 4 => {
                    m.pull(at);
                    drop(m.step(None));
                }
                5 => m.restart(),
                6 | 7 => m.type_a_key(),
                8 => drop(m.step(Some(true))),
                9 => drop(m.step(Some(false))),
                10 => m.now += RESTORE_NS / 3,
                _ => drop(m.step(None)),
            }
            m.check();
        }
    }
}
