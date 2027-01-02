//! The store of translated WebAssembly files (`docs/design-wasm-direct.md`, sections 3 and 8).

use nacre_linker::list::{Damaged, Hash, hex, seal};
use nacre_linker::translations::*;

fn h(n: u8) -> Hash {
    [n; 32]
}

/// The current translator of these tests.
const T: u8 = 200;

fn entry(n: u8, size: u32) -> Entry {
    Entry { wasm: h(n), translator: h(T), copy: h(n + 100), size, secs: 3, name: format!("tool{n}.wasm") }
}

/// How many copies of the most there is room for.
const FULL: u8 = (BYTES_MOST / COPY_MOST as u64) as u8;

fn two() -> Translations {
    let mut list = Translations::default();
    assert_eq!(list.insert(entry(1, 1000), &h(T)), Ok(vec![]));
    let mut second = entry(2, COPY_MOST);
    second.name = "a name with spaces.wasm".into();
    second.secs = SECS_MOST;
    assert_eq!(list.insert(second, &h(T)), Ok(vec![]));
    list
}

#[test]
fn a_list_is_read_as_it_was_written() {
    for list in [Translations::default(), two()] {
        assert_eq!(Translations::read(&list.write()), Ok(list));
    }
}

#[test]
fn a_damaged_or_cut_list_gives_nothing() {
    let file = two().write();
    for length in 0..file.len() {
        assert_eq!(Translations::read(&file[..length]), Err(Damaged), "cut at {length}");
    }
    for at in 0..file.len() {
        for bit in 0..8 {
            let mut bad = file.clone();
            bad[at] ^= 1 << bit;
            assert_eq!(Translations::read(&bad), Err(Damaged), "byte {at}, bit {bit}");
        }
    }
    // Something added at the end, and the same file twice.
    let mut more = file.clone();
    more.push(b'\n');
    assert_eq!(Translations::read(&more), Err(Damaged));
    assert_eq!(Translations::read(&[file.clone(), file].concat()), Err(Damaged));
}

/// A file whose digest is right and whose lines break a rule.
#[test]
fn a_list_that_breaks_a_rule_is_damaged() {
    let sealed = |lines: &str| seal("nacre translations 1\n", lines);
    let (w, t, c) = (hex(&h(1)), hex(&h(2)), hex(&h(3)));
    let ok = format!("tr {w} {t} {c} 10 2 a.wasm\n");
    assert!(Translations::read(&sealed(&ok)).is_ok());
    let w2 = hex(&h(4));
    assert!(Translations::read(&sealed(&format!("{ok}tr {w2} {t} {c} 10 2 b.wasm\n"))).is_ok());
    for lines in [
        // The same file twice, whatever the rest.
        format!("{ok}tr {w} {} {c} 10 2 b.wasm\n", hex(&h(9))),
        format!("{ok}{ok}"),
        // Not a whole line.
        format!("tr {w} {t} {c} 10 2\n"),
        format!("tr {w} {t} {c} 10\n"),
        format!("tr {w} {t} {c}\n"),
        format!("tr {w} {t} {c} 10 2 \n"),
        format!("tr {w} {t} {c} 10 2  a.wasm\n"),
        format!("tr {w} {t} {c} 10 2 a.wasm \n"),
        format!("tr {w} {t} {c} 10 2  \n"),
        format!("tr {w} {t} {c} 10 2 a.wasm"),
        format!("tr {w} {t} {c} 10 2 a.wasm\n\n"),
        "\n".to_string(),
        format!("tr  {w} {t} {c} 10 2 a.wasm\n"),
        format!("other {w} {t} {c} 10 2 a.wasm\n"),
        format!(" tr {w} {t} {c} 10 2 a.wasm\n"),
        // Hashes: capitals, a wrong length, a wrong digit.
        format!("tr {} {t} {c} 10 2 a.wasm\n", hex(&h(0xab)).to_uppercase()),
        format!("tr {} {t} {c} 10 2 a.wasm\n", &w[1..]),
        format!("tr {w}0 {t} {c} 10 2 a.wasm\n"),
        format!("tr {} {t} {c} 10 2 a.wasm\n", w.replacen('0', "g", 1)),
        // Numbers: another way to say them, none, too large, too small, too many seconds.
        format!("tr {w} {t} {c} +10 2 a.wasm\n"),
        format!("tr {w} {t} {c} 010 2 a.wasm\n"),
        format!("tr {w} {t} {c} 10 02 a.wasm\n"),
        format!("tr {w} {t} {c} -1 2 a.wasm\n"),
        format!("tr {w} {t} {c} 0 2 a.wasm\n"),
        format!("tr {w} {t} {c} {} 2 a.wasm\n", COPY_MOST + 1),
        format!("tr {w} {t} {c} 4294967296 2 a.wasm\n"),
        format!("tr {w} {t} {c} 10 {} a.wasm\n", SECS_MOST + 1),
        format!("tr {w} {t} {c} 10 x a.wasm\n"),
        format!("tr {w} {t} {c} 1e1 2 a.wasm\n"),
        // Names: a letter that is not ASCII, a control character, too long.
        format!("tr {w} {t} {c} 10 2 caf\u{e9}\n"),
        format!("tr {w} {t} {c} 10 2 a\u{7}b\n"),
        format!("tr {w} {t} {c} 10 2 {}\n", "x".repeat(NAME_MOST + 1)),
        // More than the bounds.
        (0..=ENTRIES_MOST).map(|n| format!("tr {} {t} {c} 10 2 a\n", hex(&h(n as u8)))).collect(),
        (0..=FULL).map(|n| format!("tr {} {t} {c} {COPY_MOST} 2 a\n", hex(&h(n as u8)))).collect(),
    ] {
        assert_eq!(Translations::read(&sealed(&lines)), Err(Damaged), "{lines:?}");
    }
    // Exactly the most entries, and exactly the most bytes, are taken.
    let most: String = (0..ENTRIES_MOST).map(|n| format!("tr {} {t} {c} 10 2 a\n", hex(&h(n as u8)))).collect();
    assert!(Translations::read(&sealed(&most)).is_ok());
    let bytes: String = (0..FULL).map(|n| format!("tr {} {t} {c} {COPY_MOST} 2 a\n", hex(&h(n as u8)))).collect();
    assert!(Translations::read(&sealed(&bytes)).is_ok());
    // A list of another kind, and one of another version.
    assert_eq!(Translations::read(&seal("nacre policies 1\n", &ok)), Err(Damaged));
    assert_eq!(Translations::read(&seal("nacre libraries 1\n", &ok)), Err(Damaged));
    assert_eq!(Translations::read(&seal("nacre translations 2\n", &ok)), Err(Damaged));
    assert_eq!(Translations::read(&seal("", &ok)), Err(Damaged));
    assert_eq!(Translations::read(b""), Err(Damaged));
}

#[test]
fn an_insert_takes_the_place_of_the_entry_of_its_file() {
    let mut list = two();
    let mut again = entry(1, 77);
    again.copy = h(7);
    assert_eq!(list.insert(again.clone(), &h(T)), Ok(vec![]));
    assert_eq!(list.entries().len(), 2);
    // It is now the newest.
    assert_eq!(list.entries().last(), Some(&again));
    assert_eq!(list.find(&h(1), &h(T)), Some(&again));
    assert_eq!(list.find(&h(1), &h(T + 1)), None);
    assert_eq!(list.get(&h(1)), Some(&again));
    assert!(list.names(&h(1)) && !list.names(&h(9)));
    assert_eq!(list.bytes(), 77 + u64::from(COPY_MOST));
    assert_eq!(Translations::read(&list.write()), Ok(list));
}

#[test]
fn another_translator_makes_every_entry_stale() {
    let mut list = two();
    let mut old = entry(3, 10);
    old.translator = h(T + 1);
    // An entry of a translator that is not the current one is refused, and nothing changes.
    let before = list.clone();
    assert_eq!(list.insert(old.clone(), &h(T)), Err(Refused::Stale));
    assert_eq!(list, before);
    // The next translator's first insert takes the others off, and says which.
    let gone = list.insert(old.clone(), &h(T + 1)).unwrap();
    assert_eq!(gone.iter().map(|e| e.wasm).collect::<Vec<_>>(), vec![h(1), h(2)]);
    assert_eq!(list.entries(), vec![old.clone()]);
    assert_eq!(list.find(&h(1), &h(T)), None);
    assert!(!list.names(&h(1)));
    // `remove_stale` alone.
    let mut list = two();
    assert!(list.remove_stale(&h(T)).is_empty());
    assert_eq!(list.remove_stale(&h(T + 1)).len(), 2);
    assert!(list.entries().is_empty());
}

#[test]
fn the_oldest_goes_first_when_there_are_too_many() {
    let mut list = Translations::default();
    for n in 0..ENTRIES_MOST {
        assert_eq!(list.insert(entry(n as u8, 10), &h(T)), Ok(vec![]));
    }
    assert_eq!(list.entries().len(), ENTRIES_MOST);
    let gone = list.insert(entry(100, 10), &h(T)).unwrap();
    assert_eq!(gone.iter().map(|e| e.wasm).collect::<Vec<_>>(), vec![h(0)]);
    assert_eq!(list.entries().len(), ENTRIES_MOST);
    assert_eq!(list.entries()[0].wasm, h(1));
    assert_eq!(list.entries().last().map(|e| e.wasm), Some(h(100)));
    // Putting an entry again is the newest insert: the one after it is not the next to go.
    assert_eq!(list.insert(entry(1, 10), &h(T)), Ok(vec![]));
    let gone = list.insert(entry(101, 10), &h(T)).unwrap();
    assert_eq!(gone.iter().map(|e| e.wasm).collect::<Vec<_>>(), vec![h(2)]);
    assert!(Translations::read(&list.write()).is_ok());
}

#[test]
fn the_oldest_goes_first_when_there_are_too_many_bytes() {
    let mut list = Translations::default();
    for n in 0..FULL {
        assert_eq!(list.insert(entry(n, COPY_MOST), &h(T)), Ok(vec![]));
    }
    assert_eq!(list.bytes(), BYTES_MOST);
    // A small one takes the place of one big one, two of the oldest go for a big one after it.
    let gone = list.insert(entry(50, 1), &h(T)).unwrap();
    assert_eq!(gone.iter().map(|e| e.wasm).collect::<Vec<_>>(), vec![h(0)]);
    assert_eq!(list.bytes(), BYTES_MOST - u64::from(COPY_MOST) + 1);
    let gone = list.insert(entry(51, COPY_MOST), &h(T)).unwrap();
    assert_eq!(gone.iter().map(|e| e.wasm).collect::<Vec<_>>(), vec![h(1)]);
    assert!(list.bytes() <= BYTES_MOST);
    // Putting one of the list in place of itself does not count it twice.
    let mut full = Translations::default();
    for n in 0..FULL {
        full.insert(entry(n, COPY_MOST), &h(T)).unwrap();
    }
    assert_eq!(full.insert(entry(5, COPY_MOST), &h(T)), Ok(vec![]));
    assert_eq!(full.entries().len(), usize::from(FULL));
}

#[test]
fn what_cannot_be_kept_is_refused_and_changes_nothing() {
    let mut list = two();
    let before = list.clone();
    for bad in [
        Entry { size: 0, ..entry(5, 1) },
        Entry { size: COPY_MOST + 1, ..entry(5, 1) },
        Entry { secs: SECS_MOST + 1, ..entry(5, 1) },
        Entry { name: String::new(), ..entry(5, 1) },
        Entry { name: " a".into(), ..entry(5, 1) },
        Entry { name: "a ".into(), ..entry(5, 1) },
        Entry { name: "caf\u{e9}".into(), ..entry(5, 1) },
        Entry { name: "a\nb".into(), ..entry(5, 1) },
        Entry { name: "x".repeat(NAME_MOST + 1), ..entry(5, 1) },
    ] {
        assert_eq!(list.insert(bad.clone(), &h(T)), Err(Refused::Unkeepable), "{bad:?}");
        assert_eq!(list, before);
    }
    assert!(list.insert(Entry { name: "x".repeat(NAME_MOST), ..entry(5, 1) }, &h(T)).is_ok());
}

#[test]
fn an_entry_is_taken_off_by_its_file_or_by_digits() {
    let mut list = two();
    let digits = hex(&h(1));
    assert_eq!(list.find_digits(&digits[..DIGITS_LEAST]), vec![h(1)]);
    assert_eq!(list.find_digits(&digits), vec![h(1)]);
    assert!(list.find_digits(&digits[..DIGITS_LEAST - 1]).is_empty());
    assert!(list.find_digits("").is_empty());
    assert!(list.find_digits(&format!("{digits}0")).is_empty());
    assert!(list.find_digits("zzzzzzzz").is_empty());
    assert!(list.find_digits(&hex(&h(9))).is_empty());
    assert_eq!(list.remove(&h(1)).map(|e| e.wasm), Some(h(1)));
    assert_eq!(list.remove(&h(1)), None);
    assert_eq!(list.entries().len(), 1);
    assert!(Translations::read(&list.write()).is_ok());
}

#[test]
fn the_names_of_copies_and_of_entries() {
    assert_eq!(copy_of(&h(1)), format!("tr-{}", hex(&h(1))));
    assert!(is_copy("tr-ab") && is_copy(".incoming-tr-ab") && !is_copy("translations") && !is_copy("pol-ab") && !is_copy("lib-ab"));
    assert_eq!(hint("tool.wasm"), "tool.wasm");
    assert_eq!(hint(""), "-");
    assert_eq!(hint("   "), "-");
    assert_eq!(hint("  a b  "), "a b");
    assert_eq!(hint("caf\u{e9}\n"), "caf??");
    assert_eq!(hint("\u{202e}x"), "?x");
    assert_eq!(hint(&"x".repeat(200)).len(), NAME_MOST);
    // What is shown is always what the list takes.
    let long = ["y ".repeat(100), "\u{e9}".repeat(100)];
    for name in ["", " ", "\u{0}", "a\u{202e}", long[0].as_str(), long[1].as_str()] {
        let mut list = Translations::default();
        let entry = Entry { name: hint(name), ..entry(1, 1) };
        assert!(list.insert(entry, &h(T)).is_ok(), "{name:?}");
        assert!(Translations::read(&list.write()).is_ok());
    }
}

/// The fullest list that may be kept, entry by entry at the longest, is under the most a file may be.
#[test]
fn the_fullest_list_fits_its_file() {
    let mut list = Translations::default();
    for n in 0..ENTRIES_MOST {
        let e = Entry { size: 1 << 20, secs: SECS_MOST, name: "n".repeat(NAME_MOST), ..entry(n as u8, 1) };
        list.insert(e, &h(T)).unwrap();
    }
    let file = list.write();
    assert!(file.len() <= FILE_MOST, "{}", file.len());
    assert_eq!(Translations::read(&file), Ok(list));
}

/// Whatever `insert` takes, `read` gives back from what `write` makes.
#[test]
fn what_is_put_is_read_back() {
    let mut list = Translations::default();
    for n in 0..200u32 {
        let e = Entry { wasm: h((n % 90) as u8), copy: h(n as u8), size: 1 + n * 7919 % COPY_MOST, secs: n % 50, name: hint(&format!("f{n} x")), translator: h(T) };
        list.insert(e, &h(T)).unwrap();
        assert!(list.entries().len() <= ENTRIES_MOST && list.bytes() <= BYTES_MOST);
        assert_eq!(Translations::read(&list.write()), Ok(list.clone()));
    }
}

/// What `list` shows is enough for `remove` to find one entry, even of two files that agree in the first digits.
#[test]
fn the_digits_shown_tell_one_entry_from_another() {
    use nacre_linker::list::SHOWN;
    let mut list = Translations::default();
    list.insert(entry(1, 10), &h(T)).unwrap();
    assert_eq!(list.digits(&h(1)).len(), SHOWN);
    // Another file whose hash begins with the same 20 digits.
    let mut near = h(1);
    near[10] = 0xff;
    list.insert(Entry { wasm: near, ..entry(2, 10) }, &h(T)).unwrap();
    let (a, b) = (list.digits(&h(1)), list.digits(&near));
    assert_eq!((a.len(), b.len()), (21, 21));
    assert_eq!(list.find_digits(&a), vec![h(1)]);
    assert_eq!(list.find_digits(&b), vec![near]);
    assert_eq!(list.find_digits(&a[..SHOWN]).len(), 2);
    // A hash that is not on the list is told by the same rule.
    assert_eq!(list.digits(&h(9)).len(), SHOWN);
}
