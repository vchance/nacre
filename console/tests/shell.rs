//! Parsing and the built-ins.

use console::shell::{
    Command, ERROR, EndError, PLAIN, PROMPT, ParseError, RunError, Shell, System, parse,
};
use core::fmt::Write;

#[derive(Default)]
struct Fake {
    out: String,
    running: Vec<(u32, String)>,
}

impl Fake {
    /// What was printed, without the colours.
    fn text(&self) -> String {
        let out = self.out.replace(PROMPT, "> ");
        out.replace(ERROR, "").replace(PLAIN, "")
    }
}

impl Write for Fake {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.out.push_str(s);
        Ok(())
    }
}

impl System for Fake {
    fn program(&self, index: usize) -> Option<&str> {
        ["hello", "count"].get(index).copied()
    }
    fn running(&mut self, each: &mut dyn FnMut(u32, &str)) {
        for (n, name) in &self.running {
            each(*n, name);
        }
    }
    fn run(&mut self, name: &str) -> Result<u32, RunError> {
        if name != "hello" {
            return Err(RunError::NoSuchProgram);
        }
        let n = self.running.len() as u32 + 1;
        self.running.push((n, name.into()));
        Ok(n)
    }
    fn end(&mut self, number: u32) -> Result<(), EndError> {
        let before = self.running.len();
        self.running.retain(|(n, _)| *n != number);
        (self.running.len() < before)
            .then_some(())
            .ok_or(EndError::NoSuchProgram)
    }
    fn stats(&mut self) -> core::fmt::Result {
        self.write_str("bytes in 0\n")
    }
}

#[test]
fn parsing() {
    assert_eq!(parse(b""), Ok(Command::Nothing));
    assert_eq!(parse(b" \t "), Ok(Command::Nothing));
    assert_eq!(parse(b"help"), Ok(Command::Help));
    assert_eq!(parse(b" list "), Ok(Command::List));
    assert_eq!(parse(b"stats"), Ok(Command::Stats));
    assert_eq!(parse(b"run  hello"), Ok(Command::Run("hello")));
    assert_eq!(parse(b"end 12"), Ok(Command::End(12)));
    assert_eq!(parse(b"rm"), Err(ParseError::Unknown));
    assert_eq!(parse(b"run"), Err(ParseError::Missing));
    assert_eq!(parse(b"help me"), Err(ParseError::Extra));
    assert_eq!(parse(b"end +1"), Err(ParseError::Number));
    assert_eq!(parse(b"end 99999999999"), Err(ParseError::Number));
    assert_eq!(parse(&[b'x'; 300]), Err(ParseError::TooLong));
    assert_eq!(parse(b"\xff"), Err(ParseError::NotText));
    assert_eq!(parse(b"help\x1b"), Err(ParseError::NotText));
    let long = format!("run {}", "n".repeat(33));
    assert_eq!(parse(long.as_bytes()), Err(ParseError::Name));
}

#[test]
fn a_session() {
    let mut system = Fake::default();
    let mut shell = Shell::new();
    shell.start(&mut system).unwrap();
    for piece in ["run he", "llo\nlist\nen", "d 1\nend 1\nstats\nrun x\nno\n"] {
        shell.input(piece.as_bytes(), &mut system).unwrap();
    }
    assert_eq!(
        system.text(),
        "> started 1\n\
         > programs:\n  hello\n  count\nrunning:\n  1 hello\n\
         > ended 1\n\
         > no program 1\n\
         > bytes in 0\n\
         > no such program\n\
         > unknown command; try help\n\
         > "
    );
}

#[test]
fn a_line_too_long_is_refused_whole_and_interrupt_forgets_a_part() {
    let mut system = Fake::default();
    let mut shell = Shell::new();
    shell.input(&[b' '; 300], &mut system).unwrap();
    shell.input(b"help\n", &mut system).unwrap();
    assert_eq!(system.text(), "line too long\n> ");
    system.out.clear();
    shell.input(b"run hel", &mut system).unwrap();
    shell.interrupted(&mut system).unwrap();
    shell.input(b"stats\n", &mut system).unwrap();
    assert_eq!(system.text(), "> bytes in 0\n> ");
}

#[test]
fn errors_and_the_prompt_are_coloured_around_their_text() {
    let mut system = Fake::default();
    Shell::new().input(b"no\n", &mut system).unwrap();
    assert_eq!(
        system.out,
        "\x1b[91munknown command; try help\x1b[0m\n\x1b[1;32m> \x1b[0m"
    );
}
