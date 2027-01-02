//! Parsing and the built-ins.

use console::shell::{
    AliasCommand, At, Command, Destination, Launch, ERROR, EndError, Failure, FileCommand, NetCommand, PLAIN, PROMPT, ParseError, RunError, Shell, System, Unmade, parse,
    print_bytes, print_listed, split_path, typeable, unmade, Separate, Short,
};
use core::fmt::Write;

fn at(word: &str) -> At<'_> {
    At::typed(word)
}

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
    assert_eq!(parse(b"off"), Ok(Command::Off));
    assert_eq!(parse(b"off now"), Err(ParseError::Extra));
    assert_eq!(parse(b"offf"), Err(ParseError::Unknown));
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

#[test]
fn file_commands() {
    let file = |line: &'static str| match parse(line.as_bytes()) {
        Ok(Command::File(command)) => Ok(command),
        Ok(other) => panic!("{other:?}"),
        Err(error) => Err(error),
    };
    assert_eq!(file("files"), Ok(FileCommand::List(at(""))));
    assert_eq!(file("files /"), Ok(FileCommand::List(at(""))));
    assert_eq!(file("files /a/b/"), Ok(FileCommand::List(at("a/b"))));
    assert_eq!(file("files a b"), Err(ParseError::Extra));
    assert_eq!(file("show a/b"), Ok(FileCommand::Show(at("a/b"))));
    assert_eq!(file("show a/b 12"), Ok(FileCommand::ShowVersion(at("a/b"), 12)));
    assert_eq!(file("versions a/b"), Ok(FileCommand::Versions(at("a/b"))));
    assert_eq!(file("versions"), Ok(FileCommand::Versions(at(""))));
    assert_eq!(file("restore a/b 7"), Ok(FileCommand::Restore(at("a/b"), Some(7))));
    assert_eq!(file("restore a/b"), Ok(FileCommand::Restore(at("a/b"), None)));
    assert_eq!(file("info a/b"), Ok(FileCommand::Info(at("a/b"))));
    for wrong in ["show a 0", "show a x", "show a +1", "restore a -1", "restore a 1.0"] {
        assert_eq!(file(wrong), Err(ParseError::Version), "{wrong}");
    }
    assert_eq!(file("restore a 1 2"), Err(ParseError::Extra));
    // What is the shell's own is closed in the past too, by any spelling.
    // `.`, `..` and an empty name are no names to the file system, which
    // refuses them (`files/tests/service.rs`).
    for theirs in [".nacre", ".nacre/", "/.nacre/x", ".nacre/volumes"] {
        for command in ["versions", "info"] {
            assert!(file(format!("{command} {theirs}").leak()).is_err(), "{command} {theirs}");
        }
        assert!(file(format!("show {theirs} 3").leak()).is_err(), "show {theirs}");
        assert!(file(format!("restore {theirs} 3").leak()).is_err(), "restore {theirs}");
    }
    assert_eq!(file("show"), Err(ParseError::Missing));
    assert_eq!(file("show /"), Err(ParseError::Missing));
    assert_eq!(file("remove /x"), Ok(FileCommand::Remove(at("x"), false)));
    assert_eq!(file("remove x y"), Err(ParseError::Extra));
    // The text is what was typed after one blank, with its own blanks.
    assert_eq!(file("write a one two"), Ok(FileCommand::Write(at("a"), "one two")));
    assert_eq!(file(" \twrite \t a  one\ttwo "), Ok(FileCommand::Write(at("a"), " one\ttwo ")));
    // Nothing to write is a slip, not an empty file in place of a full one.
    assert_eq!(file("write a"), Err(ParseError::Missing));
    assert_eq!(file("write a "), Err(ParseError::Missing));
    assert_eq!(file("write"), Err(ParseError::Missing));
    assert_eq!(file("write / text"), Err(ParseError::Missing));
    assert_eq!(file("writer a b"), Err(ParseError::Unknown));
}

#[test]
fn what_a_file_holds_cannot_drive_the_terminal() {
    let shown = |bytes: &[u8], lines| {
        let mut out = String::new();
        print_bytes(&mut out, bytes, lines).unwrap();
        out
    };
    assert_eq!(shown(b"a line\n\tanother\n", true), "a line\n\tanother\n");
    assert_eq!(shown(b"a\nname\t", false), "a\\x0aname\\x09");
    assert_eq!(shown(b"\x1b[2J\r\x07ok\x7f\x9b", true), "\\x1b[2J\\x0d\\x07ok\\x7f\\x9b");
    let all: Vec<u8> = (0..=255).collect();
    for lines in [false, true] {
        assert!(shown(&all, lines).bytes().all(|b| matches!(b, b' '..=b'~') || lines && matches!(b, b'\n' | b'\t')));
    }
}

/// `Fake` with files: the default is a system that has none.
#[derive(Default)]
struct WithFiles(Fake);

impl Write for WithFiles {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.0.write_str(s)
    }
}

impl System for WithFiles {
    fn program(&self, _: usize) -> Option<&str> {
        None
    }
    fn running(&mut self, _: &mut dyn FnMut(u32, &str)) {}
    fn run(&mut self, _: &str) -> Result<u32, RunError> {
        Err(RunError::NoSuchProgram)
    }
    fn end(&mut self, _: u32) -> Result<(), EndError> {
        Err(EndError::NoSuchProgram)
    }
    fn stats(&mut self) -> core::fmt::Result {
        Ok(())
    }
    fn has_files(&self) -> bool {
        true
    }
    fn file(&mut self, command: FileCommand<'_>) -> Result<(), Failure> {
        match command {
            FileCommand::Show(At { path: "lost", .. }) => Err(Failure::Print),
            FileCommand::Show(At { path, .. }) => Ok(writeln!(self, "in {path}")?),
            _ => Err(Failure::Said("not today")),
        }
    }
    fn off(&mut self) -> Result<(), Failure> {
        Ok(writeln!(self, "finished")?)
    }
    fn net(&mut self, command: NetCommand<'_>) -> Result<(), Failure> {
        // The port 3, and port 1 of the hub there and port 4 of the next.
        match command {
            NetCommand::Address => Err(Failure::NoAdapter(3)),
            _ => Err(Failure::NoAdapter(3 | 0x41 << 8)),
        }
    }
}

#[test]
fn off_is_the_systems_and_a_shell_without_files_says_so() {
    let mut system = Fake::default();
    Shell::new().input(b"off\n", &mut system).unwrap();
    assert_eq!(system.text(), "there are no files to finish\n> ");
    let mut system = WithFiles::default();
    Shell::new().input(b"off\nshow a\n", &mut system).unwrap();
    assert_eq!(system.0.text(), "finished\n> in a\n> ");
}

#[test]
fn a_missing_adapter_is_said_with_its_port() {
    let mut system = WithFiles::default();
    Shell::new()
        .input(b"network\nlookup a\n", &mut system)
        .unwrap();
    assert!(system.0.text().starts_with(
        "there is no network adapter on port 3\n> there is no network adapter on port 3.1.4\n"
    ));
}

#[test]
fn file_commands_are_carried_out_where_there_are_files() {
    let mut without = Fake::default();
    Shell::new().input(b"files\nhelp\n", &mut without).unwrap();
    assert!(without.text().starts_with("there is no file system\n> "));
    assert!(!without.text().contains("remove <file>"));

    let mut with = WithFiles::default();
    Shell::new().input(b"show a\nremove a\nhelp\n", &mut with).unwrap();
    assert!(with.0.text().starts_with("in a\n> not today\n> help "));
    assert!(with.0.text().contains("remove <file>"));
    // Only a terminal that is gone ends the shell.
    assert!(Shell::new().input(b"show lost\n", &mut with).is_err());
}

#[test]
fn network_commands() {
    assert_eq!(parse(b"network"), Ok(Command::Net(NetCommand::Address)));
    assert_eq!(parse(b"lookup a.b"), Ok(Command::Net(NetCommand::Lookup("a.b"))));
    assert_eq!(parse(b"ping 10.0.2.2"), Ok(Command::Net(NetCommand::Ping("10.0.2.2"))));
    assert_eq!(parse(b"fetch http://a/b /c/d"), Ok(Command::Net(NetCommand::Fetch("http://a/b", at("c/d")))));
    for (line, error) in [
        ("network x", ParseError::Extra), ("lookup", ParseError::Missing), ("ping a b", ParseError::Extra),
        ("fetch http://a/b", ParseError::Missing), ("fetch http://a/b /", ParseError::Missing), ("fetch a b c", ParseError::Extra),
    ] {
        assert_eq!(parse(line.as_bytes()), Err(error), "{line}");
    }
    let mut without = Fake::default();
    Shell::new().input(b"network\nhelp\n", &mut without).unwrap();
    assert!(without.text().starts_with("there is no network\n> "));
    assert!(!without.text().contains("fetch"));
}

#[test]
fn a_name_with_blanks_goes_in_quotes() {
    let copy = |from, path| Ok(Command::Copy(at(from), Destination { volume: None, path, into: false }));
    assert_eq!(parse(b"copy a.txt /d/b/"), Ok(Command::Copy(at("a.txt"), Destination { volume: None, path: "d/b", into: true })));
    assert_eq!(parse(b"copy \"MY NOTES.TXT\" notes"), copy("MY NOTES.TXT", "notes"));
    assert_eq!(parse(b"copy  \"my dir/a b\"\t\"c d\" "), copy("my dir/a b", "c d"));
    assert_eq!(parse(b"files \"a b\""), Ok(Command::File(FileCommand::List(at("a b")))));
    assert_eq!(parse(b"show \"a b\""), Ok(Command::File(FileCommand::Show(at("a b")))));
    assert_eq!(parse(b"remove \"a \"b\""), Err(ParseError::Quote));
    assert_eq!(parse(b"fetch http://h/x \"a b\""), Ok(Command::Net(NetCommand::Fetch("http://h/x", at("a b")))));
    assert_eq!(parse(b"copy"), Err(ParseError::Missing));
    assert_eq!(parse(b"copy a"), Err(ParseError::Missing));
    assert_eq!(parse(b"copy \"a b\""), Err(ParseError::Missing));
    // More than one file: each is as if typed alone, and the last path says where to.
    let all = |line: &'static [u8]| match parse(line) {
        Ok(Command::CopyAll(from, to)) => (from.each().collect::<Vec<_>>(), to),
        other => panic!("{other:?}"),
    };
    let root = |volume| Destination { volume: Some(volume), path: "", into: true };
    assert_eq!(all(b"copy a b c"), (vec![at("a"), at("b")], Destination { volume: None, path: "c", into: false }));
    assert_eq!(all(b"copy  /x/a.txt \"a b\"\tc  S:  "), (vec![at("x/a.txt"), at("a b"), at("c")], root("S")));
    assert_eq!(all(b"copy v:a b v:"), (vec![At { volume: Some("v"), path: "a" }, at("b")], root("v")));
    assert_eq!(parse(b"copy a / S:"), Err(ParseError::Missing));
    assert_eq!(parse(b"copy a \"b S:"), Err(ParseError::Quote));
    assert_eq!(parse(b"copy / b"), Err(ParseError::Missing));
    // No blank between the quotes, or no quote at a word's end: as typed.
    assert_eq!(parse(b"show \"a\""), Ok(Command::File(FileCommand::Show(at("\"a\"")))));
    assert_eq!(parse(b"show \""), Err(ParseError::Quote));
    assert_eq!(parse(b"copy \"a\" c"), copy("\"a\"", "c"));
    assert_eq!(parse(b"copy \"a\" b\""), Err(ParseError::Inside));
    // A quote that is not closed, and one with more of a word after it, in
    // every command that takes a name.
    for line in [
        "show \"a b", "show \"a b\"c", "show \"a\"b", "files \"a b", "remove \"a b", "folder \"a b\"/",
        "rename \"a b\"c d", "rename x \"a b", "rename x \"a b\"/", "copy \"a b\"c d", "copy x \"a b", "write \"a b\"c d",
        "write \"a b", "fetch http://h/x \"a b", "fetch http://h/x \"a b\"c",
    ] {
        assert_eq!(parse(line.as_bytes()), Err(ParseError::Quote), "{line}");
    }
    let write = |path, text| Ok(Command::File(FileCommand::Write(at(path), text)));
    assert_eq!(parse(b"write \"a b\" c  d"), write("a b", "c  d"));
    assert_eq!(parse(b"write \"my dir/a\"  c"), write("my dir/a", " c"));
    assert_eq!(parse(b"write \"a\" c"), write("\"a\"", "c"));
    assert_eq!(parse(b"write \"a b\""), Err(ParseError::Missing));
    assert_eq!(parse(b"write \"a b\" "), Err(ParseError::Missing));
    // The URL of `fetch` ends at its first blank.
    assert_eq!(parse(b"fetch \"a c"), Ok(Command::Net(NetCommand::Fetch("\"a", at("c")))));
    assert_eq!(parse(b"fetch \"a b\""), Err(ParseError::Inside));
}

/// Every line of a few characters that named files before quotes did means
/// what it meant.
#[test]
fn quotes_change_no_line_that_meant_something() {
    fn words(line: &str) -> Vec<&str> {
        line.split([' ', '\t']).filter(|w| !w.is_empty()).collect()
    }
    let named = |path: &'static str| path.trim_matches('/');
    let mut rests = vec![String::new()];
    for length in 1..=7 {
        for n in 0..5_usize.pow(length) {
            rests.push((0..length).map(|at| ['a', ' ', '"', '/', '\t'][n / 5_usize.pow(at) % 5]).collect());
        }
    }
    let mut meant = 0;
    for rest in rests {
        for command in ["files", "show", "remove", "fetch u"] {
            let line: &'static str = Box::leak(format!("{command} {rest}").into_boxed_str());
            let words = words(line);
            // A quote that is not closed by the next one, at a word's end, is
            // refused now.
            let path = words.get(if command == "fetch u" { 2 } else { 1 });
            if path.is_some_and(|w| w.strip_prefix('"').is_some_and(|rest| rest.find('"') != Some(rest.len().wrapping_sub(1)))) {
                continue;
            }
            // So is a `"` inside a path, except of what is taken away.
            if command != "remove" && path.is_some_and(|w| !w.starts_with('"') && w.contains('"')) {
                assert_eq!(parse(line.as_bytes()), Err(ParseError::Inside), "{line:?}");
                continue;
            }
            let before = match words.as_slice() {
                ["files"] => Command::File(FileCommand::List(at(""))),
                ["files", path] => Command::File(FileCommand::List(at(named(path)))),
                // And so is one at the end of a file that is to be read.
                ["show", path] if !named(path).is_empty() && !path.ends_with('/') => Command::File(FileCommand::Show(at(named(path)))),
                ["remove", path] if !named(path).is_empty() => Command::File(FileCommand::Remove(at(named(path)), path.ends_with('/'))),
                // A `/` at the end of what `fetch` makes is refused now.
                ["fetch", url, path] if !named(path).is_empty() && !path.ends_with('/') => Command::Net(NetCommand::Fetch(url, at(named(path)))),
                _ => continue,
            };
            assert_eq!(parse(line.as_bytes()), Ok(before), "{line:?}");
            meant += 1;
        }
    }
    assert!(meant > 1000);
}

#[test]
fn a_reopened_pool_is_blamed_only_where_it_was_seen_and_promises_no_retry() {
    for why in [Unmade::Failed, Unmade::Aborted] {
        let said = unmade(why, true);
        assert!(said.contains("opened again") && said.ends_with("nothing was changed"), "{said}");
        assert!(!said.contains("try again") && !said.contains("restarted"), "{said}");
    }
    // Without it, an abort is the transaction's age and a failure is only that.
    assert_eq!(unmade(Unmade::Aborted, false), "it took too long; nothing was changed");
    assert_eq!(unmade(Unmade::Failed, false), "the file system failed");
}

#[test]
fn a_listed_name_of_a_stick_is_ascii_and_can_be_told_apart() {
    let said = |short: &[u8], long, folder, unsure, asks, before| {
        let mut out = String::new();
        print_listed(&mut out, short, long, folder, 7, unsure, asks, before).unwrap();
        out
    };
    let line = |short: &[u8], long, folder, unsure| said(short, long, folder, unsure, Short::Asks, 0);
    assert_eq!(line(b"HELLO.TXT", None, false, false), "  HELLO.TXT  7 bytes\n");
    assert_eq!(line(b"DOCS", None, true, false), "  DOCS/\n");
    assert_eq!(line(b"MEETIN~1.TXT", Some("Meeting notes.txt"), false, false), "  Meeting notes.txt  7 bytes\n");
    assert_eq!(line(b"MEETIN~1.TXT", Some("Meeting notes.txt"), false, true), "  Meeting notes.txt [MEETIN~1.TXT]  7 bytes\n");
    assert_eq!(line(b"CAF~1.TXT", Some("caf\u{e9}.txt"), false, false), "  caf\\u{e9}.txt [CAF~1.TXT]  7 bytes\n");
    assert_eq!(line(b"LONG~1", Some(" two  spaces"), true, false), "  \" two  spaces\"/\n");
    assert_eq!(line(b"x [B~1]", Some("x [B~1]"), true, false), "  \"x [B~1]\"/\n");
    // A short name is quoted as a long one is.
    assert_eq!(line(b"A  B.TXT", None, false, true), "  \"A  B.TXT\" [\"A  B.TXT\"]  7 bytes\n");

    // A short name that does not ask for this one is not offered.
    let taken = said(b"MEETIN~2.TXT", Some("Meeting notes 2.txt"), false, true, Short::Taken, 0);
    assert_eq!(taken, "  Meeting notes 2.txt [the short name is an earlier one's]  7 bytes\n");
    assert_eq!(said(b"A.TXT", None, false, true, Short::Taken, 0), "  A.TXT [the short name is an earlier one's]  7 bytes\n");
    let untypable = said(b"CAF\xE9~1", Some("caf\u{e9}"), true, false, Short::Untypable, 0);
    assert_eq!(untypable, "  caf\\u{e9}/\n");
    let untypable = said(b"CAF\xE9~1", Some("cafe"), true, true, Short::Untypable, 0);
    assert_eq!(untypable, "  cafe/ [the short name cannot be typed]\n");

    // No command line holds `copy <on stick> <file>` with the name, and the
    // short name cannot be typed either. `copy `, 41 `é` and ` x` are 253
    // bytes; a folder's path and its `/`, or the quotes of a blank, come on top.
    let note = " [the short name cannot be typed]";
    for (count, blank, before, said) in
        [(41, "", 0, false), (42, "", 0, true), (41, "", 2, false), (41, "", 3, true), (41, " ", 0, false), (41, " ", 1, true)]
    {
        let long = "\u{e9}".repeat(count) + blank;
        let mut got = String::new();
        print_listed(&mut got, b"\xE9~1", Some(&long), false, 7, false, Short::Untypable, before).unwrap();
        assert_eq!(got.contains(note), said, "{count} {blank:?} after {before}");
    }

    // Too long for a line, by itself or after its folder's path.
    let long = "n".repeat(200);
    assert_eq!(line(b"NNNNNN~1", Some(&long), true, false), format!("  {long}/ [NNNNNN~1]\n"));
    let long = "n".repeat(100);
    assert_eq!(said(b"NNNNNN~1", Some(&long), true, false, Short::Asks, 28), format!("  {long}/\n"));
    assert_eq!(said(b"NNNNNN~1", Some(&long), true, false, Short::Asks, 29), format!("  {long}/ [NNNNNN~1]\n"));

    // A wrong reader's: nothing of it reaches the terminal as it is.
    let hostile = line(b"\x1b[2J", Some("a\x1b[2J\nb\\u{e9}\u{202e}\"/"), false, false);
    assert_eq!(hostile, "  a\\u{1b}[2J\\u{a}b\\u{5c}u{e9}\\u{202e}\\u{22}\\u{2f} [\\x1b[2J]  7 bytes\n");
}

/// Three screenfuls of a log.
#[derive(Default)]
struct Logged {
    out: String,
    shown: u32,
}

impl Write for Logged {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.out.push_str(s);
        Ok(())
    }
}

impl System for Logged {
    fn program(&self, _: usize) -> Option<&str> {
        None
    }
    fn running(&mut self, _: &mut dyn FnMut(u32, &str)) {}
    fn run(&mut self, _: &str) -> Result<u32, RunError> {
        Err(RunError::NoSuchProgram)
    }
    fn end(&mut self, _: u32) -> Result<(), EndError> {
        Err(EndError::NoSuchProgram)
    }
    fn stats(&mut self) -> core::fmt::Result {
        Ok(())
    }
    fn has_log(&self) -> bool {
        true
    }
    fn log(&mut self, first: bool) -> Result<bool, Failure> {
        self.shown = if first { 1 } else { self.shown + 1 };
        let shown = self.shown;
        writeln!(self, "screen {shown}")?;
        Ok(self.shown < 3)
    }
}

#[test]
fn the_log_is_paged_and_can_be_left() {
    use console::shell::{MORE, PROMPT, Shell};
    let (mut shell, mut system) = (Shell::new(), Logged::default());
    let mut typed = |shell: &mut Shell, text: &[u8]| {
        system.out.clear();
        shell.input(text, &mut system).unwrap();
        system.out.clone()
    };
    assert_eq!(typed(&mut shell, b"log\n"), format!("screen 1\n{MORE}"));
    assert_eq!(typed(&mut shell, b"\n"), format!("screen 2\n{MORE}"));
    assert_eq!(typed(&mut shell, b"\n"), format!("screen 3\n{PROMPT}"));
    // Left early: what stopped it is not carried out, and the next line is.
    assert_eq!(typed(&mut shell, b"log\n"), format!("screen 1\n{MORE}"));
    assert_eq!(typed(&mut shell, b"q\n"), PROMPT);
    assert!(typed(&mut shell, b"help\n").contains("kernel's own messages"));
    assert_eq!(typed(&mut shell, b"log\n"), format!("screen 1\n{MORE}"));
    system.out.clear();
    shell.interrupted(&mut system).unwrap();
    assert_eq!(system.out, PROMPT);
    system.out.clear();
    shell.input(b"\n", &mut system).unwrap();
    assert_eq!(system.out, PROMPT);
}

#[test]
fn folder_and_rename() {
    let file = |line: &str| match parse(line.as_bytes()) {
        Ok(Command::File(command)) => Ok(format!("{command:?}")),
        Ok(other) => panic!("{other:?}"),
        Err(error) => Err(error),
    };
    let folder = |path| Ok(format!("{:?}", FileCommand::Folder(at(path))));
    let rename = |from, path, into| Ok(format!("{:?}", FileCommand::Rename(at(from), false, Destination { volume: None, path, into })));
    assert_eq!(file("folder a"), folder("a"));
    assert_eq!(file("folder //a/b//"), folder("a/b"));
    assert_eq!(file("folder \"my things/old\""), folder("my things/old"));
    // Dots and empty parts are the service's to refuse, and get there as typed.
    for path in [".", "..", "a/..", "a//b", "caf\u{e9}/\u{65e5}"] {
        assert_eq!(file(&format!("folder {path}")), folder(path));
    }
    for line in ["folder", "folder /", "folder //", "rename", "rename a", "rename / b", "rename \"a b\""] {
        assert_eq!(file(line), Err(ParseError::Missing), "{line}");
    }
    for line in ["folder a b", "rename a b c"] {
        assert_eq!(file(line), Err(ParseError::Extra), "{line}");
    }
    assert_eq!(file("rename /a/b c"), rename("a/b", "c", false));
    let folder_to = |from, path, into| Ok(format!("{:?}", FileCommand::Rename(at(from), true, Destination { volume: None, path, into })));
    assert_eq!(file("rename a/ /d//"), folder_to("a", "d", true));
    assert_eq!(file("rename a /"), rename("a", "", true));
    assert_eq!(file("rename a //"), rename("a", "", true));
    assert_eq!(file("rename \"a b\" \"c d/\""), rename("a b", "c d", true));
    assert_eq!(file("rename a d//e"), rename("a", "d//e", false));
    assert_eq!(file("rename a .."), rename("a", "..", false));
    assert_eq!(parse(b"folders a"), Err(ParseError::Unknown));
    assert_eq!(parse(b"renamed a b"), Err(ParseError::Unknown));

    // The longest names a line holds.
    let long = "n".repeat(console::shell::LINE - "folder ".len());
    assert_eq!(file(&format!("folder {long}")), folder(&long));
    assert_eq!(file(&format!("folder {long}n")), Err(ParseError::TooLong));
    let long = "\u{e9}".repeat((console::shell::LINE - "rename a /".len()) / 2);
    assert_eq!(file(&format!("rename a {long}/")), rename("a", &long, true));

    let place = |path, into, from| Destination { volume: None, path, into }.place(from);
    assert_eq!(place("d/e", false, "a/b"), ("d", "e"));
    assert_eq!(place("e", false, "a/b"), ("", "e"));
    assert_eq!(place("d/e", true, "a/b"), ("d/e", "b"));
    assert_eq!(place("", true, "a/b"), ("", "b"));
    assert_eq!(place("d", true, "b"), ("d", "b"));
    assert_eq!(split_path("a/b/c"), ("a/b", "c"));
    assert_eq!(split_path("c"), ("", "c"));
    assert_eq!(split_path("a//c"), ("a/", "c"));
}

#[test]
fn help_names_the_commands_on_folders() {
    let mut with = WithFiles::default();
    Shell::new().input(b"help\n", &mut with).unwrap();
    for line in ["folder <path>", "rename <old> <new>", "\"quotes\""] {
        assert!(with.0.text().contains(line), "{line}");
    }
}

#[test]
fn a_file_is_not_made_under_a_folders_name_or_a_reserved_one() {
    let refused = |line: &str| parse(line.as_bytes()).unwrap_err();
    for line in ["write x/ t", "write /x// t", "write \"a b/\" t"] {
        assert_eq!(refused(line), ParseError::Slash, "{line}");
    }
    for line in ["fetch http://h/a dir/", "fetch http://h/a \"a b/\""] {
        assert_eq!(refused(line), ParseError::Slash, "{line}");
    }
    for line in ["write .incoming-x t", "write /d/.incoming-x t", "write \".incoming-a b\" t"] {
        assert_eq!(refused(line), ParseError::Reserved, "{line}");
    }
    for line in ["fetch http://h/a .incoming-x", "fetch http://h/a d/.incoming-x"] {
        assert_eq!(refused(line), ParseError::Reserved, "{line}");
    }
    assert_eq!(refused("write / t"), ParseError::Missing);
    assert_eq!(refused("fetch http://h/a /"), ParseError::Missing);
    // Only the last name; and what is left over can be looked at and removed.
    assert_eq!(parse(b"write .incoming-d/x t"), Ok(Command::File(FileCommand::Write(at(".incoming-d/x"), "t"))));
    for (line, command) in [
        ("show d/.incoming-x", FileCommand::Show(at("d/.incoming-x"))),
        ("files .incoming-x", FileCommand::List(at(".incoming-x"))),
        ("remove .incoming-x", FileCommand::Remove(at(".incoming-x"), false)),
    ] {
        assert_eq!(parse(line.as_bytes()), Ok(Command::File(command)), "{line}");
    }
}

#[test]
fn a_folders_ending_slash_is_not_a_files() {
    let refused = |line: &str| parse(line.as_bytes()).unwrap_err();
    assert_eq!(refused("show x/"), ParseError::Slash);
    assert_eq!(refused("show \"a b/\""), ParseError::Slash);
    assert_eq!(refused("copy S.TXT/ y"), ParseError::Slash);
    assert_eq!(refused("copy \"MY DIR/S.TXT/\" y/"), ParseError::Slash);
    // `remove` and `rename` have to look: the path says what was typed.
    let remove = |path, folder| Ok(Command::File(FileCommand::Remove(at(path), folder)));
    assert_eq!(parse(b"remove x/"), remove("x", true));
    assert_eq!(parse(b"remove x"), remove("x", false));
    assert!(typeable("MY NOTES~1.txt."));
    for name in ["caf\u{e9}", "a\tb", "a\u{7f}"] {
        assert!(!typeable(name), "{name:?}");
    }
}

#[test]
fn run_of_a_file_takes_arguments_and_memory() {
    let launch = |program, arguments, mem| Ok(Command::Launch(Launch { program, arguments, mem, reads: [None; 4], writes: 0, space: None, libs: [None; 4], output: None, input: None, bare: false, window: false, term: false }));
    assert_eq!(parse(b"run /bin/x"), launch("/bin/x", "", None));
    assert_eq!(parse(b"run /bin/x a \"b c\"  d"), launch("/bin/x", "a \"b c\"  d", None));
    assert_eq!(parse(b"run --mem 8M /x"), launch("/x", "", Some(8 << 20)));
    assert_eq!(parse(b"run --mem 512K demo"), launch("demo", "", Some(512 << 10)));
    assert_eq!(parse(b"run --mem 65536 /x --mem 1"), launch("/x", "--mem 1", Some(65536)));
    assert_eq!(parse(b"run \"/a b/x\" y"), launch("/a b/x", "y", None));
    assert_eq!(parse(b"run demo x"), launch("demo", "x", None));
    assert_eq!(parse(b"run --mem"), Err(ParseError::Missing));
    assert_eq!(parse(b"run --mem 8M"), Err(ParseError::Missing));
    assert_eq!(parse(b"run --mem 1 /x"), Err(ParseError::Size));
    assert_eq!(parse(b"run --mem M /x"), Err(ParseError::Size));
    assert_eq!(parse(b"run --mem G /x"), Err(ParseError::Size));
    assert_eq!(parse(b"run --mem +8M /x"), Err(ParseError::Size));
    // What this machine has is the start's to say, not the words'.
    assert_eq!(parse(b"run --mem 57M /x"), launch("/x", "", Some(57 << 20)));
    assert_eq!(parse(b"run --mem 2000M /x"), launch("/x", "", Some(2000 << 20)));
    assert_eq!(parse(b"run --mem 1G /x"), launch("/x", "", Some(1 << 30)));
    assert_eq!(parse(b"run --mem 3g /x"), launch("/x", "", Some(3 << 30)));
    assert_eq!(parse(b"run --mem 1024G /x"), launch("/x", "", Some(1 << 40)));
    assert_eq!(parse(b"run --mem 1025G /x"), Err(ParseError::Size));
    assert_eq!(parse(b"run --mem 18446744073709551615G /x"), Err(ParseError::Size));
    assert_eq!(parse(b"run --mem 8M --mem 8M /x"), Err(ParseError::Option));
    assert_eq!(parse(b"run --wrote /x"), Err(ParseError::Option));
    assert_eq!(parse(b"run --write /x"), Err(ParseError::Missing));
    assert_eq!(parse(b"run --read /x"), Err(ParseError::Missing));
    let read = |program, reads| Ok(Command::Launch(Launch { program, arguments: "", mem: None, reads, writes: 0, space: None, libs: [None; 4], output: None, input: None, bare: false, window: false, term: false }));
    assert_eq!(parse(b"run --read \"a b\" /x"), read("/x", [Some("a b"), None, None, None]));
    assert_eq!(parse(b"run --read /1 --read 2 demo"), read("demo", [Some("/1"), Some("2"), None, None]));
    assert_eq!(parse(b"run --read /words/ /x"), Err(ParseError::Read));
    assert_eq!(parse(b"run --read .. /x"), Err(ParseError::Read));
    assert_eq!(parse(format!("run --read {} /x", "/a".repeat(33)).as_bytes()), Err(ParseError::Read));
    assert!(parse(format!("run --read {} /x", "/a".repeat(32)).as_bytes()).is_ok());
    assert_eq!(parse(b"run --read 1 --read 2 --read 3 --read 4 --read 5 /x"), Err(ParseError::Option));
    assert_eq!(parse(b"run /x \"a b"), Err(ParseError::Quote));
    // `--lib`, as often as `--read` and as strict.
    let lib = |program, libs| {
        Ok(Command::Launch(Launch { program, arguments: "", mem: None, reads: [None; 4], writes: 0, space: None, libs, output: None, input: None, bare: false, window: false, term: false }))
    };
    assert_eq!(parse(b"run --lib /lib/v.so /x"), lib("/x", [Some("/lib/v.so"), None, None, None]));
    assert_eq!(parse(b"run --lib 1 --lib 2 demo"), lib("demo", [Some("1"), Some("2"), None, None]));
    assert_eq!(parse(b"run --lib /v/ /x"), Err(ParseError::Lib));
    assert_eq!(parse(b"run --lib stick:v.so /x"), lib("/x", [Some("stick:v.so"), None, None, None]));
    assert_eq!(parse(b"run --lib stick:.. /x"), Err(ParseError::Lib));
    assert_eq!(parse(b"run --lib /x"), Err(ParseError::Missing));
    assert_eq!(parse(b"run --lib 1 --lib 2 --lib 3 --lib 4 --lib 5 /x"), Err(ParseError::Option));
    assert_eq!(console::shell::words("a \"b c\"  d").collect::<Vec<_>>(), ["a", "b c", "d"]);
}

#[test]
fn run_output_names_a_file_of_the_pool() {
    let launch = |program, output| {
        Ok(Command::Launch(Launch { program, arguments: "", mem: None, reads: [None; 4], writes: 0, space: None, libs: [None; 4], output, input: None, bare: false, window: false, term: false }))
    };
    assert_eq!(parse(b"run --output /out.bin /x"), launch("/x", Some("/out.bin")));
    assert_eq!(parse(b"run --output out.bin /x"), launch("/x", Some("out.bin")));
    // Once, with a path, for a program that is a file, into the pool, to a name that may be made.
    assert_eq!(parse(b"run --output /a --output /b /x"), Err(ParseError::Option));
    assert_eq!(parse(b"run --output /x"), Err(ParseError::Missing));
    assert_eq!(parse(b"run --output --mem /x"), Err(ParseError::Dashes));
    assert_eq!(parse(b"run --output /a/ /x"), Err(ParseError::Slash));
    assert_eq!(parse(b"run --output stick:a /x"), Err(ParseError::Output));
    assert_eq!(parse(b"run --output /a demo"), Err(ParseError::Output));
    assert_eq!(parse(b"run --policy /p.toml --output /a /x"), Err(ParseError::Policy));
    assert_eq!(parse(b"run --policy /p.toml --input /a /x"), Err(ParseError::Policy));
    let both = Ok(Command::Launch(Launch {
        program: "/x",
        arguments: "",
        mem: None,
        reads: [None; 4],
        writes: 0,
        space: None,
        libs: [None; 4],
        output: Some("/b"),
        input: Some("/a"),
        bare: false,
        window: false,
        term: false,
    }));
    assert!(matches!(parse(b"run --term demo"), Ok(Command::Launch(Launch { term: true, program: "demo", .. }))));
    assert_eq!(parse(b"run --term --window /x"), Err(ParseError::Option));
    assert_eq!(parse(b"run --term --policy /p.toml /x"), Err(ParseError::Policy));
    assert!(matches!(parse(b"run --window panes"), Ok(Command::Launch(Launch { window: true, program: "panes", .. }))));
    assert!(matches!(parse(b"run --mem 4M --window /x a"), Ok(Command::Launch(Launch { window: true, arguments: "a", .. }))));
    assert_eq!(parse(b"run --window --window /x"), Err(ParseError::Option));
    assert_eq!(parse(b"run --window --policy /p.toml /x"), Err(ParseError::Policy));
    assert_eq!(parse(b"run --input /a --output /b /x"), both);
    assert_eq!(parse(b"run --input /a --input /b /x"), Err(ParseError::Option));
    assert_eq!(parse(b"run --input stick:a /x"), Err(ParseError::Output));
    assert_eq!(parse(b"run --input /a demo"), Err(ParseError::Output));
}

#[test]
fn policy_commands_and_bare() {
    use console::policy::Asked;
    use console::shell::RememberedCommand;
    let launch = |bare| Ok(Command::Launch(Launch { program: "/x", arguments: "a b", mem: None, reads: [None; 4], writes: 0, space: None, libs: [None; 4], output: None, input: None, bare, window: false, term: false }));
    assert_eq!(parse(b"run /x a b"), launch(false));
    assert_eq!(parse(b"run --bare /x a b"), launch(true));
    assert_eq!(parse(b"run --bare --bare /x"), Err(ParseError::Option));
    assert_eq!(parse(b"run --bare demo"), Err(ParseError::Bare));
    assert_eq!(parse(b"run --bare --policy /p.toml /x"), Err(ParseError::Policy));
    assert_eq!(parse(b"policy"), Ok(Command::Remembered(RememberedCommand::List)));
    assert_eq!(parse(b"policy list"), Ok(Command::Remembered(RememberedCommand::List)));
    assert_eq!(parse(b"policy list x"), Err(ParseError::Extra));
    assert_eq!(parse(b"policy remove /x"), Ok(Command::Remembered(RememberedCommand::Remove("/x"))));
    assert_eq!(parse(b"policy remove all"), Ok(Command::Remembered(RememberedCommand::Remove("all"))));
    assert_eq!(parse(b"policy remove x"), Err(ParseError::Remember));
    assert_eq!(parse(b"policy remove"), Err(ParseError::Missing));
    assert_eq!(parse(b"policy frob"), Err(ParseError::Remember));
    let allow = |vars| Ok(Command::Policy(Asked { policy: "/p.toml", vars, program: "/x", arguments: "", look: false, allow: true }));
    assert_eq!(parse(b"policy allow /p.toml /x"), allow([None; 4]));
    assert_eq!(parse(b"policy allow --var a=b /p.toml /x"), allow([Some(("a", "b")), None, None, None]));
    assert_eq!(parse(b"policy allow --var a=b --var a=c /p.toml /x"), Err(ParseError::Var));
    assert_eq!(parse(b"policy allow /p.toml demo"), Err(ParseError::Policy));
    assert_eq!(parse(b"policy allow /p.toml /x more"), Err(ParseError::Extra));
    assert_eq!(parse(b"policy allow /p.toml"), Err(ParseError::Missing));
}

#[test]
fn run_hands_over_what_may_be_written() {
    use console::shell::write_refusal;
    let launch = |reads, writes, space| {
        Ok(Command::Launch(Launch { program: "/x", arguments: "", mem: None, reads, writes, space, libs: [None; 4], output: None, input: None, bare: false, window: false, term: false }))
    };
    let all = [Some("/a"), Some("/b"), Some("c"), Some("d")];
    assert_eq!(parse(b"run --read /a --write /b --read c --write d /x"), launch(all, 0b1010, None));
    let one = [Some("/a"), None, None, None];
    assert_eq!(parse(b"run --write /a --space 1M /x"), launch(one, 1, Some(1)));
    assert_eq!(parse(b"run --space 4G --write /a /x"), launch(one, 1, Some(4096)));
    for refused in ["--space 0M", "--space 5G", "--space 4097M", "--space 64", "--space 1K", "--space M", "--space +1M"] {
        assert_eq!(parse(format!("run --write /a {refused} /x").as_bytes()), Err(ParseError::Space), "{refused}");
    }
    assert_eq!(parse(b"run --read /a --space 8M /x"), Err(ParseError::Space));
    assert_eq!(parse(b"run --write /a --space 8M --space 8M /x"), Err(ParseError::Option));
    // Read and written are four together.
    assert_eq!(parse(b"run --read 1 --read 2 --write 3 --write 4 --write 5 /x"), Err(ParseError::Option));
    assert_eq!(parse(b"run --write /a/ /x"), Err(ParseError::Read));
    assert_eq!(parse(b"run --write vol/x /x"), Err(ParseError::Vol));
    // A path that was left out: the next word is an option, not a path.
    for line in ["run --write --space 1M /x", "run --read --write /a /x", "run --lib --mem 8M /x", "run --write vol:--x /x"] {
        let expected = if line.contains("vol:") { Ok(()) } else { Err(ParseError::Dashes) };
        assert_eq!(parse(line.as_bytes()).map(drop), expected, "{line}");
    }
    assert_eq!(parse(b"run --write ./--x /x").map(drop), Ok(()));
    // Both answers to whether the laptop's writing build takes it.
    assert!(write_refusal(true, false).is_some());
    assert_eq!(write_refusal(true, true), None);
    assert_eq!(write_refusal(false, false), None);
    assert_eq!(write_refusal(false, true), None);
}

/// `docs/design-volumes.md` 6, rule by rule.
#[test]
fn what_stands_before_a_colon_in_a_paths_first_part_is_a_volume() {
    let path = |word, volume, path| assert_eq!(At::typed(word), At { volume, path }, "{word}");
    path("a/b", None, "a/b");
    path("photos:", Some("photos"), "");
    path("photos:a/b/", Some("photos"), "a/b");
    path("photos:/a", Some("photos"), "a");
    path("NACRE-4F2A:a:b", Some("NACRE-4F2A"), "a:b");
    path(":a", Some(""), "a");
    // A colon further on is the file's, and so is one after a `/` in front.
    path("a/b:c", None, "a/b:c");
    path("/a:b", None, "a:b");

    let file = |line: &'static str| match parse(line.as_bytes()) {
        Ok(Command::File(command)) => command,
        other => panic!("{line}: {other:?}"),
    };
    assert_eq!(file("files v:"), FileCommand::List(at("v:")));
    assert_eq!(file("show \"v:MY NOTES.TXT\""), FileCommand::Show(At { volume: Some("v"), path: "MY NOTES.TXT" }));
    assert_eq!(file("write a:b text"), FileCommand::Write(At { volume: Some("a"), path: "b" }, "text"));
    // A volume alone is not a file, and not something to remove or to make.
    for line in ["show v:", "remove v:", "remove v:/", "folder v:", "write v: x", "fetch u v:", "copy v: x", "rename v: x"] {
        assert_eq!(parse(line.as_bytes()), Err(ParseError::Missing), "{line}");
    }
    // As a destination it is the volume's top folder, to keep the name.
    let to = |line: &'static str| match parse(line.as_bytes()) {
        Ok(Command::Copy(_, to)) => to,
        other => panic!("{line}: {other:?}"),
    };
    assert_eq!(to("copy v:a w:"), Destination { volume: Some("w"), path: "", into: true });
    assert_eq!(to("copy v:a w:d/"), Destination { volume: Some("w"), path: "d", into: true });
    assert_eq!(to("copy v:a w:b"), Destination { volume: Some("w"), path: "b", into: false });
    assert_eq!(parse(b"write v:.incoming-x t"), Err(ParseError::Reserved));
    // The address of `fetch` is no path.
    assert_eq!(parse(b"fetch http://a:80/b v:c"), Ok(Command::Net(NetCommand::Fetch("http://a:80/b", at("v:c")))));
}

#[test]
fn stick_is_refused_and_reaches_nothing() {
    let mut with = WithFiles::default();
    Shell::new().input(b"stick\nstick \"a b\"c\n", &mut with).unwrap();
    assert_eq!(with.0.text(), "type volumes, then files NAME:\n> type volumes, then files NAME:\n> ");
}

#[test]
fn the_alias_commands_and_the_shells_own_folder() {
    let alias = |line: &'static str| match parse(line.as_bytes()) {
        Ok(Command::Alias(command)) => Ok(command),
        Ok(other) => panic!("{other:?}"),
        Err(error) => Err(error),
    };
    assert_eq!(alias("alias"), Ok(AliasCommand::List));
    assert_eq!(alias("alias photos NACRE-4F2A"), Ok(AliasCommand::Make("photos", "NACRE-4F2A")));
    assert_eq!(alias("unalias photos"), Ok(AliasCommand::Drop("photos")));
    assert_eq!(alias("unalias all"), Ok(AliasCommand::DropAll));
    for line in ["alias photos", "unalias"] {
        assert_eq!(alias(line), Err(ParseError::Missing), "{line}");
    }
    for line in ["alias a b c", "unalias a b"] {
        assert_eq!(alias(line), Err(ParseError::Extra), "{line}");
    }
    for line in [
        "write .nacre/aliases x", "write .nacre x", "write /.nacre//aliases x", "write v:.nacre/aliases x", "remove .nacre/aliases",
        "remove .nacre/", "folder .nacre", "folder .nacre/d", "rename .nacre/aliases a", "rename a .nacre",
        "rename a .nacre/", "rename a .nacre/aliases", "copy v:a .nacre/aliases", "copy v:a .nacre/", "copy v:a .nacre",
        "fetch http://a/b .nacre/aliases",
    ] {
        assert_eq!(parse(line.as_bytes()), Err(ParseError::Shells), "{line}");
    }
    // A file of the folder's name can be renamed out of its way.
    assert!(parse(b"rename .nacre old").is_ok());
    // Read, and elsewhere than the top folder, it is like any other.
    for line in ["show .nacre/aliases", "files .nacre", "write d/.nacre x", "write .nacrex y", "copy v:.nacre/a b", "rename a d/"] {
        assert!(parse(line.as_bytes()).is_ok(), "{line}");
    }
    assert!(console::shell::in_shells("", ".nacre") && !console::shell::in_shells("d", ".nacre"));
}

/// A system whose default volume is another than the usual one.
struct Chosen(Fake);

impl Write for Chosen {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.0.write_str(s)
    }
}

impl System for Chosen {
    fn program(&self, _: usize) -> Option<&str> {
        None
    }
    fn running(&mut self, _: &mut dyn FnMut(u32, &str)) {}
    fn run(&mut self, _: &str) -> Result<u32, RunError> {
        Err(RunError::NoSuchProgram)
    }
    fn announce(&mut self, _: u32) -> core::fmt::Result {
        Ok(())
    }
    fn foreground(&mut self, _: u32) -> core::fmt::Result {
        Ok(())
    }
    fn end(&mut self, _: u32) -> Result<(), EndError> {
        Ok(())
    }
    fn stats(&mut self) -> core::fmt::Result {
        Ok(())
    }
    fn chosen(&self) -> Option<&str> {
        Some("photos")
    }
}

#[test]
fn the_default_volume_is_chosen_by_name_and_shown_by_the_prompt() {
    assert_eq!(parse(b"default"), Ok(Command::Default(None)));
    assert_eq!(parse(b"default photos"), Ok(Command::Default(Some("photos"))));
    assert_eq!(parse(b"default NACRE-4F2A:"), Ok(Command::Default(Some("NACRE-4F2A"))));
    assert_eq!(parse(b"default a b"), Err(ParseError::Extra));
    let mut chosen = Chosen(Fake::default());
    Shell::new().start(&mut chosen).unwrap();
    assert_eq!(chosen.0.text(), "\x1b[1;32mphotos> ");
}

#[test]
fn run_takes_a_path_with_a_volumes_name() {
    for program in ["photos:tool", "NACRE-4F2A:bin/tool", "/bin/tool", "/a:b"] {
        let line = format!("run {program}");
        match parse(line.as_bytes()) {
            Ok(Command::Launch(launch)) => assert!(launch.is_file(), "{program}"),
            other => panic!("{program}: {other:?}"),
        }
    }
    assert_eq!(parse(b"run hello"), Ok(Command::Run("hello")));
}

#[test]
fn what_read_hands_over_may_name_a_volume() {
    let read = |line: &'static str| match parse(line.as_bytes()) {
        Ok(Command::Launch(launch)) => Ok(launch.reads[0]),
        Ok(other) => panic!("{other:?}"),
        Err(error) => Err(error),
    };
    assert_eq!(read("run --read v:a /p"), Ok(Some("v:a")));
    for line in ["run --read v: /p", "run --read v:a/ /p", "run --read v:.. /p"] {
        assert_eq!(read(line), Err(ParseError::Read), "{line}");
    }
}

#[test]
fn only_a_volumes_file_is_handed_over_under_vol() {
    let line = |line: &'static str| parse(line.as_bytes()).err();
    for refused in ["run --read /vol/photos/x /p", "run --read vol/x /p", "run --read a/../vol/x /p", "run --read ./vol//x /p"] {
        assert_eq!(line(refused), Some(ParseError::Vol), "{refused}");
    }
    for taken in ["run --read /vol /p", "run --read /a/vol/x /p", "run --read VOL/x /p", "run --read v:vol/x /p"] {
        assert_eq!(line(taken), None, "{taken}");
    }
}

#[test]
fn a_quote_inside_a_path_is_refused() {
    for refused in [
        "write VOLUME-7C1E:\"my notes\" hello", "show a\"b", "files v:\"a b\"", "copy a v:\"b c\"",
        "run --read v:\"a b\" /p",
    ] {
        assert_eq!(parse(refused.as_bytes()).err(), Some(ParseError::Inside), "{refused}");
    }
    // What is taken away may have one; a second word then ends the line.
    assert!(parse(b"remove a\"b").is_ok() && parse(b"rename a\"b c").is_ok());
    assert_eq!(parse(b"remove v:\"a b\"").err(), Some(ParseError::Extra));
    // Before the whole path, and in what is written.
    for taken in ["write \"v:my notes\" hello", "write a say \"this\"", "run /p --say=\"a b\""] {
        assert!(parse(taken.as_bytes()).is_ok(), "{taken}");
    }
}

#[test]
fn the_library_commands() {
    use console::shell::{Command, LibraryCommand, ParseError, parse};
    let library = |line: &'static str| match parse(line.as_bytes()) {
        Ok(Command::Library(command)) => Ok(command),
        Ok(other) => panic!("{line}: {other:?}"),
        Err(error) => Err(error),
    };
    assert_eq!(library("library"), Ok(LibraryCommand::List));
    assert_eq!(library("library list"), Ok(LibraryCommand::List));
    assert_eq!(library("library needs /bin/png"), Ok(LibraryCommand::Needs("/bin/png")));
    assert_eq!(library("library add photos:libz.so.1"), Ok(LibraryCommand::Add("photos:libz.so.1")));
    assert_eq!(library("library allow libz.so.1 /bin/png"), Ok(LibraryCommand::Allow("libz.so.1", "/bin/png")));
    assert_eq!(library("library allow libz.so.1 \"my prog\""), Ok(LibraryCommand::Allow("libz.so.1", "my prog")));
    assert_eq!(library("library deny libz.so.1 any"), Ok(LibraryCommand::Deny("libz.so.1", "any")));
    assert_eq!(library("library remove all"), Ok(LibraryCommand::Remove("all")));
    for line in ["library add", "library allow x", "library deny x", "library remove", "library needs"] {
        assert_eq!(library(line), Err(ParseError::Missing), "{line}");
    }
    assert_eq!(library("library forget x"), Err(ParseError::Unknown));
    assert_eq!(library("library add a b"), Err(ParseError::Extra));
    assert_eq!(library("library add lib/"), Err(ParseError::Slash));
    // The list is the shell's own: no other command writes it, whatever the
    // volume is called.
    for line in ["write .nacre/libraries x", "write pool:.nacre/libraries x", "remove .nacre/libraries", "copy x .nacre/libraries", "rename x .nacre/libraries", "folder .nacre/x", "fetch https://x/ .nacre/libraries", "restore .nacre/libraries", "restore pool:.nacre/libraries 2", "keep .nacre/libraries", "keep off .nacre/libraries"] {
        assert_eq!(parse(line.as_bytes()), Err(ParseError::Shells), "{line}");
    }
}

#[test]
fn keep_and_keep_off() {
    fn file(line: &str) -> Result<FileCommand<'_>, ParseError> {
        match parse(line.as_bytes()) {
            Ok(Command::File(command)) => Ok(command),
            Ok(other) => panic!("{other:?}"),
            Err(error) => Err(error),
        }
    }
    assert!(matches!(file("keep a/b"), Ok(FileCommand::Keep(at, true)) if at.path == "a/b"));
    assert!(matches!(file("keep off a/b"), Ok(FileCommand::Keep(at, false)) if at.path == "a/b"));
    assert!(matches!(file("keep off"), Ok(FileCommand::Keep(at, true)) if at.path == "off"));
    assert!(parse(b"keep").is_err());
    assert!(parse(b"keep a b").is_err());
    assert!(parse(b"keep off a b").is_err());
    assert!(parse(b"keep .nacre/aliases").is_err());
}

/// What a program may store against what is free: twice the limit must fit, as
/// a space grows to that with removals.
#[test]
fn a_program_s_space_fits_twice_over() {
    use console::shell::{Space, space_for};
    let blocks = |mib: u64| mib * 256;
    assert_eq!(space_for(None, blocks(1000)), Space::Give(64));
    assert_eq!(space_for(None, blocks(128)), Space::Give(64));
    assert_eq!(space_for(None, blocks(127)), Space::Lowered(63));
    assert_eq!(space_for(None, blocks(2)), Space::Lowered(1));
    assert_eq!(space_for(None, blocks(1)), Space::Refused(0));
    assert_eq!(space_for(Some(64), blocks(32)), Space::Refused(16));
    assert_eq!(space_for(Some(16), blocks(32)), Space::Give(16));
    assert_eq!(space_for(Some(4096), blocks(1 << 20)), Space::Give(4096));
    assert_eq!(space_for(Some(1), 0), Space::Refused(0));
}

#[test]
fn translation_commands() {
    use console::shell::TranslationCommand;
    let list = Ok(Command::Translation(TranslationCommand::List));
    assert_eq!(parse(b"translation"), list);
    assert_eq!(parse(b"translation list"), list);
    assert_eq!(parse(b"translation list x"), Err(ParseError::Extra));
    let remove = |which| Ok(Command::Translation(TranslationCommand::Remove(which)));
    assert_eq!(parse(b"translation remove all"), remove("all"));
    assert_eq!(parse(b"translation remove 0123abcd"), remove("0123abcd"));
    assert_eq!(parse(b"translation remove 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"), remove("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"));
    assert_eq!(parse(b"translation remove"), Err(ParseError::Missing));
    assert_eq!(parse(b"translation remove all all"), Err(ParseError::Extra));
    // Fewer than 8 digits, capitals, other letters, too many, and a path are no name of an entry.
    for bad in ["0123abc", "0123ABCD", "0123abcg", "/bin/x.wasm", "stal", "*"] {
        assert_eq!(parse(format!("translation remove {bad}").as_bytes()), Err(ParseError::Translation), "{bad}");
    }
    assert_eq!(parse(format!("translation remove {}", "a".repeat(65)).as_bytes()), Err(ParseError::Translation));
    assert_eq!(parse(b"translation frob"), Err(ParseError::Translation));
    assert_eq!(parse(b"translation remove stale"), remove("stale"));
    let setup = Ok(Command::Translation(TranslationCommand::Setup));
    assert_eq!(parse(b"wasm setup"), setup);
    assert_eq!(parse(b"wasm setup now"), Err(ParseError::Extra));
    assert_eq!(parse(b"wasm"), Err(ParseError::Missing));
    assert_eq!(parse(b"wasm frob"), Err(ParseError::Wasm));
}

#[test]
fn memory_counts_as_asked_for_when_a_person_asked_or_confirmed_it() {
    use console::shell::counts_as_asked as counts;
    // (component, memory named, by a policy, confirmed)
    assert!(counts(false, true, false, false), "--mem on the line");
    assert!(counts(false, true, true, true), "a permission file's memory, confirmed");
    assert!(counts(true, true, true, true));
    assert!(!counts(false, true, true, false), "a file's memory that nobody confirmed does not claim what is kept");
    assert!(!counts(true, true, true, false));
    assert!(counts(true, false, false, false), "a component with no memory has its 8 MiB counted");
    assert!(counts(true, false, true, true));
    assert!(!counts(false, false, false, false), "a program with no memory named is not asked for");
    assert!(!counts(false, false, true, true));
}

#[test]
fn the_generator_is_for_programs_a_person_runs_and_not_the_translator() {
    use console::shell::is_given_the_generator as given;
    assert!(given(true, true, true));
    // The shell has none, or the program has no block to name the slot, or it is a helper without the console (the translator).
    assert!(!given(false, true, true));
    assert!(!given(true, false, true));
    assert!(!given(true, true, false));
}

#[test]
fn the_memory_for_programs_grows_with_what_is_free() {
    use console::shell::{POOL_LEAVES, pool_pages};
    const LEAST: usize = 4096;
    let mib = |mib: usize| mib << 8;
    let pool = |free| pool_pages(mib(free), LEAST) >> 8;
    // Under 512 MiB free nothing changes.
    assert_eq!(pool_pages(0, LEAST), LEAST);
    assert_eq!(pool_pages(mib(512) - 1, LEAST), LEAST);
    // At 512 MiB the 64 MiB of before, then all that is beside 448 MiB, and half from 896 MiB up.
    assert_eq!(pool(512), 64);
    assert_eq!(pool(600), 152);
    assert_eq!(pool(896), 448);
    assert_eq!(pool(940), 470);
    for (gib, want) in [(1, 512), (2, 1024), (4, 2048), (8, 4096), (16, 8192), (64, 32768)] {
        assert_eq!(pool(gib * 1024), want, "{gib} GiB");
    }
    // A multiple of 2 MiB, never under 64 MiB nor over half, and always enough left.
    for free in (mib(512)..mib(5000)).step_by(997) {
        let got = pool_pages(free, LEAST);
        assert!(got % 512 == 0 && got >= mib(64) && got <= free / 2 && free - got >= POOL_LEAVES, "{free}");
    }
}

#[test]
fn a_join_has_a_name_and_a_number() {
    let join = |line: &str| match parse(line.as_bytes()) {
        Ok(Command::Join(name, number)) => Ok((name.to_string(), number)),
        Ok(other) => panic!("{other:?}"),
        Err(error) => Err(error),
    };
    for line in ["join NACRE-4F2A 4", "join NACRE-4F2A: 4"] {
        assert_eq!(join(line), Ok(("NACRE-4F2A".into(), 4)));
    }
    for (line, error) in [
        ("join", ParseError::Missing),
        ("join 4", ParseError::Missing),
        ("join NACRE-4F2A x", ParseError::Number),
        ("join NACRE-4F2A +4", ParseError::Number),
        ("join NACRE-4F2A 4 5", ParseError::Extra),
    ] {
        assert_eq!(join(line), Err(error), "{line}");
    }
}

#[test]
fn a_separation_has_a_name_and_a_number_or_stop() {
    let separate = |line: &str| match parse(line.as_bytes()) {
        Ok(Command::Separate(name, what)) => Ok((name.to_string(), what)),
        Ok(other) => panic!("{other:?}"),
        Err(error) => Err(error),
    };
    for (rest, what) in [("5", Separate::Part(5)), ("5 give-up", Separate::GiveUp(5)), ("stop", Separate::Stop)] {
        assert_eq!(separate(&format!("separate NACRE-4F2A: {rest}")), Ok(("NACRE-4F2A".into(), what)));
    }
    for (line, error) in [
        ("separate NACRE-4F2A", ParseError::Missing),
        ("separate NACRE-4F2A -5", ParseError::Number),
        ("separate NACRE-4F2A Stop", ParseError::Number),
        ("separate NACRE-4F2A stop 5", ParseError::Extra),
        ("separate NACRE-4F2A 5 stop", ParseError::Extra),
        ("separate NACRE-4F2A 5 give-up 6", ParseError::Extra),
    ] {
        assert_eq!(separate(line), Err(error), "{line}");
    }
}
