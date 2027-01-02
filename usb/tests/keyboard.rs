//! The boot keyboard's reports and the boot options (`docs/design-usb.md` U9),
//! with reports and words that a stranger could write.

use nacre_usb::hid::{CODES_MAX, Keyboard, MOUSE_BYTES, Motion, REPEAT_DELAY_NS, REPEAT_NS, mouse_report};
use nacre_usb::bind::PortPath;
use nacre_usb::options::{Options, Refused, parse};

const A: u8 = 0x04;
const B: u8 = 0x05;
const CAPS: u8 = 0x39;
const UP: u8 = 0x52;
const SHIFT: u8 = 1 << 1;

fn report(modifiers: u8, keys: &[u8]) -> [u8; 8] {
    let mut report = [0; 8];
    report[0] = modifiers;
    report[2..2 + keys.len()].copy_from_slice(keys);
    report
}

fn after(keyboard: &mut Keyboard, modifiers: u8, keys: &[u8]) -> Vec<u8> {
    keyboard.report(&report(modifiers, keys), 0).as_bytes().to_vec()
}

#[test]
fn a_press_and_a_release() {
    let mut k = Keyboard::new();
    assert_eq!(after(&mut k, 0, &[A]), [0x1e]);
    assert_eq!(after(&mut k, 0, &[A]), [0u8; 0], "the same report again says nothing");
    assert_eq!(after(&mut k, 0, &[A, B]), [0x30]);
    assert_eq!(after(&mut k, 0, &[B]), [0x9e]);
    assert_eq!(after(&mut k, 0, &[]), [0xb0]);
}

#[test]
fn a_modifier_is_down_before_its_key_and_up_before_the_next() {
    let mut k = Keyboard::new();
    assert_eq!(after(&mut k, SHIFT, &[A]), [0x2a, 0x1e]);
    assert_eq!(after(&mut k, 0, &[B]), [0x9e, 0xaa, 0x30]);
}

#[test]
fn a_modifier_let_go_is_up_before_another_is_down() {
    let mut keyboard = Keyboard::new();
    after(&mut keyboard, 0x02, &[]);
    // Left shift up and left control down, in one report.
    assert_eq!(after(&mut keyboard, 0x01, &[]), [0xaa, 0x1d]);
}

#[test]
fn every_modifier_and_an_extended_key() {
    let mut k = Keyboard::new();
    assert_eq!(
        after(&mut k, 0xff, &[]),
        [0x1d, 0x2a, 0x38, 0xe0, 0x5b, 0xe0, 0x1d, 0x36, 0xe0, 0x38, 0xe0, 0x5c]
    );
    assert_eq!(k.release_all().as_bytes().len(), 12);
    assert_eq!(after(&mut k, 0, &[UP]), [0xe0, 0x48]);
    assert_eq!(k.release_all().as_bytes(), [0xe0, 0xc8]);
    assert_eq!(k.release_all().as_bytes(), [0u8; 0]);
}

#[test]
fn the_keys_of_the_table() {
    let typed = |usage| {
        let mut k = Keyboard::new();
        after(&mut k, 0, &[usage])
    };
    // The first and the last of each run, and what types nothing.
    for (usage, code) in [(0x04, 0x1e), (0x1d, 0x2c), (0x1e, 0x02), (0x27, 0x0b), (0x28, 0x1c), (0x2a, 0x0e),
        (0x2c, 0x39), (0x38, 0x35), (0x39, 0x3a), (0x45, 0x58), (0x59, 0x4f), (0x61, 0x49), (0x64, 0x56)] {
        assert_eq!(typed(usage), [code], "usage {usage:#x}");
    }
    for usage in [0x00, 0x46, 0x48, 0x66, 0xa5, 0xe0, 0xe7, 0xff] {
        assert_eq!(typed(usage), [0u8; 0], "usage {usage:#x}");
    }
}

#[test]
fn rollover_keeps_the_keys_and_follows_the_modifiers() {
    for error in [1, 2, 3] {
        let mut k = Keyboard::new();
        assert_eq!(after(&mut k, 0, &[A]), [0x1e]);
        assert_eq!(after(&mut k, SHIFT, &[error; 6]), [0x2a]);
        assert_eq!(after(&mut k, SHIFT, &[B, error]), [0u8; 0], "no key of such a report is believed");
        assert_eq!(after(&mut k, 0, &[A]), [0xaa]);
        assert_eq!(after(&mut k, 0, &[]), [0x9e]);
    }
}

#[test]
fn a_key_twice_in_an_array_is_one_key() {
    let mut k = Keyboard::new();
    assert_eq!(after(&mut k, 0, &[A, A, A]), [0x1e]);
    assert_eq!(after(&mut k, 0, &[]), [0x9e]);
}

#[test]
fn a_short_report_changes_nothing_and_a_long_one_is_cut() {
    let mut k = Keyboard::new();
    assert_eq!(after(&mut k, SHIFT, &[A]), [0x2a, 0x1e]);
    for length in 0..8 {
        assert_eq!(k.report(&[0; 8][..length], 0).as_bytes(), [0u8; 0]);
    }
    let mut long = [B; 64];
    long[..8].copy_from_slice(&report(SHIFT, &[A]));
    assert_eq!(k.report(&long, 0).as_bytes(), [0u8; 0]);
}

#[test]
fn a_held_key_repeats_until_it_is_up() {
    let mut k = Keyboard::new();
    let _ = k.report(&report(0, &[A]), 1000);
    assert_eq!(k.next_repeat(), Some(1000 + REPEAT_DELAY_NS));
    assert_eq!(k.tick(999 + REPEAT_DELAY_NS).as_bytes(), [0u8; 0]);
    let late = 5 * REPEAT_DELAY_NS;
    assert_eq!(k.tick(late).as_bytes(), [0x1e], "once, however late");
    assert_eq!(k.tick(late).as_bytes(), [0u8; 0]);
    assert_eq!(k.tick(late + REPEAT_NS).as_bytes(), [0x1e]);
    // A modifier leaves the repeat alone, a new key takes it.
    let _ = k.report(&report(SHIFT, &[A]), late);
    assert_eq!(k.tick(2 * late).as_bytes(), [0x1e]);
    let _ = k.report(&report(SHIFT, &[A, B]), 3 * late);
    assert_eq!(k.tick(4 * late).as_bytes(), [0x30]);
    // The key that repeats goes: the one still held does not take over.
    let _ = k.report(&report(SHIFT, &[A]), 4 * late);
    assert_eq!(k.next_repeat(), None);
    let _ = k.report(&report(0, &[B]), 0);
    let _ = k.release_all();
    assert_eq!(k.next_repeat(), None);
    assert_eq!(k.tick(u64::MAX).as_bytes(), [0u8; 0]);
}

#[test]
fn a_stopped_repeat_keeps_the_key_and_the_next_report_corrects_it() {
    let mut keyboard = Keyboard::new();
    after(&mut keyboard, 0, &[A]);
    keyboard.stop_repeat();
    assert_eq!(keyboard.next_repeat(), None);
    assert!(keyboard.tick(u64::MAX).as_bytes().is_empty());
    // Still held: its release is said, though its own report was lost.
    assert_eq!(after(&mut keyboard, 0, &[B]), [0x9e, 0x30]);
    assert!(keyboard.next_repeat().is_some());
}

#[test]
fn a_lock_key_and_a_modifier_do_not_repeat() {
    let mut k = Keyboard::new();
    let _ = k.report(&report(0, &[A]), 0);
    let _ = k.report(&report(0, &[A, CAPS]), 0);
    assert_eq!(k.next_repeat(), None);
    let _ = k.release_all();
    let _ = k.report(&report(SHIFT, &[]), 0);
    assert_eq!(k.next_repeat(), None);
}

#[test]
fn a_flood_of_nonsense_stays_in_bounds_and_leaves_nothing_down() {
    let mut k = Keyboard::new();
    // The codes of what is down, from what was given out.
    let mut down = std::collections::BTreeSet::new();
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut note = |codes: &[u8]| {
        assert!(codes.len() <= CODES_MAX);
        let mut extended = false;
        for &code in codes {
            if code == 0xe0 {
                extended = true;
                continue;
            }
            assert!(code != 0 && code != 0xff && code != 0xe1, "the decoder's own bytes");
            let key = (std::mem::take(&mut extended), code & 0x7f);
            // Two usages share this one's code (the key beside Enter); no
            // modifier's is among them.
            if key == (false, 0x2b) {
                continue;
            }
            if code & 0x80 == 0 {
                assert!(down.insert(key), "pressed twice");
            } else {
                assert!(down.remove(&key), "released what was not down");
            }
        }
    };
    for n in 0..200_000u64 {
        let mut bytes = random().to_le_bytes();
        // Often few keys, so that they are held over several reports.
        if n % 3 != 0 {
            for b in &mut bytes[2..] {
                *b %= if n % 3 == 1 { 8 } else { 0x70 };
            }
        }
        let length = (random() % 9) as usize;
        let length = if n % 17 == 0 { length } else { 8 };
        note(k.report(&bytes[..length], n).as_bytes());
    }
    note(k.release_all().as_bytes());
    assert!(down.is_empty(), "{down:?}");
}

#[test]
fn the_port_is_named_only_by_a_word_that_is_understood() {
    let keyboard = |text: &str| parse(text.as_bytes()).keyboard;
    assert_eq!(parse(b""), Options {
        off: false,
        nvme_off: false,
        not_opened: false,
        cut: false,
        unknown: false,
        keyboard: Ok(None),
        net: Ok(None),
        mouse: Ok(None)
    });
    let at = |text| Ok(PortPath::parse(text));
    assert_eq!(keyboard("usb-keyboard=5"), at("5"));
    assert_eq!(keyboard("trusted-dma=0:1.0 usb-keyboard=12 # usb-keyboard=3\nusb-keyboard=12"), at("12"));
    assert_eq!(keyboard("#usb-keyboard=5"), Ok(None));
    assert_eq!(keyboard("usb-keyboard=5\nusb-keyboard=6"), Err(Refused::Twice));
    // A hub's port is the whole path, and another word is another port.
    assert_eq!(keyboard("usb-keyboard=3.1.4"), at("3.1.4"));
    assert_eq!(keyboard("usb-keyboard=3.1 usb-keyboard=3"), Err(Refused::Twice));
    for wrong in ["", "0", "05", "+5", "256", "3.", "3.16", "3.1.1.1.1.1.1", "x", "5,6", "-1"] {
        assert_eq!(keyboard(&format!("usb-keyboard={wrong}")), Err(Refused::NotAPath), "{wrong:?}");
    }
    assert_eq!(keyboard("usb-keyboard=5 usb-keyboard=x"), Err(Refused::Twice));
    assert!(parse(b"usb=off").off);
    assert!(parse(b"usb-keyboard=5 usb=off").off);
    assert!(!parse(b"usb=of usb=on # usb=off").off);
    // `nvme=off` is a word of its own, and says nothing of USB.
    let nvme = parse(b"usb-keyboard=5\r\nnvme=off\n");
    assert!(nvme.nvme_off && !nvme.off);
    assert!(!parse(b"usb=off nvme=on # nvme=off").nvme_off);
    // What a Windows editor may put first hides no word.
    assert!(parse(b"\xef\xbb\xbfnvme=off").nvme_off);
    assert!(parse(b"\xef\xbb\xbfusb=off").off);
    // Anything said of the drive and not understood switches it off.
    for meant in [&b"NVMe=Off"[..], b"nvme=of", b"nvme", b"nvme=off.", b"NVME=ON"] {
        assert!(parse(meant).nvme_off, "{meant:?}");
    }
    // Known words, the kernel's among them, are not unknown; a typing mistake
    // and another encoding are.
    assert!(!parse(b"usb=off nvme=off usb-net=1 trusted-dma=0:1.0 hot-plug-ports=0:1.0 shared-groups=off").unknown);
    assert!(parse(b"nmve=off").unknown && !parse(b"nmve=off").nvme_off);
    assert!(parse(b"\xff\xfen\0v\0m\0e\0").unknown);
    let said = parse(b"\nnacre-options=secure-boot\nnacre-options=cut");
    assert!(said.not_opened && said.cut && !said.unknown);
    assert!(parse(b"nacre-options=unread").cut);
}

#[test]
fn the_network_port_is_named_by_the_same_rule() {
    use nacre_usb::bind::PortPath;
    use nacre_usb::options::{Refused, parse};
    let named = parse(b"usb-keyboard=2 usb-net=3.1\n");
    assert_eq!(named.net, Ok(PortPath::parse("3.1")));
    assert_eq!(named.keyboard, Ok(PortPath::parse("2")));
    assert_eq!(parse(b"usb-net=4 # usb-net=5").net, Ok(PortPath::parse("4")));
    assert_eq!(parse(b"usb-net=4 usb-net=4").net, Ok(PortPath::parse("4")));
    assert_eq!(parse(b"usb-net=4\nusb-net=5").net, Err(Refused::NetTwice));
    assert_eq!(parse(b"usb-net=04 usb-net=4").net, Err(Refused::NetNotAPath));
    assert_eq!(parse(b"usb-net= usb-keyboard=2").net, Err(Refused::NetNotAPath));
    assert_eq!(parse(b"").net, Ok(None));
}

#[test]
fn the_mouse_port_is_named_by_the_same_rule() {
    let named = parse(b"usb-keyboard=2 usb-mouse=3.1\n");
    assert_eq!(named.mouse, Ok(PortPath::parse("3.1")));
    assert_eq!(named.keyboard, Ok(PortPath::parse("2")));
    assert!(!named.unknown);
    assert_eq!(parse(b"usb-mouse=4 # usb-mouse=5").mouse, Ok(PortPath::parse("4")));
    assert_eq!(parse(b"usb-mouse=4\nusb-mouse=5").mouse, Err(Refused::MouseTwice));
    assert_eq!(parse(b"usb-mouse=04 usb-mouse=4").mouse, Err(Refused::MouseNotAPath));
    assert_eq!(parse(b"usb-mouse= usb-keyboard=2").mouse, Err(Refused::MouseNotAPath));
    assert_eq!(parse(b"").mouse, Ok(None));
}

#[test]
fn a_mouse_report_is_its_first_three_bytes() {
    // Fewer than three change nothing, whatever they hold.
    for length in 0..MOUSE_BYTES {
        assert_eq!(mouse_report(&[0xff; 2][..length]), None);
    }
    assert_eq!(mouse_report(&[1, 2, 0xfd]), Some(Motion { buttons: 1, dx: 2, dy: -3 }));
    // Three buttons and no more, and what is after the third byte is a device's own.
    assert_eq!(mouse_report(&[0xff, 0x80, 0x7f, 5, 6]), Some(Motion { buttons: 7, dx: -128, dy: 127 }));
}
