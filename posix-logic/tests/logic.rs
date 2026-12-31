use nacre_posix::path::{self, same};
use nacre_posix::time::{Tm, format, join, split};

fn text(f: &str, seconds: i64) -> String {
    let mut out = [0; 128];
    let n = format(&mut out, f.as_bytes(), &split(seconds).unwrap()).unwrap();
    String::from_utf8(out[..n].to_vec()).unwrap()
}

#[test]
fn known_dates() {
    assert_eq!(text("%F %T %a %j", 0), "1970-01-01 00:00:00 Thu 001");
    assert_eq!(text("%F %T %A", -1), "1969-12-31 23:59:59 Wednesday");
    assert_eq!(text("%F %a", 951_782_400), "2000-02-29 Tue");
    assert_eq!(text("%c", 1_800_000_000), "Fri Jan 15 08:00:00 2027");
    assert_eq!(text("%x %X %p %I|%e|%%|%Q", 1_800_000_000), "01/15/27 08:00:00 AM 08|15|%|%Q");
    // 2027-01-01 is a Friday: the last week of the ISO year before.
    assert_eq!(text("%G-W%V-%u %U %W", 1_798_761_600), "2026-W53-5 00 00");
}

#[test]
fn there_and_back() {
    for day in -200_000..200_000i64 {
        let seconds = day * 86_400 + 3_723;
        let tm = split(seconds).unwrap();
        assert_eq!(join(&tm), seconds);
        assert!((0..12).contains(&tm.mon) && (1..=31).contains(&tm.mday));
    }
    // `mktime` carries what is out of range.
    let tm = Tm { year: 100, mon: 13, mday: 0, hour: 25, ..Tm::default() };
    assert_eq!(join(&tm), join(&Tm { year: 101, mon: 1, mday: 1, hour: 1, ..Tm::default() }));
}

#[test]
fn what_does_not_fit_is_refused() {
    let tm = split(0).unwrap();
    assert_eq!(format(&mut [0; 4], b"%Y", &tm), None);
    assert_eq!(format(&mut [0; 5], b"%Y", &tm), Some(4));
    assert_eq!(format(&mut [], b"", &tm), None);
}

#[test]
fn a_path_names_only_what_was_handed_over_under_it() {
    assert!(same(b"/a/b.lua", b"/a/b.lua"));
    assert!(same(b"a//./b.lua", b"/a/b.lua"));
    assert!(same(b"/x/../a/b.lua", b"/a/b.lua"));
    for no in [&b"/a/b"[..], b"/a/b.lua/", b"/../a/b.lua", b"/a", b"", b"/", b"b.lua", b"/A/b.lua"] {
        assert!(!same(no, b"/a/b.lua"), "{no:?}");
    }
}

#[test]
fn the_last_part_of_a_path() {
    use nacre_posix::path::last;
    assert_eq!(last(b"/usr/lib/libfoo.so"), b"libfoo.so");
    assert_eq!(last(b"libfoo.so"), b"libfoo.so");
    assert_eq!(last(b"lib/"), b"");
}

mod folders {
    use nacre_posix::path::{Bad, Full, NAME_MOST, PATH_MOST, below, towards, within};

    fn full(path: &str) -> Result<(String, bool), Bad> {
        Full::of(path.as_bytes()).map(|f| (String::from_utf8(f.bytes().to_vec()).unwrap(), f.folder))
    }

    #[test]
    fn resolved_as_text() {
        assert_eq!(full("/a/b"), Ok(("a/b".into(), false)));
        assert_eq!(full("a//b/./c"), Ok(("a/b/c".into(), false)));
        assert_eq!(full("/a/b/.."), Ok(("a".into(), true)));
        assert_eq!(full("/a/b/../../c"), Ok(("c".into(), false)));
        assert_eq!(full("/a/"), Ok(("a".into(), true)));
        assert_eq!(full("/"), Ok(("".into(), true)));
        assert_eq!(full("..."), Ok(("...".into(), false)));
        assert_eq!(full(""), Err(Bad::Empty));
        assert_eq!(full("/.."), Err(Bad::Above));
        assert_eq!(full("a/../.."), Err(Bad::Above));
    }

    #[test]
    fn long_names_and_paths() {
        assert!(full(&"n".repeat(NAME_MOST)).is_ok());
        assert_eq!(full(&"n".repeat(NAME_MOST + 1)), Err(Bad::Long));
        assert!(full(&"a/".repeat(PATH_MOST / 2)).is_ok());
        assert_eq!(full(&"a/".repeat(PATH_MOST / 2 + 1)), Err(Bad::Long));
        // A relative path of the full length, which gains nothing.
        assert!(full(&format!("{}b", "a/".repeat(PATH_MOST / 2 - 1))).is_ok());
    }

    #[test]
    fn inside_and_above() {
        assert_eq!(below(b"src/a", b"src"), Some(&b"a"[..]));
        assert_eq!(below(b"src", b"src"), Some(&b""[..]));
        assert_eq!(below(b"srcx", b"src"), None);
        assert_eq!(below(b"sr", b"src"), None);
        assert_eq!(below(b"any/x", b""), Some(&b"any/x"[..]));
        assert_eq!(towards(b"", b"vol/x/y"), Some(&b"vol"[..]));
        assert_eq!(towards(b"vol", b"vol/x/y"), Some(&b"x"[..]));
        assert_eq!(towards(b"vol/x/y", b"vol/x/y"), None);
        assert_eq!(towards(b"vo", b"vol/x"), None);
        let roots = [&b"a"[..], b"a/b", b"c"];
        let found = |path: &'static [u8]| within(path, roots.iter().copied());
        assert_eq!(found(b"a/x"), Some((0, &b"x"[..])));
        assert_eq!(found(b"a/b/x"), Some((1, &b"x"[..])));
        assert_eq!(found(b"a/bx"), Some((0, &b"bx"[..])));
        assert_eq!(found(b"d"), None);
    }
}

#[test]
fn one_path_handed_over_twice_is_seen() {
    let of = |paths: &[&str]| path::twice(paths.iter().map(|p| p.as_bytes()));
    assert!(of(&["a", "b", "a"]));
    assert!(of(&["a/b", "a/b"]));
    assert!(!of(&["a", "a/b", "ab"]));
    assert!(!of(&[]));
}

/// An inner permission may add to the outer one and never take away.
#[test]
fn what_is_written_keeps_nothing_in_it_from_writing() {
    let of = |paths: &[(&'static str, bool)]| path::kept_inside(paths.iter().map(|&(p, w)| (p.as_bytes(), w)));
    assert_eq!(of(&[("a/b", false), ("a", true)]), Some((0, 1)));
    assert_eq!(of(&[("a", true), ("a", false)]), Some((1, 0)));
    assert_eq!(of(&[("a", false), ("a/b", true)]), None);
    assert_eq!(of(&[("ab", false), ("a", true)]), None);
    assert_eq!(of(&[("a", false), ("b", false)]), None);
    assert_eq!(of(&[("a", true), ("a/b", true)]), None);
}
