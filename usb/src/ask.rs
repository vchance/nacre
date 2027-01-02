//! Whether a keyboard or a mouse on a port the boot options do not name is
//! used (`docs/design-usb.md` 5.2, the owner's decision of 2027-01-02): without
//! a question where no other of its kind is in use, after a typed `yes` from a
//! keyboard that is in use otherwise. Nothing here does anything: the root
//! task asks [`Rule::step`] what is to be done with the list it has.

/// Questions about one kind that are put in one start, at most. After them a
/// device is listed only.
pub const QUESTIONS_MAX: u8 = 4;
/// Places remembered as refused, and as passed over.
const PLACES: usize = 8;

/// A keyboard or a mouse on a port that is not named.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Candidate {
    /// Its port path's word.
    pub place: u32,
    /// Higher for one that appeared later.
    pub generation: u32,
    /// The connection of its place.
    pub connection: u32,
    /// A keyboard that is an interface of a device which is a mouse too.
    pub combined: bool,
}

/// The one of the kind that is served now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Current {
    pub generation: u32,
    pub combined: bool,
    /// On the port the boot options name.
    pub named: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Nothing,
    /// Use it, and say so.
    Take(Candidate),
    /// Put the question.
    Ask(Candidate),
}

/// What is remembered of one kind for one start.
#[derive(Clone, Copy, Debug, Default)]
pub struct Rule {
    /// Places a person said no to: for this start.
    refused: [u32; PLACES],
    /// Places of devices that another was used instead of: until that one
    /// leaves.
    passed: [u32; PLACES],
    asked: u8,
}

fn keep(list: &mut [u32; PLACES], place: u32) {
    if place != 0 && !list.contains(&place) {
        // Full: the oldest goes. The limit of questions still holds.
        list.rotate_left(1);
        list[PLACES - 1] = place;
    }
}

impl Rule {
    /// What is to be done. `candidates`: those listed now. `current`: the one
    /// served now. `in_use`: whether one of the kind is in use (for a keyboard:
    /// a key has come from it, or the built-in one is there); `None` while that
    /// is not known yet, and then nothing is done.
    pub fn step(
        &self,
        candidates: impl Iterator<Item = Candidate>,
        current: Option<Current>,
        in_use: Option<bool>,
    ) -> Step {
        let Some(in_use) = in_use else {
            return Step::Nothing;
        };
        let best = candidates
            .filter(|c| !self.refused.contains(&c.place) && !self.passed.contains(&c.place))
            .max_by_key(|c| (!c.combined, c.generation));
        let Some(best) = best else {
            return Step::Nothing;
        };
        if in_use {
            return if self.asked < QUESTIONS_MAX { Step::Ask(best) } else { Step::Nothing };
        }
        match current {
            None => Step::Take(best),
            // One that was taken and has never typed makes way for one that
            // appeared later, unless that is only a mouse's extra keyboard.
            // The owner's named one makes way for nothing unasked.
            Some(now) if !now.named && best.generation > now.generation && (!best.combined || now.combined) => {
                Step::Take(best)
            }
            Some(_) => Step::Nothing,
        }
    }

    /// A question was put.
    pub fn asked(&mut self) {
        self.asked = self.asked.saturating_add(1);
    }

    /// It was not answered `yes`.
    pub fn refuse(&mut self, place: u32) {
        keep(&mut self.refused, place);
    }

    /// Another is used instead of the one at `place`.
    pub fn pass_over(&mut self, place: u32) {
        keep(&mut self.passed, place);
    }

    /// The one that was used instead has left.
    pub fn left(&mut self) {
        self.passed = [0; PLACES];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(place: u32, generation: u32, combined: bool) -> Candidate {
        Candidate { place, generation, connection: 1, combined }
    }

    fn now(generation: u32, combined: bool, named: bool) -> Option<Current> {
        Some(Current { generation, combined, named })
    }

    #[test]
    fn nothing_while_it_is_not_known_whether_one_is_in_use() {
        assert_eq!(Rule::default().step([at(2, 1, false)].into_iter(), None, None), Step::Nothing);
    }

    #[test]
    fn the_only_one_is_taken_and_another_is_asked_about() {
        let rule = Rule::default();
        let one = at(2, 1, false);
        assert_eq!(rule.step([one].into_iter(), None, Some(false)), Step::Take(one));
        assert_eq!(rule.step([one].into_iter(), None, Some(true)), Step::Ask(one));
        assert_eq!(rule.step([one].into_iter(), now(0, false, false), Some(true)), Step::Ask(one));
    }

    #[test]
    fn a_keyboard_alone_goes_before_a_mouses_extra_one() {
        let (real, extra) = (at(2, 1, false), at(3, 9, true));
        assert_eq!(Rule::default().step([extra, real].into_iter(), None, Some(false)), Step::Take(real));
        assert_eq!(Rule::default().step([extra].into_iter(), now(1, false, false), Some(false)), Step::Nothing);
    }

    #[test]
    fn a_later_one_replaces_one_that_never_typed_but_not_the_named() {
        let later = at(3, 9, false);
        assert_eq!(Rule::default().step([later].into_iter(), now(1, false, false), Some(false)), Step::Take(later));
        assert_eq!(Rule::default().step([later].into_iter(), now(1, false, true), Some(false)), Step::Nothing);
        assert_eq!(Rule::default().step([later].into_iter(), now(10, false, false), Some(false)), Step::Nothing);
    }

    #[test]
    fn a_no_holds_and_questions_are_bounded() {
        let mut rule = Rule::default();
        rule.refuse(2);
        assert_eq!(rule.step([at(2, 5, false)].into_iter(), None, Some(true)), Step::Nothing);
        assert_eq!(rule.step([at(2, 5, false)].into_iter(), None, Some(false)), Step::Nothing);
        for _ in 0..QUESTIONS_MAX {
            rule.asked();
        }
        assert_eq!(rule.step([at(3, 6, false)].into_iter(), None, Some(true)), Step::Nothing);
    }

    #[test]
    fn one_passed_over_comes_back_when_the_other_leaves() {
        let mut rule = Rule::default();
        rule.pass_over(2);
        assert_eq!(rule.step([at(2, 5, false)].into_iter(), None, Some(false)), Step::Nothing);
        rule.left();
        assert_eq!(rule.step([at(2, 5, false)].into_iter(), None, Some(false)), Step::Take(at(2, 5, false)));
    }
}
