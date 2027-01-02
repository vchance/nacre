//! The scan code decoder and the controller's setting up.

mod common;

use console::keyboard::{Absent, Chord, Controller, Keyboard, read, set_up};
use console::terminal::Scroll;
use proptest::prelude::*;

/// The bytes `codes` give a fresh keyboard.
fn typed(codes: &[u8]) -> Vec<u8> {
    let mut keyboard = Keyboard::new();
    codes
        .iter()
        .flat_map(|&code| keyboard.code(code).as_bytes().to_vec())
        .collect()
}

/// A key pressed and released.
fn tap(key: u8) -> [u8; 2] {
    [key, key | 0x80]
}

#[test]
fn letters_digits_and_the_rest_of_the_us_layout() {
    let rows: [(&[u8], &str, &str); 4] = [
        (
            &[2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13],
            "1234567890-=",
            "!@#$%^&*()_+",
        ),
        (
            &[
                0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b,
            ],
            "qwertyuiop[]",
            "QWERTYUIOP{}",
        ),
        (
            &[
                0x1e, 0x1f, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x29,
            ],
            "asdfghjkl;'`",
            "ASDFGHJKL:\"~",
        ),
        (
            &[
                0x2b, 0x2c, 0x2d, 0x2e, 0x2f, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x39,
            ],
            "\\zxcvbnm,./ ",
            "|ZXCVBNM<>? ",
        ),
    ];
    for (keys, plain, shifted) in rows {
        let codes: Vec<u8> = keys.iter().flat_map(|&k| tap(k)).collect();
        assert_eq!(typed(&codes), plain.as_bytes());
        for shift in [0x2a, 0x36] {
            let mut with = vec![shift];
            with.extend(&codes);
            with.push(shift | 0x80);
            with.extend(&codes);
            assert_eq!(typed(&with), format!("{shifted}{plain}").as_bytes());
        }
    }
}

#[test]
fn editing_keys() {
    let codes: Vec<u8> = [0x1c, 0x0e, 0x0f, 0x01].into_iter().flat_map(tap).collect();
    assert_eq!(typed(&codes), b"\r\x7f\t\x1b");
    assert_eq!(typed(&[0xe0, 0x1c, 0xe0, 0x9c]), b"\r");
    assert_eq!(typed(&[0xe0, 0x48, 0xe0, 0xc8]), b"\x1b[A");
    assert_eq!(typed(&[0xe0, 0x53]), b"\x7f");
}

#[test]
fn control_gives_the_control_characters() {
    for control in [&[0x1d][..], &[0xe0, 0x1d][..]] {
        let mut codes = control.to_vec();
        // c, d, u, and ] which is the attention key.
        codes.extend([0x2e, 0x20, 0x16, 0x1b].into_iter().flat_map(tap));
        codes.extend(&control[..control.len() - 1]);
        codes.push(control[control.len() - 1] | 0x80);
        codes.extend(tap(0x2e));
        assert_eq!(typed(&codes), b"\x03\x04\x15\x1dc");
    }
    // Shift with it changes nothing for letters, and a digit is nothing.
    assert_eq!(typed(&[0x1d, 0x2a, 0x2e, 0x02]), b"\x03");
}

#[test]
fn caps_lock_shifts_letters_and_only_letters() {
    let mut keyboard = Keyboard::new();
    let mut bytes: Vec<u8> = Vec::new();
    let mut codes = vec![0x3a, 0x3a, 0x3a, 0xba];
    codes.extend([0x1e, 0x02].into_iter().flat_map(tap));
    // With shift held it cancels.
    codes.extend([0x2a, 0x1e, 0x9e, 0xaa]);
    codes.extend(tap(0x3a));
    codes.extend(tap(0x1e));
    for code in codes {
        bytes.extend(keyboard.code(code).as_bytes());
    }
    assert_eq!(bytes, b"A1aa");
    assert!(!keyboard.caps_lock());
}

#[test]
fn prefixes_and_noise_are_dropped() {
    // Pause, the shifts around an extended key, responses of the keyboard.
    assert_eq!(typed(&[0xe1, 0x1d, 0x45, 0xe1, 0x9d, 0xc5, 0x1e]), b"a");
    assert_eq!(typed(&[0xe0, 0x2a, 0x1e]), b"a");
    assert_eq!(typed(&[0xfa, 0xfe, 0x1e]), b"a");
    // Lost keys: what was held no longer is.
    assert_eq!(typed(&[0x2a, 0x00, 0x1e]), b"a");
}

/// The scrolls `codes` give a fresh keyboard.
fn scrolls(codes: &[u8]) -> Vec<Scroll> {
    let mut keyboard = Keyboard::new();
    codes
        .iter()
        .filter_map(|&code| keyboard.code(code).scroll())
        .collect()
}

#[test]
fn shift_with_the_page_keys_scrolls() {
    let up = [0xe0, 0x49, 0xe0, 0xc9];
    let down = [0xe0, 0x51, 0xe0, 0xd1];
    for shift in [0x2a, 0x36] {
        // Bare, and as keyboards send them: with a shift of their own released
        // before and pressed again after.
        for fake in [false, true] {
            let mut codes = vec![shift];
            for key in [up, down] {
                if fake {
                    codes.extend([0xe0, shift | 0x80]);
                }
                codes.extend(key);
                if fake {
                    codes.extend([0xe0, shift]);
                }
            }
            codes.push(shift | 0x80);
            assert_eq!(scrolls(&codes), [Scroll::Up, Scroll::Down]);
            assert_eq!(typed(&codes), b"");
        }
    }
    // Without shift, or with the fake one of Num Lock alone, they are nothing.
    assert_eq!(scrolls(&up), []);
    assert_eq!(scrolls(&[0xe0, 0x2a, 0xe0, 0x49]), []);
    assert_eq!(scrolls(&[0x2a, 0xaa, 0xe0, 0x49]), []);
    // The keypad's 9 and 3 are digits.
    assert_eq!(scrolls(&[0x2a, 0x49, 0x51]), []);
    assert_eq!(typed(&[0x2a, 0x49, 0x51]), b"93");
}

/// A controller as QEMU's and most are: a configuration byte, an output
/// buffer, commands.
struct Fake {
    configuration: u8,
    output: Vec<(u8, u8)>,
    expecting: bool,
    commands: Vec<u8>,
    translates: bool,
}

impl Fake {
    fn new(configuration: u8) -> Fake {
        Fake {
            configuration,
            output: vec![(1, 0x55)],
            expecting: false,
            commands: Vec::new(),
            translates: true,
        }
    }
}

impl Controller for Fake {
    fn status(&mut self) -> u8 {
        self.output
            .first()
            .map_or(0x1c, |&(status, _)| 0x1c | status)
    }
    fn data(&mut self) -> u8 {
        if self.output.is_empty() {
            0
        } else {
            self.output.remove(0).1
        }
    }
    fn command(&mut self, command: u8) {
        self.commands.push(command);
        match command {
            0x20 => self.output.push((1, self.configuration)),
            0x60 => self.expecting = true,
            _ => {}
        }
    }
    fn write_data(&mut self, byte: u8) {
        if core::mem::take(&mut self.expecting) {
            self.configuration = byte;
            if !self.translates {
                self.configuration &= !0x40;
            }
        } else if byte == 0xf4 {
            self.output.push((1, 0xfa));
        }
    }
}

#[test]
fn set_up_turns_translation_and_the_interrupt_on() {
    let mut fake = Fake::new(0x32);
    assert_eq!(set_up(&mut fake), Ok(()));
    assert_eq!(fake.configuration, 0x61);
    assert_eq!(fake.commands, [0xad, 0xa7, 0x20, 0x60, 0x20, 0xae]);
    assert!(fake.output.is_empty());
    fake.output = vec![(0x21, 9), (1, 0x1e)];
    // The mouse's byte is dropped.
    assert_eq!(read(&mut fake), Some(0x1e));
    assert_eq!(read(&mut fake), None);
}

#[test]
fn a_controller_that_is_not_there_or_not_right_ends_set_up() {
    struct Stuck(u8);
    impl Controller for Stuck {
        fn status(&mut self) -> u8 {
            self.0
        }
        fn data(&mut self) -> u8 {
            0xff
        }
        fn command(&mut self, _: u8) {}
        fn write_data(&mut self, _: u8) {}
    }
    assert_eq!(set_up(&mut Stuck(0xff)), Err(Absent::NoController));
    assert_eq!(read(&mut Stuck(0xff)), None);
    // Never takes a byte, then never answers.
    assert_eq!(set_up(&mut Stuck(2)), Err(Absent::Silent));
    assert_eq!(set_up(&mut Stuck(0)), Err(Absent::Silent));
    let mut fake = Fake::new(0);
    fake.translates = false;
    assert_eq!(set_up(&mut fake), Err(Absent::NoTranslation));
}

proptest! {
    #[test]
    fn any_codes(script in proptest::collection::vec(any::<u8>(), 0..300)) {
        common::invariants::keyboard(&script);
    }
}

#[test]
fn alt_tab_is_a_chord_and_no_bytes() {
    let desktop = || {
        let mut keyboard = Keyboard::new();
        keyboard.set_chords(true);
        keyboard
    };
    let chords = |codes: &[u8]| {
        let mut keyboard = desktop();
        codes.iter().filter_map(|&code| keyboard.code(code).chord()).collect::<Vec<_>>()
    };
    let bytes = |codes: &[u8]| {
        let mut keyboard = desktop();
        codes.iter().flat_map(|&code| keyboard.code(code).as_bytes().to_vec()).collect::<Vec<_>>()
    };
    // Left Alt, and the right one with Shift.
    let next = [0x38, 0x0f, 0x8f, 0xb8];
    let before = [0x2a, 0xe0, 0x38, 0x0f, 0x8f, 0xe0, 0xb8, 0xaa];
    assert_eq!(chords(&next), [Chord::Next]);
    assert_eq!(chords(&before), [Chord::Before]);
    assert_eq!(bytes(&next), b"");
    assert_eq!(bytes(&before), b"");
    // Where there is no desktop, Alt-Tab is Tab as it was.
    assert_eq!(typed(&next), b"\t");
    // Alt released, Tab is Tab again.
    assert_eq!(typed(&[0x38, 0xb8, 0x0f, 0x8f]), b"\t");
    assert_eq!(chords(&[0x38, 0xb8, 0x0f]), []);
}
