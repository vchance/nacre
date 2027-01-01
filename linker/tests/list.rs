//! The owner's list (`docs/design-shared-libraries.md`, stage 3).

use nacre_linker::list::*;
use proptest::prelude::*;

fn h(n: u8) -> Hash {
    [n; 32]
}

fn lib(n: u8, name: &str, needs: &[&str]) -> Library {
    Library { hash: h(n), name: name.into(), needs: needs.iter().map(|&n| n.into()).collect() }
}

fn program(n: u8, kind: Kind, path: &str) -> Option<Program> {
    Some(Program { hash: h(n), kind, path: path.into() })
}

fn two() -> List {
    let mut list = List::default();
    assert_eq!(list.add(lib(1, "libz.so.1", &["libc.so.1"])), Ok(true));
    assert_eq!(list.add(lib(2, "libpng.so", &["libz.so.1"])), Ok(true));
    assert_eq!(list.allow(&h(1), program(10, Kind::Needs, "/bin/png")), Ok(None));
    assert_eq!(list.allow(&h(2), None), Ok(None));
    list
}

#[test]
fn a_list_is_read_as_it_was_written() {
    for list in [List::default(), two()] {
        assert_eq!(List::read(&list.write()), Ok(list));
    }
}

#[test]
fn a_damaged_or_cut_list_gives_nothing() {
    let file = two().write();
    for length in 0..file.len() {
        assert_eq!(List::read(&file[..length]), Err(Damaged), "cut at {length}");
    }
    for at in 0..file.len() {
        for bit in 0..8 {
            let mut bad = file.clone();
            bad[at] ^= 1 << bit;
            assert_eq!(List::read(&bad), Err(Damaged), "byte {at}, bit {bit}");
        }
    }
}

/// A file whose digest is right and whose lines break a rule.
#[test]
fn a_list_that_breaks_a_rule_is_damaged() {
    let sealed = |lines: &str| {
        let body = format!("nacre libraries 1\n{lines}");
        let digest = hash(body.as_bytes())[..8].iter().fold(0u64, |held, &b| held << 8 | u64::from(b));
        format!("{body}end {digest:016x}\n").into_bytes()
    };
    let (a, b, p) = (hex(&h(1)), hex(&h(2)), hex(&h(10)));
    assert!(List::read(&sealed(&format!("lib {a} libz.so.1\nuse {a} {p} needs /bin/png\n"))).is_ok());
    for lines in [
        format!("lib {a} libz.so.1\nlib {a} libz.so.1\n"),
        format!("lib {a} any\n"),
        format!("lib {a} a/b\n"),
        format!("lib {a} libz.so.1 \n"),
        format!("use {a} any\n"),
        format!("lib {a} libz.so.1\nuse {a} any\nuse {a} any\n"),
        format!("lib {a} libz.so.1\nlib {b} libz.so.1\nuse {a} any\nuse {b} any\n"),
        format!("lib {a} libz.so.1\nuse {a} {p} needs a\tb\n"),
        format!("lib {a} libz.so.1\nuse {a} {p} wants /bin/png\n"),
        format!("lib {a} libz.so.1\nuse {a} any\nlib {b} libm\n"),
    ] {
        assert_eq!(List::read(&sealed(&lines)), Err(Damaged), "{lines:?}");
    }
}

#[test]
fn a_name_that_only_looks_like_one_is_none() {
    for name in ["", "any", "all", ".x", "-x", "lib z", "lib/z", "libz.so.1\n", "lib\u{456}z", "l\u{1b}[2J", "a@b", &"a".repeat(65)] {
        assert!(!is_name(name.as_bytes()), "{name:?}");
    }
    assert!(is_name(b"libstdc++.so.6"));
    assert_eq!(shown_path("/bin/p\u{1b}ng\u{456}"), "/bin/p?ng?");
    let long = shown_path(&"/a".repeat(100));
    assert_eq!((long.len(), &long[..3]), (PATH_MOST, "..."));
    assert_eq!(shown_path(&long), long);
}

#[test]
fn a_program_is_its_content_and_its_own_build_is_taken_first() {
    let mut list = two();
    assert_eq!(list.choose(&h(10), b"libz.so.1").map(|l| l.hash), Some(h(1)));
    // Changed: the same path, other content.
    assert_eq!(list.choose(&h(11), b"libz.so.1"), None);
    assert_eq!(list.changed("bin/png", &h(11), b"libz.so.1"), Some(h(10)));
    assert_eq!(list.changed("/tmp/png", &h(11), b"libz.so.1"), None);
    // Two builds of one name.
    assert_eq!(list.add(lib(3, "libz.so.1", &[])), Ok(true));
    assert_eq!(list.find("libz.so.1"), [h(1), h(3)]);
    assert_eq!(list.find(&format!("libz.so.1@{}", short(&h(3)))), [h(3)]);
    assert_eq!(list.find("libz.so.1@03"), [] as [Hash; 0]);
    assert_eq!(list.allow(&h(3), None), Ok(None));
    assert_eq!(list.choose(&h(10), b"libz.so.1").map(|l| l.hash), Some(h(1)));
    assert_eq!(list.choose(&h(11), b"libz.so.1").map(|l| l.hash), Some(h(3)));
    assert_eq!(list.allow(&h(3), program(10, Kind::Needs, "/bin/png")), Ok(Some(h(1))));
    assert_eq!(list.choose(&h(10), b"libz.so.1").map(|l| l.hash), Some(h(3)));
}

#[test]
fn the_list_is_bounded() {
    let mut list = List::default();
    for n in 0..LIBRARIES_MOST as u8 {
        assert_eq!(list.add(lib(n, &format!("lib{n}"), &[])), Ok(true));
    }
    assert_eq!(list.add(lib(200, "more", &[])), Err(Refused::Libraries));
    for n in 0..PER_PROGRAM as u8 {
        assert_eq!(list.allow(&h(n), program(100, Kind::May, "/p")), Ok(None));
    }
    assert_eq!(list.allow(&h(9), program(100, Kind::May, "/p")), Err(Refused::Program));
    let mut n = 0u32;
    while list.uses.len() < USES_MOST {
        let mut hash = [7; 32];
        hash[..4].copy_from_slice(&n.to_le_bytes());
        let path = "p".repeat(PATH_MOST);
        list.allow(&h((n % 32) as u8), Some(Program { hash, kind: Kind::Needs, path })).unwrap();
        n += 1;
    }
    assert_eq!(list.allow(&h(20), None), Err(Refused::Uses));
    // The longest file there can be is within what is read.
    let need = "n".repeat(NAME_MOST);
    for library in &mut list.libraries {
        library.needs = vec![need.clone(); nacre_linker::NEEDED_MOST];
        library.name.push_str(&"x".repeat(NAME_MOST - library.name.len()));
    }
    let file = list.write();
    assert!(file.len() <= FILE_MOST, "{}", file.len());
    assert!(List::read(&file).is_ok());
}

#[test]
fn what_a_change_takes_from_whom() {
    let list = two();
    let lost = |after: &List| {
        list.losses(after).into_iter().map(|(p, name, loss)| (p.map(|p| p.path.clone()), name, loss)).collect::<Vec<_>>()
    };
    let png = Some("/bin/png".to_string());
    let z = "libz.so.1".to_string();
    let mut after = list.clone();
    after.remove(&h(1));
    assert_eq!(lost(&after), [(png.clone(), z.clone(), Loss::Start)]);
    let mut after = list.clone();
    after.remove(&h(2));
    assert_eq!(lost(&after), [(None, "libpng.so".to_string(), Loss::Start)]);
    // A build for any is left: nothing is lost.
    let mut with = list.clone();
    with.add(lib(3, "libz.so.1", &[])).unwrap();
    with.allow(&h(3), None).unwrap();
    let mut after = with.clone();
    after.remove(&h(1));
    assert_eq!(with.losses(&after), []);
    // A plugin's program starts without; one led to it by a library does not.
    let mut list = List::default();
    list.add(lib(1, "libz.so.1", &[])).unwrap();
    list.add(lib(2, "vector.so", &["libz.so.1"])).unwrap();
    list.allow(&h(1), program(10, Kind::Takes, "/bin/lua")).unwrap();
    let mut after = list.clone();
    after.remove(&h(1));
    assert_eq!(list.losses(&after)[0].2, Loss::Without);
    list.allow(&h(2), program(10, Kind::Takes, "/bin/lua")).unwrap();
    let mut after = list.clone();
    after.remove(&h(1));
    assert_eq!(list.losses(&after)[0].2, Loss::Start);
}

proptest! {
    /// Whatever is done to a list, the file it makes reads back as it.
    #[test]
    fn what_is_done_can_be_written_and_read(steps in proptest::collection::vec((0..3u8, 0..40u8, 0..40u8), 0..300)) {
        let mut list = List::default();
        for (what, a, b) in steps {
            match what {
                0 => { let _ = list.add(lib(a, &format!("lib{}", a % 5), &["libc.so.1"])); }
                1 => { let _ = list.allow(&h(a), (b > 4).then(|| program(b, Kind::Needs, "/bin/x y").unwrap())); }
                _ => list.remove(&h(a)),
            }
        }
        prop_assert_eq!(List::read(&list.write()), Ok(list));
    }

    #[test]
    fn any_bytes_are_refused_or_read(bytes in proptest::collection::vec(any::<u8>(), 0..600)) {
        let _ = List::read(&bytes);
    }
}

#[test]
fn a_loss_through_what_a_plugin_needs_is_named() {
    // Lua is handed a plugin by name, which needs a library that any may use,
    // which needs libz.so, which any may use too.
    let mut list = List::default();
    list.add(lib(1, "vector.so", &["libmid.so"])).unwrap();
    list.add(lib(2, "libmid.so", &["libz.so"])).unwrap();
    list.add(lib(3, "libz.so", &[])).unwrap();
    list.allow(&h(1), program(10, Kind::Takes, "/bin/lua")).unwrap();
    list.allow(&h(2), None).unwrap();
    list.allow(&h(3), None).unwrap();
    for gone in [h(3), h(2)] {
        let mut after = list.clone();
        after.remove(&gone);
        let named = list.losses(&after).iter().any(|(p, _, loss)| p.is_some_and(|p| p.path == "/bin/lua") && *loss == Loss::Start);
        assert!(named, "{:?}", list.losses(&after));
    }
}

#[test]
fn a_path_keeps_its_volume() {
    assert!(same_path("/bin/png", "bin/png"));
    assert!(!same_path("/bin/png", "stick:/bin/png"));
    assert!(same_path("STICK:/bin/png", "stick:BIN/PNG"));
    assert!(!same_path("a:/bin/png", "b:/bin/png"));
    let long = format!("NACRE-4F2A:/{}png", "d/".repeat(100));
    let kept = shown_path(&long);
    assert_eq!(kept.len(), PATH_MOST);
    assert!(kept.starts_with("NACRE-4F2A:...") && kept.ends_with("png"), "{kept}");
    assert_eq!(shown_path(&kept), kept);
    assert_eq!(printable(&long), long);
}

/// `deny` of a pool's file leaves a stick's, and goes on by the path where
/// the file cannot be read.
#[test]
fn deny_takes_from_the_file_that_is_named() {
    let mut list = List::default();
    list.add(lib(1, "libz.so.1", &[])).unwrap();
    list.allow(&h(1), program(10, Kind::Needs, "/bin/png")).unwrap();
    list.allow(&h(1), program(11, Kind::Needs, "stick:/bin/png")).unwrap();
    let left = |who| {
        let mut list = list.clone();
        list.deny(&[h(1)], who);
        list.uses.iter().map(|u| u.program.as_ref().unwrap().path.clone()).collect::<Vec<_>>()
    };
    assert_eq!(left(Who::File(None, "/bin/png")), ["stick:/bin/png"]);
    assert_eq!(left(Who::File(None, "stick:bin/png")), ["/bin/png"]);
    assert_eq!(left(Who::File(Some(h(11)), "/elsewhere")), ["/bin/png"]);
    let ten = short(&h(10));
    assert_eq!(left(Who::Digits(&ten)), ["stick:/bin/png"]);
    assert_eq!(left(Who::Digits("0a")), ["/bin/png", "stick:/bin/png"]);
    assert_eq!(left(Who::Any), ["/bin/png", "stick:/bin/png"]);
}

#[test]
fn two_hashes_that_begin_alike_are_printed_longer() {
    let mut list = List::default();
    let mut twin = h(1);
    twin[8] = 2;
    list.add(lib(1, "a", &[])).unwrap();
    assert_eq!(list.digits(&h(1)).len(), SHOWN);
    list.add(Library { hash: twin, name: "a".into(), needs: vec![] }).unwrap();
    assert_eq!(list.digits(&h(1)), hex(&h(1))[..18].to_string());
    assert_eq!(list.find(&format!("a@{}", list.digits(&h(1)))), [h(1)]);
}

#[test]
fn what_a_start_takes_is_counted_with_what_the_libraries_need() {
    let list = two();
    let mut taken = list.taken(&h(10), &["libpng.so"]);
    taken.sort_unstable();
    assert_eq!(taken, ["libc.so.1", "libpng.so", "libz.so.1"]);
}

#[test]
fn a_copy_is_known_by_its_name() {
    for name in ["lib-00ff", ".incoming-lib-00ff"] {
        assert!(is_copy(name), "{name}");
    }
    for name in ["libraries", "libraries.damaged", "aliases", ".incoming-libraries"] {
        assert!(!is_copy(name), "{name}");
    }
}

/// The file a list made before `seal` and `unseal` were taken out of it: written here by hand, with its own digest, so that what the
/// library list keeps on disks already out there is read as it was, and written as it was.
#[test]
fn a_library_list_of_before_is_the_same_bytes() {
    let (a, b, p) = (hex(&h(1)), hex(&h(2)), hex(&h(10)));
    let body = format!("nacre libraries 1\nlib {a} libz.so.1 libc.so.1\nlib {b} libpng.so libz.so.1\nuse {a} {p} needs /bin/png\nuse {b} any\n");
    let digest = hash(body.as_bytes())[..8].iter().fold(0u64, |held, &x| held << 8 | u64::from(x));
    let old = format!("{body}end {digest:016x}\n").into_bytes();
    assert_eq!(two().write(), old);
    assert_eq!(List::read(&old), Ok(two()));
    assert_eq!(List::default().write(), {
        let body = "nacre libraries 1\n";
        let digest = hash(body.as_bytes())[..8].iter().fold(0u64, |held, &x| held << 8 | u64::from(x));
        format!("{body}end {digest:016x}\n").into_bytes()
    });
}
