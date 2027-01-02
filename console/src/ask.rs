//! The console's part of the question about a keyboard or mouse on a port that
//! is not named (`docs/design-usb.md` 5.2): the one question there is at a
//! time, the line typed at it, and whether the built-in keyboard is there. The
//! program around it prints and feeds it; only keys of the screen's keyboards
//! are fed, never the serial port's.

use crate::protocol::{Device, device};

/// How long the built-in keyboard has to answer an echo.
pub const ECHO_NS: u64 = 500_000_000;
const ENTER: [u8; 2] = [b'\r', b'\n'];
const ESCAPE: u8 = 0x1b;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Built {
    /// Nobody has asked yet.
    #[default]
    NotAsked,
    /// The echo is out, until this time; and whether it is the second.
    Echo(u64, bool),
    There,
    NotThere,
}

#[derive(Clone, Copy, Debug)]
struct Open {
    device: Device,
    shown: bool,
}

/// What a key fed to the question came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fed {
    /// There is no question on the screen: the key is not the question's.
    Not,
    /// Taken; this is to be shown of it (0: nothing).
    Taken(u8),
    /// The question is answered: `true` for `yes`.
    Answered(bool),
}

#[derive(Debug, Default)]
pub struct Question {
    open: Option<Open>,
    answer: Option<bool>,
    line: [u8; 4],
    /// Of what was typed; past the line's room it only counts.
    len: usize,
    built: Built,
    /// The characters of a line the person is in the middle of: a question
    /// that appeared now would take the rest of it for its answer.
    begun: usize,
}

impl Question {
    /// `KEYBOARDS` at `now`: the state to reply with, and whether the echo is
    /// to be sent to the built-in keyboard. `controller`: there is one to ask.
    pub fn keyboards(&mut self, controller: bool, now: u64) -> (u8, bool) {
        match self.built {
            Built::There => (device::THERE, false),
            Built::NotThere => (device::NONE, false),
            Built::NotAsked if controller => {
                self.built = Built::Echo(now.saturating_add(ECHO_NS), false);
                (device::PENDING, true)
            }
            Built::NotAsked => {
                self.built = Built::NotThere;
                (device::NONE, false)
            }
            Built::Echo(until, _) if now < until => (device::PENDING, false),
            // One that was lost or is late does not make the keyboard absent.
            Built::Echo(_, false) => {
                self.built = Built::Echo(now.saturating_add(ECHO_NS), true);
                (device::PENDING, true)
            }
            Built::Echo(_, true) => {
                self.built = Built::NotThere;
                (device::NONE, false)
            }
        }
    }

    /// The built-in keyboard answered an echo, or a key came from it: it is
    /// there, whatever was thought before.
    pub fn built_in(&mut self) {
        self.built = Built::There;
    }

    /// Puts a question, in place of any there was.
    pub fn put(&mut self, device: Device) {
        self.open = Some(Open { device, shown: false });
        (self.answer, self.len) = (None, 0);
    }

    pub fn withdraw(&mut self) {
        (self.open, self.answer) = (None, None);
    }

    /// Whether there is a question without an answer, on the screen or not.
    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// The question that is to be written on the screen now, once: the program
    /// calls this while the text face is shown. Not before a line that is
    /// being typed has ended.
    pub fn to_show(&mut self) -> Option<Device> {
        let open = self.open.as_mut().filter(|_| self.begun == 0)?;
        (!core::mem::replace(&mut open.shown, true)).then_some(open.device)
    }

    /// The question went off the screen before it was answered: it is written
    /// again when the text face is back, and what was typed of the answer is
    /// forgotten.
    pub fn hidden(&mut self) {
        if let Some(open) = &mut self.open {
            open.shown = false;
            self.len = 0;
        }
    }

    /// The editor holds no line any more, whatever was typed for it.
    pub fn line_over(&mut self) {
        self.begun = 0;
    }

    /// One key's bytes that went to the text's line, and to no question. Not
    /// what a window or the space got, nor the console's own keys: the program
    /// does not say those.
    pub fn line(&mut self, key: &[u8]) {
        // An arrow or a function key puts no character on the line.
        if key.len() > 1 && key[0] == ESCAPE {
            return;
        }
        for &byte in key {
            match byte {
                // Enter, Ctrl-C, Ctrl-D and Ctrl-U leave no line behind them.
                b'\r' | b'\n' | 0x03 | 0x04 | 0x15 => self.begun = 0,
                0x08 | 0x7f => self.begun = self.begun.saturating_sub(1),
                b' '..=b'~' => self.begun = self.begun.saturating_add(1),
                _ => {}
            }
        }
    }

    /// One byte typed on a screen's keyboard.
    pub fn typed(&mut self, byte: u8) -> Fed {
        if !self.open.is_some_and(|o| o.shown) {
            return Fed::Not;
        }
        let answered = |this: &mut Question, yes: bool| {
            (this.open, this.answer) = (None, Some(yes));
            Fed::Answered(yes)
        };
        if ENTER.contains(&byte) {
            let yes = self.len == 3 && &self.line[..3] == b"yes";
            return answered(self, yes);
        }
        if byte == ESCAPE {
            return answered(self, false);
        }
        if byte == 0x08 || byte == 0x7f {
            self.len = self.len.saturating_sub(1);
            return Fed::Taken(0x08);
        }
        if !byte.is_ascii_graphic() && byte != b' ' {
            return Fed::Taken(0);
        }
        if let Some(to) = self.line.get_mut(self.len) {
            *to = byte;
        }
        self.len = self.len.saturating_add(1);
        Fed::Taken(byte)
    }

    /// `POLL`: the state, and an answer is given once.
    pub fn poll(&mut self) -> u8 {
        match self.answer.take() {
            Some(true) => device::YES,
            Some(false) => device::NO,
            None if self.open.is_some() => device::OPEN,
            None => device::NONE,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked() -> Question {
        let mut q = Question::default();
        q.put(Device { what: device::ASK, mouse: true, replaces: false, place: 3 });
        q
    }

    fn line(q: &mut Question, bytes: &[u8]) -> Fed {
        bytes.iter().fold(Fed::Not, |_, &b| q.typed(b))
    }

    #[test]
    fn nothing_is_taken_before_the_question_is_on_the_screen() {
        let mut q = asked();
        assert_eq!(q.typed(b'y'), Fed::Not);
        assert!(q.to_show().is_some());
        assert!(q.to_show().is_none());
        assert_eq!(q.typed(b'y'), Fed::Taken(b'y'));
    }

    #[test]
    fn only_a_whole_line_yes_is_yes() {
        for (typed, yes) in [
            (&b"yes\r"[..], true),
            (b"yes\n", true),
            (b"yez\x7fs\r", true),
            (b"y\r", false),
            (b"yes please\r", false),
            (b"yesx\r", false),
            (b"YES\r", false),
            (b"\r", false),
            (b"ye\x1b", false),
        ] {
            let mut q = asked();
            q.to_show();
            assert_eq!(line(&mut q, typed), Fed::Answered(yes), "{typed:?}");
            assert_eq!(q.poll(), if yes { device::YES } else { device::NO });
            assert_eq!(q.poll(), device::NONE);
        }
    }

    #[test]
    fn a_withdrawn_question_has_no_answer() {
        let mut q = asked();
        q.to_show();
        assert_eq!(q.poll(), device::OPEN);
        q.withdraw();
        assert_eq!(q.typed(b'y'), Fed::Not);
        assert_eq!(q.poll(), device::NONE);
    }

    #[test]
    fn a_question_waits_for_the_line_that_is_being_typed() {
        let mut q = Question::default();
        q.line(b"l");
        q.put(Device::default());
        assert_eq!(q.to_show(), None);
        q.line(b"s");
        q.line(b"\r");
        assert_eq!(q.to_show(), Some(Device::default()));
    }

    #[test]
    fn a_line_given_up_or_left_by_a_program_holds_nothing_back() {
        for over in [&b"\x15"[..], b"\x03", b"\x04"] {
            let mut q = Question::default();
            q.line(b"q");
            q.line(over);
            q.put(Device::default());
            assert_eq!(q.to_show(), Some(Device::default()), "{over:?}");
        }
        let mut q = Question::default();
        q.line(b"q");
        q.line_over();
        q.put(Device::default());
        assert_eq!(q.to_show(), Some(Device::default()));
    }

    #[test]
    fn the_keys_that_start_no_line_do_not_hide_a_question() {
        let mut q = Question::default();
        // The text key, the Nacre key, a backspace on an empty line, an arrow,
        // and a character taken back.
        for key in [&b"\x1c"[..], b"\x1d", b"\x08", b"\x1b[A", b"x", b"\x7f"] {
            q.line(key);
        }
        q.put(Device::default());
        assert_eq!(q.to_show(), Some(Device::default()));
    }

    #[test]
    fn the_built_in_keyboard_is_there_once_it_answers_and_not_after_the_time() {
        let mut q = Question::default();
        assert_eq!(q.keyboards(true, 10), (device::PENDING, true));
        assert_eq!(q.keyboards(true, 11), (device::PENDING, false));
        q.built_in();
        assert_eq!(q.keyboards(true, 12), (device::THERE, false));
        let mut q = Question::default();
        q.keyboards(true, 10);
        // A second echo before it is taken for absent.
        assert_eq!(q.keyboards(true, 10 + ECHO_NS), (device::PENDING, true));
        assert_eq!(q.keyboards(true, 10 + 2 * ECHO_NS), (device::NONE, false));
        // A key that comes later still says that it is there.
        q.built_in();
        assert_eq!(q.keyboards(true, 20 + 2 * ECHO_NS), (device::THERE, false));
        assert_eq!(Question::default().keyboards(false, 0), (device::NONE, false));
    }
}
