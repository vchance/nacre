//! Text from a component, or about one, as one safe line. Only `alloc`: `start/tests/wasm_text.rs` of the main workspace includes this
//! file and tests it on the host.

use alloc::string::String;

/// Control characters (a newline, an escape sequence) written out, so that the text cannot move the cursor, end the line or pass
/// for a line of the runner's.
pub fn escape(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_control() {
            out.push_str(&alloc::format!("\\u{{{:x}}}", u32::from(c)));
        } else {
            out.push(c);
        }
    }
    out
}

/// What the root of an error says, as one plain line for a person: for an import that was not given, what the component asked for;
/// otherwise the text itself. Escaped (see [`escape`]).
pub fn line(root: &str) -> String {
    let said = match root.strip_prefix("unknown import: `").and_then(|r| r.strip_suffix("` has not been defined")) {
        Some(name) => alloc::format!("the component asked for `{name}`, which it is not given"),
        None => String::from(root),
    };
    escape(&said)
}
