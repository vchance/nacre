//! What a volume is called.

use console::volume::{chosen, clean, name, Identity, Named, LABEL_MOST};

#[test]
fn a_label_is_cleaned() {
    for (label, cleaned) in [
        (&b"NACRE"[..], "NACRE"),
        (b"My Stick", "MY-STICK"),
        (b"  a:/b  ", "A-B"),
        (b"photos:", "PHOTOS"),
        (b"a//:: \t\x1b[2Jb", "A-2JB"),
        (b"--x--", "X"),
        (b"", "VOLUME"),
        (b"::/  ", "VOLUME"),
        (b"\xff\xfe", "VOLUME"),
        (b"abcdefghijklmnopqrstuvwxyz", "ABCDEFGHIJKLMNOP"),
        // The cut leaves no `-` at the end.
        (b"abcdefghijklmno pq", "ABCDEFGHIJKLMNO"),
        (b"abcdefghijklmn pq", "ABCDEFGHIJKLMN-P"),
    ] {
        assert_eq!(clean(label).text(), cleaned, "{label:?}");
    }
}

#[test]
fn every_byte_is_cleaned_to_what_can_be_typed() {
    for byte in 0..=255u8 {
        for label in [vec![byte], vec![b'a', byte, b'b'], vec![byte; 100]] {
            let cleaned = clean(&label);
            let text = cleaned.text();
            assert!(!text.is_empty() && text.len() <= LABEL_MOST, "{byte}");
            assert!(text.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-'), "{byte} {text}");
            assert!(!text.starts_with('-') && !text.ends_with('-') && !text.contains("--"), "{byte} {text}");
        }
    }
}

#[test]
fn what_programs_write_is_no_label() {
    assert_eq!(chosen(b"NACRE      ", b"Holiday"), b"NACRE");
    assert_eq!(chosen(b"NO NAME    ", b"Holiday"), b"Holiday");
    assert_eq!(chosen(b"           ", b"Basic data partition"), b"");
    assert_eq!(chosen(b"ram", b""), b"");
    assert_eq!(chosen(b"", b""), b"");
    assert_eq!(chosen(b"RAM DISK\0\0", b""), b"RAM DISK");
    assert_eq!(clean(chosen(b"no name", b"")).text(), "VOLUME");
}

fn fat(serial: u32, guid: Option<[u8; 16]>) -> Identity {
    Identity::Fat { serial, sector: 512, sectors: 131_072, guid }
}

fn named(identity: Identity, label: &[u8]) -> Named {
    Named { identity, label: clean(label) }
}

fn said(volumes: &[Named]) -> Vec<String> {
    (0..volumes.len()).map(|at| name(volumes, at).unwrap().to_string()).collect()
}

/// Fixed values, computed outside this code (SHA-256 of the bytes `digest`
/// puts together): a change would rename every volume.
#[test]
fn the_digits_are_fixed() {
    let pool = Identity::Pool { pool: core::array::from_fn(|i| i as u8), number: 0 };
    assert_eq!(said(&[named(pool, b"")]), ["VOLUME-45BF"]);
    assert_eq!(said(&[named(fat(0x1234_ABCD, None), b"nacre")]), ["NACRE-CDF6"]);
    assert_eq!(said(&[named(fat(0x1234_ABCD, Some([8; 16])), b"nacre")]), ["NACRE-434B"]);
    assert_eq!(said(&[named(fat(0, Some([8; 16])), b"nacre")]), ["NACRE-E59B"]);
    assert_eq!(format!("{:<12}|", name(&[named(fat(1, None), b"a")], 0).unwrap()), "A-4B4E      |");
}

#[test]
fn a_volume_with_nothing_to_tell_it_by_says_so() {
    assert!(!fat(0, None).known());
    assert!(fat(0, Some([1; 16])).known() && fat(1, None).known());
    assert_eq!(said(&[named(fat(0, None), b"x")]), ["X-0000"]);
    // Two of them cannot be told apart, whatever their sizes are.
    assert_eq!(said(&[named(fat(0, None), b"x"), named(fat(0, None), b"x")]), ["X-0000+1", "X-0000+2"]);
}

#[test]
fn two_are_never_one_name() {
    // These two serials have the same four digits.
    let (one, two) = (named(fat(1, None), b"nacre"), named(fat(34022, None), b"nacre"));
    assert_eq!(said(&[one]), ["NACRE-4B4E"]);
    assert_eq!(said(&[one, two]), ["NACRE-4B4E129C", "NACRE-4B4E6978"]);
    // Another label tells them apart already.
    assert_eq!(said(&[one, named(fat(34022, None), b"other")]), ["NACRE-4B4E", "OTHER-4B4E"]);
    // A cloned stick: in the order they came.
    assert_eq!(said(&[one, one]), ["NACRE-4B4E+1", "NACRE-4B4E+2"]);
    assert_eq!(said(&[one, two, one]), ["NACRE-4B4E129C+1", "NACRE-4B4E6978", "NACRE-4B4E129C+2"]);
    assert_eq!(name(&[one], 1), None);
}
