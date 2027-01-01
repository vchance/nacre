//! The list of policies (`docs/design-policy-file.md`, section 5).

use nacre_linker::list::{Damaged, Hash, hash, hex, seal};
use nacre_linker::policies::*;

fn h(n: u8) -> Hash {
    [n; 32]
}

fn entry(n: u8, path: &str) -> Entry {
    Entry { path: path.into(), program: h(n), copy: h(n + 100), volumes: vec![], reach: h(n + 50), libs: vec![], runner: None, vars: vec![] }
}

fn two() -> Policies {
    let mut list = Policies::default();
    let mut first = entry(1, "/bin/tool");
    first.libs = vec![("/lib/a.so".into(), h(50)), ("PHOTOS:/b.so".into(), h(51))];
    first.runner = Some(h(52));
    first.vars = vec![("dir".into(), "/data".into()), ("x".into(), "a b".into())];
    assert_eq!(list.put(first), Ok(()));
    let mut second = entry(2, "PHOTOS:/tools/show");
    second.volumes = vec![("photos".into(), "fat 31e40000 512 2048 -".into())];
    assert_eq!(list.put(second), Ok(()));
    list
}

#[test]
fn a_list_is_read_as_it_was_written() {
    for list in [Policies::default(), two()] {
        assert_eq!(Policies::read(&list.write()), Ok(list));
    }
}

#[test]
fn a_damaged_or_cut_list_gives_nothing() {
    let file = two().write();
    for length in 0..file.len() {
        assert_eq!(Policies::read(&file[..length]), Err(Damaged), "cut at {length}");
    }
    for at in 0..file.len() {
        for bit in 0..8 {
            let mut bad = file.clone();
            bad[at] ^= 1 << bit;
            assert_eq!(Policies::read(&bad), Err(Damaged), "byte {at}, bit {bit}");
        }
    }
}

/// A file whose digest is right and whose lines break a rule.
#[test]
fn a_list_that_breaks_a_rule_is_damaged() {
    let sealed = |lines: &str| seal("nacre policies 1\n", lines);
    let (a, c) = (hex(&h(1)), hex(&h(101)));
    let l = hex(&h(50));
    let ok = format!("policy {a} {c} /bin/tool\nvolume v fat 1 2 3 -\nreach {l}\nlib {l} /lib/a.so\nrunner {l}\nvar n v\n");
    assert!(Policies::read(&sealed(&ok)).is_ok());
    for lines in [
        format!("policy {a} {c} /bin/tool\npolicy {a} {c} /bin/tool\n"),
        "volume v x\n".to_string(),
        "var n v\n".to_string(),
        // No `reach` line, or one too late or twice.
        format!("policy {a} {c} /bin/tool\nvolume v fat 1 2 3 -\nlib {l} /lib/a.so\n"),
        format!("policy {a} {c} /bin/tool\nlib {l} /lib/a.so\nreach {l}\n"),
        format!("policy {a} {c} /bin/tool\nreach {l}\nreach {l}\n"),
        format!("policy {a} {c} /bin/tool\nvar n v\nreach {l}\n"),
        format!("policy {a} {c} /bin/tool\nreach {l}\nvolume v x\n"),
        format!("policy {a} {c} /bin/tool\nvar n v\nlib {l} /lib/a.so\n"),
        format!("policy {a} {c} /bin/tool\nrunner {l}\nlib {l} /lib/a.so\n"),
        format!("policy {a} {c} /bin/tool\nvar n v\nrunner {l}\n"),
        format!("policy {a} {c} /bin/tool\nrunner {l}\nrunner {l}\n"),
        format!("policy {a} {c} /bin/tool\nlib {l} /lib/a.so\nlib {l} /lib/a.so\n"),
        format!("policy {a} {c} /bin/tool\nlib {l} \n"),
        format!("policy {a} {c} /bin/tool\nlib zz /lib/a.so\n"),
        format!("policy {a} {c} /bin/tool\nrunner zz\n"),
        format!("policy {a} {c} /bin/tool\nlib {l} /lib/a\u{e9}.so\n"),
        (0..=LIBS_MOST).map(|n| format!("lib {l} /lib/{n}.so\n")).fold(format!("policy {a} {c} /bin/tool\n"), |all, line| all + &line),
        format!("policy {a} {c} /bin/tool\nvar n v\nvolume v x\n"),
        format!("policy {a} {c} /bin/tool\nvar n v\nvar n w\n"),
        format!("policy {a} {c} /bin/tool\nvolume v x\nvolume v y\n"),
        format!("policy {a} {c} /bin/tool\nvar a=b v\n"),
        format!("policy {a} {c}\n"),
        format!("policy {a} {c} \n"),
        format!("policy {a} {c} /bin/t\u{e9}\n"),
        format!("policy {a} {c} /bin/tool \n"),
        format!("policy {a} {} /bin/tool\n", hex(&h(171)).to_uppercase()),
        format!("policy {a} {c} /bin/tool\nother x\n"),
        format!("policy {a} {c} /bin/tool\n\n"),
        format!("policy {a} {c} /{}\n", "x".repeat(PATH_MOST)),
        (0..=ENTRIES_MOST).map(|n| format!("policy {a} {c} /p{n}\n")).collect(),
    ] {
        assert_eq!(Policies::read(&sealed(&lines)), Err(Damaged), "{lines:?}");
    }
    // A list of another kind, and one of another version.
    assert_eq!(Policies::read(&seal("nacre libraries 1\n", &ok)), Err(Damaged));
    assert_eq!(Policies::read(&seal("nacre policies 2\n", &ok)), Err(Damaged));
    let _ = hash(b"");
}

#[test]
fn a_path_has_one_entry_and_a_full_list_takes_no_more() {
    let mut list = two();
    let mut again = entry(3, "/bin/tool");
    again.copy = h(7);
    assert_eq!(list.put(again.clone()), Ok(()));
    assert_eq!(list.entries.len(), 2);
    assert_eq!(list.at("/bin/tool"), Some(&again));
    assert_eq!(list.elsewhere(&h(2), "/bin/tool").map(|e| e.path.as_str()), Some("PHOTOS:/tools/show"));
    assert_eq!(list.elsewhere(&h(2), "PHOTOS:/tools/show"), None);
    assert!(list.names(&h(7)) && !list.names(&h(101)));
    for n in 0..ENTRIES_MOST {
        let _ = list.put(entry(9, &format!("/p{n}")));
    }
    assert_eq!(list.entries.len(), ENTRIES_MOST);
    assert_eq!(list.put(entry(9, "/one/more")), Err(Refused::Full));
    assert_eq!(list.put(entry(9, "/p1")), Ok(()));
    assert_eq!(list.put(entry(9, "/bin/caf\u{e9}")), Err(Refused::Unkeepable));
    assert!(list.remove("/p1").is_some() && list.remove("/p1").is_none());
    assert!(Policies::read(&list.write()).is_ok());
    assert!(list.write().len() <= FILE_MOST);
}

#[test]
fn the_names_of_copies() {
    assert_eq!(copy_of(&h(1)), format!("pol-{}", hex(&h(1))));
    assert!(is_copy("pol-ab") && is_copy(".incoming-pol-ab") && !is_copy("lib-ab") && !is_copy("policies"));
}

/// The fullest list that may be kept, entry by entry at the longest, is under the most a file may be.
#[test]
fn the_fullest_list_fits_its_file() {
    let mut list = Policies::default();
    for n in 0..ENTRIES_MOST {
        let mut e = entry(n as u8, &format!("{n:02}{}", "p".repeat(PATH_MOST - 2)));
        e.volumes = (0..VOLUMES_MOST).map(|v| (format!("{v}{}", "v".repeat(NAME_MOST - 1)), "i".repeat(IDENT_MOST))).collect();
        e.libs = (0..LIBS_MOST).map(|v| (format!("/{v}{}", "l".repeat(PATH_MOST - 2)), h(v as u8))).collect();
        e.runner = Some(h(9));
        e.vars = (0..VARS_MOST).map(|v| (format!("{v}{}", "n".repeat(NAME_MOST - 1)), "x".repeat(VALUE_MOST))).collect();
        assert_eq!(list.put(e), Ok(()), "{n}");
    }
    let file = list.write();
    assert!(file.len() <= FILE_MOST, "{}", file.len());
    assert_eq!(Policies::read(&file), Ok(list));
}

/// Whatever `put` takes, `read` gives back from what `write` makes.
#[test]
fn what_is_put_is_read_back() {
    let mut list = Policies::default();
    let mut e = entry(1, "/bin/tool");
    for (volumes, libs, vars) in [
        (vec![("v", "fat 1 2 3 -"), ("v", "fat 4 2 3 -")], vec![], vec![]),
        (vec![], vec![("/a.so", 1), ("/a.so", 2)], vec![]),
        (vec![], vec![], vec![("n", "1"), ("n", "2")]),
        (vec![("v", "fat 1 2 3 -"), ("w", "fat 4 2 3 -")], vec![("/a.so", 1), ("/b.so", 2)], vec![("n", "1"), ("m", "2")]),
    ] {
        e.volumes = volumes.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        e.libs = libs.iter().map(|(a, n)| (a.to_string(), h(*n))).collect();
        e.vars = vars.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        if list.put(e.clone()).is_ok() {
            assert_eq!(Policies::read(&list.write()), Ok(list.clone()));
        }
    }
    // The first three are refused, the last taken.
    assert_eq!(list.entries.len(), 1);
    assert_eq!(list.entries[0].volumes.len(), 2);
}

#[test]
fn a_start_is_told_from_what_was_allowed() {
    let mut e = entry(1, "/bin/tool");
    e.libs = vec![("pool /lib/a.so".into(), h(50))];
    e.runner = Some(h(52));
    e.volumes = vec![("photos".into(), "fat 1 2 3 -".into())];
    let reach = e.reach;
    let libs = vec![("pool /lib/a.so".to_string(), h(50))];
    let stick = vec!["fat 1 2 3 -".to_string()];
    assert_eq!(e.differs(&libs, Some(h(52)), &reach, &stick), None);
    assert_eq!(e.differs(&[("pool /lib/a.so".into(), h(51))], Some(h(52)), &reach, &stick), Some(Difference::Library("pool /lib/a.so".into())));
    // The same file on another volume is another path.
    assert_eq!(e.differs(&[("fat 1 2 3 - /lib/a.so".into(), h(50))], Some(h(52)), &reach, &stick), Some(Difference::Libraries("fat 1 2 3 - /lib/a.so".into())));
    assert_eq!(e.differs(&[], Some(h(52)), &reach, &stick), Some(Difference::Libraries("pool /lib/a.so".into())));
    let more = vec![libs[0].clone(), ("pool /lib/b.so".to_string(), h(1))];
    assert_eq!(e.differs(&more, Some(h(52)), &reach, &stick), Some(Difference::Libraries("pool /lib/b.so".into())));
    assert_eq!(e.differs(&libs, Some(h(53)), &reach, &stick), Some(Difference::Runner));
    assert_eq!(e.differs(&libs, None, &reach, &stick), Some(Difference::Runner));
    // What the paths mean: the same names on another volume (the default was the stick at the yes and is the pool now, or an alias
    // turned to another volume) is another reach, though the sticks handed over are the same.
    assert_eq!(e.differs(&libs, Some(h(52)), &h(99), &stick), Some(Difference::Reach));
    // Another stick under the name changes the reach too: the stick is what is said.
    assert_eq!(e.differs(&libs, Some(h(52)), &h(99), &["fat 9 2 3 -".to_string()]), Some(Difference::Stick("fat 9 2 3 -".into())));
    // A stick by its identity, whatever it is called: another one, one more, and none.
    let other = vec!["fat 9 2 3 -".to_string()];
    assert_eq!(e.differs(&libs, Some(h(52)), &reach, &other), Some(Difference::Stick("fat 9 2 3 -".into())));
    let two = vec![stick[0].clone(), "fat 9 2 3 -".to_string()];
    assert_eq!(e.differs(&libs, Some(h(52)), &reach, &two), Some(Difference::Stick("fat 9 2 3 -".into())));
    assert_eq!(e.differs(&libs, Some(h(52)), &reach, &[]), Some(Difference::Missing("fat 1 2 3 -".into())));
}

/// A remembered entry is a confirmation (and so its memory counts as asked for, `counts_as_asked`) only while `differs` finds nothing: any change of
/// a pin, of the library, runner, reach or stick, is a difference, and the shell then refuses the start before it gets to the memory.
#[test]
fn a_remembered_entry_whose_pins_no_longer_match_is_not_a_confirmation() {
    let mut e = entry(1, "/bin/tool");
    e.libs = vec![("pool /lib/a.so".into(), h(50))];
    e.runner = Some(h(52));
    let reach = e.reach;
    let libs = vec![("pool /lib/a.so".to_string(), h(50))];
    assert_eq!(e.differs(&libs, Some(h(52)), &reach, &[]), None, "all pins match: confirmed");
    let mut other = reach;
    other[0] ^= 1;
    for changed in [
        e.differs(&[("pool /lib/a.so".into(), h(51))], Some(h(52)), &reach, &[]),
        e.differs(&libs, Some(h(53)), &reach, &[]),
        e.differs(&libs, None, &reach, &[]),
        e.differs(&libs, Some(h(52)), &other, &[]),
        e.differs(&[], Some(h(52)), &reach, &[]),
    ] {
        assert!(changed.is_some(), "a pin that changed must be a difference");
    }
}

#[test]
fn what_a_wasm_pins_changes_with_either_tool_and_is_never_a_compiled_components() {
    let pin = wasm_pin(&h(1), &h(2));
    assert_eq!(pin, wasm_pin(&h(1), &h(2)));
    // Either tool, and the order.
    assert_ne!(pin, wasm_pin(&h(3), &h(2)));
    assert_ne!(pin, wasm_pin(&h(1), &h(3)));
    assert_ne!(pin, wasm_pin(&h(2), &h(1)));
    // Not the hash of either file, nor of the two put together without the head: a compiled component's entry holds the hash of a runner
    // file, and neither can be this value.
    for plain in [h(1), h(2), hash(&[h(1), h(2)].concat())] {
        assert_ne!(pin, plain);
    }
    // And an entry of one kind is refused at a start of the other.
    let mut e = entry(1, "/in/tool.wasm");
    e.runner = Some(pin);
    assert_eq!(e.differs(&[], Some(pin), &h(51), &[]), None);
    assert_eq!(e.differs(&[], Some(h(1)), &h(51), &[]), Some(Difference::Runner));
    assert_eq!(e.differs(&[], Some(wasm_pin(&h(1), &h(3))), &h(51), &[]), Some(Difference::Runner));
    let mut component = entry(1, "/in/tool.wasm");
    component.runner = Some(h(1));
    assert_eq!(component.differs(&[], Some(pin), &h(51), &[]), Some(Difference::Runner));
}
