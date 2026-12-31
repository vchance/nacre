//! The text rules of the WebAssembly runner (`wasm/engine/src/text.rs`), tested here because the engine's own workspace is built for
//! a bare target only. The file is included, so what is tested is what the runner has: it needs `alloc` and nothing else.
extern crate alloc;

#[path = "../../wasm/engine/src/text.rs"]
mod text;

use text::{escape, line};

#[test]
fn control_characters_are_written_out() {
    assert_eq!(escape("a\x1b[2Jb\nc\td\x18e\r"), "a\\u{1b}[2Jb\\u{a}c\\u{9}d\\u{18}e\\u{d}");
    assert_eq!(escape("plain text, ünïcode and `quotes`"), "plain text, ünïcode and `quotes`");
    assert_eq!(escape(""), "");
}

#[test]
fn what_is_escaped_stays_one_line_and_is_escaped_once() {
    let said = escape("x\ny\x1b");
    assert!(!said.contains('\n') && !said.contains('\x1b'));
    assert_eq!(escape(&said), said);
}

#[test]
fn an_import_that_is_not_given_is_named() {
    assert_eq!(
        line("unknown import: `wasi:clocks/system-clock@0.3.0#now` has not been defined"),
        "the component asked for `wasi:clocks/system-clock@0.3.0#now`, which it is not given"
    );
}

#[test]
fn a_name_that_holds_control_characters_cannot_move_the_cursor() {
    let said = line("unknown import: `a\x1b[2J\nb` has not been defined");
    assert!(!said.contains('\x1b') && !said.contains('\n'), "{said:?}");
    assert!(said.contains("\\u{1b}"));
    let trap = line("wasm trap: unreachable\x07\n$ rm -rf");
    assert!(!trap.contains('\n') && !trap.contains('\x07'), "{trap:?}");
}

#[path = "../../wasm/engine/src/path.rs"]
mod path;

#[test]
fn a_path_never_leaves_its_folder() {
    use path::{Refused, parse};
    for leaving in ["/", "/etc", "/in/a", "..", "../secret", "a/../b", "a/..", "a/b/../../..", "./..", "a/./../b"] {
        assert_eq!(parse(leaving), Err(Refused::Leaves), "{leaving}");
    }
    assert_eq!(parse(""), Err(Refused::Empty));
    assert_eq!(parse("a\0b"), Err(Refused::Odd));
    assert_eq!(parse(&"x".repeat(256)), Err(Refused::TooLong));
    assert_eq!(parse(&"x".repeat(255)).unwrap().names.len(), 1);
    assert_eq!(parse(&format!("{}/a", "y/".repeat(3000))), Err(Refused::TooLong));
    for hidden in [".nacre", ".nacre/x", "a/.nacre", "a/.nacre/b", "./.nacre/"] {
        assert_eq!(parse(hidden), Err(Refused::Hidden), "{hidden}");
    }
    // Names that only look like it are names.
    for fine in [".nacres", "..a", "a..", "...", ".nacre.", "a b", "ü", "\\", "a\n"] {
        assert_eq!(parse(fine).unwrap().names.len(), 1, "{fine:?}");
    }
}

#[test]
fn a_path_goes_down_name_by_name() {
    use path::parse;
    let p = parse("a//b/./c/").unwrap();
    assert_eq!((p.names.as_slice(), p.folder, p.joined().as_str()), (&["a".to_string(), "b".into(), "c".into()][..], true, "a/b/c"));
    let here = parse(".").unwrap();
    assert!(here.names.is_empty() && !here.folder);
    assert!(parse("./").unwrap().names.is_empty());
    assert!(parse("a").unwrap().names == ["a"] && !parse("a").unwrap().folder);
}
