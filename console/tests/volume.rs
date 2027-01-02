//! What a volume is called.

use console::volume::{chosen, clean, find, name, Found, Identity, Named, LABEL_MOST};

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

fn called(label: &str, identity: Identity) -> Named {
    Named { identity, label: clean(label.as_bytes()) }
}

#[test]
fn a_typed_name_is_one_volume_or_none() {
    let volumes = [called("nacre", fat(7, None)), called("photos", fat(9, None))];
    let first = name(&volumes, 0).unwrap().to_string();
    assert_eq!(find(&volumes, &first), Found::One(0));
    assert_eq!(find(&volumes, &first.to_lowercase()), Found::One(0));
    assert_eq!(find(&volumes, &name(&volumes, 1).unwrap().to_string()), Found::One(1));
    // A label alone is the short form of the one volume that has it (read and eject only: the shell asks for the whole name to change
    // something); with another stick in that has the label too, it is no name.
    assert_eq!(find(&volumes, "nacre"), Found::Short(0));
    assert_eq!(find(&volumes, "NACRE"), Found::Short(0));
    assert_eq!(find(&volumes, "photos"), Found::Short(1));
    for unknown in ["", "a", "-", "NACRE+1", "xyz"] {
        assert_eq!(find(&volumes, unknown), Found::Unknown, "{unknown}");
    }
    // A mistyped name is a guess, and only of a volume that is there.
    assert_eq!(find(&volumes, "nacr"), Found::Meant(0));
    assert_eq!(find(&volumes, "naacre"), Found::Meant(0));
    assert_eq!(find(&volumes, "narce"), Found::Meant(0));
    assert_eq!(find(&volumes, "nacre-"), Found::Meant(0));
    assert_eq!(find(&volumes, "phot0s"), Found::Meant(1));
}

#[test]
fn a_name_is_also_guessed_from_letters_that_look_alike_and_never_acted_on() {
    let volumes = [called("pearl", fat(7, None)), called("other", fat(9, None))];
    let full = name(&volumes, 0).unwrap().to_string();
    assert_eq!(find(&volumes, &full), Found::One(0));
    // `D` read as `0`, `O` as `0`, `0` as `O`, `8` as `B`, `5` as `S`, `1` as `I`, `2` as `Z`, in the digits and in the label.
    let digits = &full["PEARL-".len()..];
    for (from, to) in [('D', '0'), ('0', 'D'), ('0', 'O'), ('8', 'B'), ('B', '8'), ('5', 'S'), ('S', '5'), ('1', 'I'), ('I', '1'), ('2', 'Z'), ('Z', '2')] {
        if let Some(at) = digits.find(from) {
            let mut typed = format!("PEARL-{digits}");
            typed.replace_range(6 + at..6 + at + 1, &to.to_string());
            assert_eq!(find(&volumes, &typed), Found::Meant(0), "{typed} for {full}");
        }
    }
    // One character of the digits missing or wrong.
    assert_eq!(find(&volumes, &full[..full.len() - 1]), Found::Meant(0));
    // Two wrong characters are no guess; nor is a name that only some other volume is near.
    let far = format!("{}GG", &full[..full.len() - 2]);
    assert_eq!(find(&volumes, &far), Found::Unknown);
    assert_eq!(find(&volumes, "zzzzz"), Found::Unknown);
    // No guess from two volumes' names at once.
    let both = [called("aaaa", fat(1, None)), called("aaab", fat(2, None))];
    assert_eq!(find(&both, "aaac"), Found::Unknown);
}

#[test]
fn a_short_label_is_no_name_when_another_volume_begins_so() {
    let volumes = [called("pearl", fat(7, None)), called("pearl2", fat(9, None))];
    assert_eq!(find(&volumes, "pearl"), Found::Clash(0, 1));
    assert_eq!(find(&volumes, "PEARL2"), Found::Short(1));
    assert_eq!(find(&volumes, "pea"), Found::Unknown);
    assert_eq!(find(&[], "pearl"), Found::Unknown);
}

#[test]
fn a_label_that_two_have_means_neither() {
    let volumes = [called("A", fat(7, None)), called("A", fat(9, None))];
    // Nothing is done, and both are named in full by the answer (`Clash`).
    assert_eq!(find(&volumes, "a"), Found::Clash(0, 1));
}

#[test]
fn a_name_that_two_would_have_is_refused_and_eight_digits_say_which() {
    // Serials 1 and 34022 share their first four digits.
    let volumes = [called("A", fat(1, None)), called("A", fat(34022, None))];
    assert_eq!(find(&volumes, "A-4B4E"), Found::Clash(0, 1));
    assert_eq!(find(&volumes, "a-4b4e129c"), Found::One(0));
    assert_eq!(find(&volumes, "A-4B4E6978"), Found::One(1));
    // Eight digits work also where there is no clash.
    assert_eq!(find(&volumes[..1], "A-4B4E129C"), Found::One(0));
    assert_eq!(find(&volumes[..1], "A-4B4E"), Found::One(0));
}

#[test]
fn two_of_the_same_are_told_apart_by_their_marks() {
    let volumes = [called("A", fat(1, None)), called("A", fat(1, None))];
    assert_eq!(find(&volumes, "A-4B4E"), Found::Two(0));
    assert_eq!(find(&volumes, "A-4B4E129C"), Found::Two(0));
    assert_eq!(find(&volumes, "A-4B4E+1"), Found::One(0));
    assert_eq!(find(&volumes, "a-4b4e+2"), Found::One(1));
    assert_eq!(find(&volumes, "A-4B4E+3"), Found::Unknown);
}

#[test]
fn no_identity_means_a_number_whatever_the_identities_are() {
    // Different sizes: different identities, and both print zeros.
    let other = Identity::Fat { serial: 0, sector: 4096, sectors: 7, guid: None };
    assert_ne!(other, fat(0, None));
    let volumes = [called("x", fat(0, None)), called("x", other)];
    assert_eq!(said(&volumes), ["X-0000+1", "X-0000+2"]);
    assert_eq!(find(&volumes, "X-0000"), Found::Two(0));
    assert_eq!(find(&volumes, "X-00000000"), Found::Two(0));
    assert_eq!(find(&volumes, "x-0000+2"), Found::One(1));
}

#[test]
fn the_same_eight_digits_of_two_identities_get_numbers() {
    // Found by search: these two serials' hashes begin with the same 32 bits.
    let (one, two) = (fat(10727, None), fat(38747, None));
    assert_eq!(one.digest()[..4], two.digest()[..4]);
    let volumes = [called("a", one), called("a", two)];
    let [first, second] = <[String; 2]>::try_from(said(&volumes)).unwrap();
    assert!(first.ends_with("+1") && second.ends_with("+2") && first.len() == "A-0000+1".len(), "{first} {second}");
    let stem = first.strip_suffix("+1").unwrap();
    assert_eq!(find(&volumes, stem), Found::Two(0));
    assert_eq!(find(&volumes, &first), Found::One(0));
    assert_eq!(find(&volumes, &second), Found::One(1));
    // With a third of the same four digits only, eight and a number.
    let volumes = [volumes[0], volumes[1], called("a", fat(65938, None))];
    let all = said(&volumes);
    assert!(all[0].ends_with("+1") && all[1].ends_with("+2"), "{all:?}");
    assert_eq!(all.iter().collect::<std::collections::HashSet<_>>().len(), 3);
    assert_eq!(find(&volumes, stem), Found::Clash(0, 2));
    for (at, name) in all.iter().enumerate() {
        assert_eq!(find(&volumes, name), Found::One(at), "{name}");
    }
}

/// A copy of a pool, on a stick or not, is found whichever order the volumes come in, and a volume is never its own twin.
#[test]
fn a_volume_with_the_identifier_of_another_is_its_twin_in_either_order() {
    use console::volume::twin;
    let (pool, stick) = (Identity::Pool { pool: [5; 16], number: 0 }, Identity::StickPool { pool: [5; 16], number: 0 });
    let (other, number) = (Identity::StickPool { pool: [6; 16], number: 0 }, Identity::StickPool { pool: [5; 16], number: 1 });
    for order in [[named(pool, b"x"), named(stick, b"x")], [named(stick, b"x"), named(pool, b"x")]] {
        assert!(twin(&order, 0) && twin(&order, 1));
        // The names are the same digits, and are told apart by the mark.
        assert_eq!(said(&order).len(), 2);
    }
    assert!(!twin(&[named(pool, b"x")], 0));
    assert!(!twin(&[named(pool, b"x"), named(other, b"x"), named(number, b"x")], 0));
    assert!(!twin(&[named(fat(1, None), b"x"), named(fat(1, None), b"x")], 0));
    assert!(!twin(&[], 0));
    // A stick's pool has the name the same pool had before sticks had a kind of their own.
    assert_eq!(said(&[named(stick, b"")]), said(&[named(pool, b"")]));
}

#[test]
fn a_name_with_its_digits_is_never_the_short_form_of_a_label_that_looks_like_it() {
    // A stick whose LABEL is another volume's made name.
    let real = called("pearl", fat(7, None));
    let whole = name(&[real], 0).unwrap().to_string();
    let evil = called(&whole, fat(99, None));
    // The real one is out: what was typed is a guess at most, never the evil stick taken for it.
    assert_eq!(find(&[evil], &whole), Found::Meant(0));
    assert_eq!(find(&[evil], &whole.to_lowercase()), Found::Meant(0));
    // It is there: its name is its name.
    assert_eq!(find(&[real, evil], &whole), Found::One(0));
    // Nor a name with its mark.
    assert_eq!(find(&[evil], &format!("{whole}+1")), Found::Meant(0));
    // A label that is not of that form is still the short form.
    assert_eq!(find(&[called("trip-2024x", fat(5, None))], "trip-2024x"), Found::Short(0));
}
