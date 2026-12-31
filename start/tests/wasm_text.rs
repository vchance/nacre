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
