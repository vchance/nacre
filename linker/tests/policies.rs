//! The list of policies (`docs/design-policy-file.md`, section 5).

use nacre_linker::list::{Damaged, Hash, hash, hex, seal};
use nacre_linker::policies::*;

fn h(n: u8) -> Hash {
    [n; 32]
}

fn entry(n: u8, path: &str) -> Entry {
    Entry { path: path.into(), program: h(n), copy: h(n + 100), volumes: vec![], libs: vec![], runner: None, vars: vec![] }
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
    let ok = format!("policy {a} {c} /bin/tool\nvolume v fat 1 2 3 -\nlib {l} /lib/a.so\nrunner {l}\nvar n v\n");
    assert!(Policies::read(&sealed(&ok)).is_ok());
    for lines in [
        format!("policy {a} {c} /bin/tool\npolicy {a} {c} /bin/tool\n"),
        "volume v x\n".to_string(),
        "var n v\n".to_string(),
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

#[test]
fn a_start_is_told_from_what_was_allowed() {
    let mut e = entry(1, "/bin/tool");
    e.libs = vec![("/lib/a.so".into(), h(50))];
    e.runner = Some(h(52));
    e.volumes = vec![("photos".into(), "fat 1 2 3 -".into())];
    let libs = vec![("/lib/a.so".to_string(), h(50))];
    let stick = vec!["fat 1 2 3 -".to_string()];
    assert_eq!(e.differs(&libs, Some(h(52)), &stick), None);
    assert_eq!(e.differs(&[("/lib/a.so".into(), h(51))], Some(h(52)), &stick), Some(Difference::Library("/lib/a.so".into())));
    assert_eq!(e.differs(&[], Some(h(52)), &stick), Some(Difference::Libraries("/lib/a.so".into())));
    let more = vec![libs[0].clone(), ("/lib/b.so".to_string(), h(1))];
    assert_eq!(e.differs(&more, Some(h(52)), &stick), Some(Difference::Libraries("/lib/b.so".into())));
    assert_eq!(e.differs(&libs, Some(h(53)), &stick), Some(Difference::Runner));
    assert_eq!(e.differs(&libs, None, &stick), Some(Difference::Runner));
    // A stick by its identity, whatever it is called: another one, one more, and none.
    assert_eq!(e.differs(&libs, Some(h(52)), &["fat 9 2 3 -".to_string()]), Some(Difference::Stick("fat 9 2 3 -".into())));
    let two = vec![stick[0].clone(), "fat 9 2 3 -".to_string()];
    assert_eq!(e.differs(&libs, Some(h(52)), &two), Some(Difference::Stick("fat 9 2 3 -".into())));
    assert_eq!(e.differs(&libs, Some(h(52)), &[]), Some(Difference::Missing("fat 1 2 3 -".into())));
}
