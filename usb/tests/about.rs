//! The details `xhci` tells the root task: what is sent is read back, and what
//! no controller can be is refused.

use nacre_usb::about::{About, Firmware, Ports};

const BAR: usize = 64 << 10;

fn laptop() -> About {
    About {
        version: 0x120,
        ports: 22,
        slots: 64,
        scratchpads: 34,
        context_bytes: 32,
        addresses_64: true,
        usb2: Ports {
            count: 16,
            first: 1,
            last: 16,
        },
        usb3: Ports {
            count: 6,
            first: 17,
            last: 22,
        },
        legacy: Some(0x846c),
        firmware: Firmware::Released,
        firmware_ms: 3,
        message: true,
    }
}

fn lines(about: &About) -> Vec<String> {
    let mut said = Vec::new();
    about.capability_lines(|l| said.push(l.to_string()));
    about.firmware_line(|l| said.push(l.to_string()));
    about.interrupt_line(|l| said.push(l.to_string()));
    said
}

#[test]
fn read_back_with_the_same_words() {
    let others = About {
        context_bytes: 64,
        addresses_64: false,
        usb3: Ports::default(),
        legacy: None,
        firmware: Firmware::Taken,
        firmware_ms: 600_000,
        message: false,
        ..laptop()
    };
    for about in [laptop(), others] {
        assert_eq!(About::from_words(about.words(), BAR), Some(about));
    }
    assert_eq!(
        lines(&laptop()),
        [
            "capability: xHCI 1.20, 22 ports, 64 slots, 34 scratchpad pages, contexts of 32 bytes, 64-bit",
            "capability: USB 2 ports: 16, from 1 to 16",
            "capability: USB 3 ports: 6, from 17 to 22",
            "capability: Legacy Support at 0x846c",
            "firmware: let go of the controller after 3 ms",
            "interrupt: a message",
        ]
    );
}

#[test]
fn what_cannot_be_is_refused() {
    let good = laptop().words();
    let bad = |word: usize, value: u64| {
        let mut words = good;
        words[word] = value;
        assert_eq!(
            About::from_words(words, BAR),
            None,
            "word {word} = {value:#x}"
        );
    };
    let field = |shift: u32, bits: u32, value: u64| {
        good[0] & !(((1 << bits) - 1) << shift) | value << shift
    };
    bad(0, field(16, 8, 0)); // no ports
    bad(0, field(16, 8, 21)); // fewer than the USB 3 ports' last
    bad(0, field(24, 8, 0)); // no slots
    bad(0, field(32, 16, 1024));
    bad(0, field(48, 8, 48));
    bad(0, field(56, 8, 3 << 2)); // a hand-off there is not
    bad(0, good[0] | 1 << 60);
    let ports = |count: u64, first: u64, last: u64| count | first << 8 | last << 16;
    for two in [
        ports(0, 1, 1),
        ports(1, 0, 1),
        ports(1, 2, 1),
        ports(3, 1, 2),
        ports(1, 1, 23),
        ports(17, 1, 22),
    ] {
        bad(1, two | good[1] & !0xff_ffff);
    }
    bad(1, good[1] | 1 << 48);
    for legacy in [4, 0x22, BAR as u64, BAR as u64 - 2, 1 << 32, u64::MAX] {
        bad(2, legacy);
    }
    bad(3, 600_001);
    bad(3, u64::MAX);
    // A capability past the registers this function has.
    assert_eq!(About::from_words(good, 0x8000), None);
    assert_eq!(About::from_words([0; 4], BAR), None);
    assert_eq!(About::from_words([u64::MAX; 4], BAR), None);
}

#[test]
fn any_words_give_no_panic() {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let good = laptop().words();
    for n in 0..200_000 {
        let mut words = good;
        words[n % 4] ^= next() >> (n % 61);
        if let Some(about) = About::from_words(words, BAR) {
            assert_eq!(about.words(), words);
            lines(&about);
        }
    }
}
