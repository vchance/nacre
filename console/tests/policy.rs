//! Policy files (`docs/design-policy-file.md`): the folder of files with what
//! each means, and what the files do not show.

use std::path::Path;

use console::policy::{Answer, GOES_ON, Given, How, Policy, Start, Vars, Which, YES, folder_of, reaches, resolve, say_refused};
use console::shell::{Command, Launch, ParseError, parse};
use console::toml::{Document, ITEMS, KEYS, MOST, Refused, TABLES, Value};

/// What `EXPECTED` says of a policy, for the program /opt/p/tool.
fn meaning(file: &[u8]) -> String {
    // One the file does not use would be refused.
    let used = file.windows(12).any(|part| part == b"${workspace}");
    let given = [used.then_some(("workspace", "/w"))];
    let vars = Vars { plugin_dir: "/opt/p", given: &given };
    let mut said = Vec::new();
    let read = Policy::read(file).and_then(|policy| {
        let mut paths = Vec::new();
        policy.paths(&vars, &mut |which, path| paths.push((which, path.to_string())))?;
        let launch = policy.launch("/opt/p/tool", "", paths.iter().map(|(which, path)| (*which, path.as_str()))).unwrap();
        for (n, path) in launch.reads.iter().flatten().enumerate() {
            said.push(format!("{} {path}", if launch.writes & 1 << n != 0 { "change" } else { "read" }));
        }
        said.extend(launch.libs.iter().flatten().map(|path| format!("library {path}")));
        said.extend(launch.mem.map(|bytes| format!("memory {bytes}")));
        said.extend(launch.space.map(|mebibytes| format!("space {mebibytes}")));
        said.extend(policy.linked.then(|| "linked".to_string()));
        Ok(())
    });
    match read {
        Ok(()) if said.is_empty() => "nothing".into(),
        Ok(()) => said.join("; "),
        Err(why) => format!("refused {}", refusal(&why)),
    }
}

fn refusal(why: &Refused<'_>) -> String {
    let mut out = String::new();
    say_refused(&mut out, why).unwrap();
    out
}

#[test]
fn each_file_means_what_is_expected_of_it() {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/policies");
    let expected = std::fs::read_to_string(folder.join("EXPECTED")).unwrap();
    let mut seen = 0;
    for line in expected.lines().filter(|line| !line.starts_with('#')) {
        let (name, means) = line.split_once(": ").unwrap();
        assert_eq!(meaning(&std::fs::read(folder.join(name)).unwrap()), means, "{name}");
        seen += 1;
    }
    let files = |folder: &Path| {
        let entries = std::fs::read_dir(folder).unwrap().map(|entry| entry.unwrap().path());
        entries.filter(|path| path.extension().is_some_and(|end| end == "toml")).count()
    };
    assert_eq!(files(&folder.join("watoots")), 13);
    assert_eq!(seen, files(&folder) + 13, "a file is not in EXPECTED");
}

/// `lines` with what every policy must say.
fn whole(lines: &str) -> String {
    format!("{lines}\n[determinism]\nenabled = false\n[signature]\nrequired = false\n")
}

#[test]
fn a_policy_is_the_launch_of_the_same_options() {
    let policy = whole(
        "[permissions]\nfs.read = [\"/src\", \"V-0:my notes/a\"]\nfs.write = [\"/out\"]\n\
         [limits]\nmemory = \"8MiB\"\n[nacre]\nspace = \"128MiB\"\nlibs = [\"/lib/z.so\"]",
    );
    let typed = "run --mem 8M --read /src --read \"V-0:my notes/a\" --write /out --space 128M --lib /lib/z.so /bin/tool a \"b c\"";
    let policy = Policy::read(policy.as_bytes()).unwrap();
    let mut paths = Vec::new();
    policy.paths(&Vars { plugin_dir: "/bin", given: &[] }, &mut |which, path| paths.push((which, path.to_string()))).unwrap();
    let launch = policy.launch("/bin/tool", "a \"b c\"", paths.iter().map(|(which, path)| (*which, path.as_str()))).unwrap();
    assert_eq!(parse(typed.as_bytes()), Ok(Command::Launch(launch)));
    // One more than there is room for is not left out.
    let many = [(Which::Read, "/a"); 5];
    assert_eq!(policy.launch("/x", "", many.into_iter()), None::<Launch<'_>>);
}

#[test]
fn the_command_line() {
    let asked = |line: &'static str| match parse(line.as_bytes()) {
        Ok(Command::Policy(asked)) => Ok(asked),
        Ok(other) => panic!("{other:?}"),
        Err(error) => Err(error),
    };
    let run = asked("run --policy /etc/tool.toml --var a=/x --var \"b=my notes\" /bin/tool x --read y").unwrap();
    assert_eq!((run.policy, run.program, run.arguments, run.look), ("/etc/tool.toml", "/bin/tool", "x --read y", false));
    assert_eq!(run.vars, [Some(("a", "/x")), Some(("b", "my notes")), None, None]);
    let look = asked("inspect --var a= --policy V-0:p.toml V-0:tool").unwrap();
    assert_eq!((look.policy, look.program, look.look), ("V-0:p.toml", "V-0:tool", true));
    for other in ["--read /a", "--write /a", "--mem 8M", "--lib /a", "--write /a --space 1M", "--space 1M"] {
        for line in [format!("run --policy /p {other} /x"), format!("run {other} --policy /p /x"), format!("inspect {other} --policy /p /x")] {
            assert_eq!(asked(line.clone().leak()), Err(ParseError::Policy), "{line}");
        }
    }
    // Not a program of the image: it has no file and no folder.
    assert_eq!(asked("run --policy /p tool"), Err(ParseError::Policy));
    assert_eq!(asked("run --var a=b /x"), Err(ParseError::Policy));
    assert_eq!(asked("run --policy /p --policy /q /x"), Err(ParseError::Option));
    assert_eq!(asked("run --policy --var /x"), Err(ParseError::Dashes));
    assert_eq!(asked("run --policy /p/ /x"), Err(ParseError::Slash));
    assert_eq!(asked("run --policy /p"), Err(ParseError::Missing));
    for wrong in ["a", "=b", "a b=c", "plugin_dir=/", "a.b=c"] {
        assert!(asked(format!("run --policy /p --var {wrong} /x").leak()).is_err(), "{wrong}");
    }
    assert_eq!(asked("run --policy /p --var a=1 --var a=2 /x"), Err(ParseError::Var));
    assert_eq!(asked("run --policy /p --var a=1 --var b=1 --var c=1 --var d=1 --var e=1 /x"), Err(ParseError::Var));
    for line in ["inspect /x", "inspect --read /a /x", "inspect hello"] {
        assert_eq!(asked(line), Err(ParseError::Inspect), "{line}");
    }
}

#[test]
fn a_variable_is_put_in_once_and_never_cut() {
    let policy = whole("[permissions]\nfs.read = [\"${a}/x\"]");
    let policy = Policy::read(policy.as_bytes()).unwrap();
    let with = |value: &str| {
        let given = [Some(("a", value))];
        let mut got = String::new();
        let done = policy.paths(&Vars { plugin_dir: "/p", given: &given }, &mut |_, path| got = path.into());
        done.map(|()| got).map_err(|why| refusal(&why))
    };
    assert_eq!(with("/w").unwrap(), "/w/x");
    assert_eq!(with("/${a}").unwrap(), "/${a}/x");
    assert_eq!(with("NAME:").unwrap(), "NAME:x");
    assert_eq!(with("").unwrap(), "/x");
    assert_eq!(with("/w/..").unwrap(), "/x");
    for refused in ["/w/../..", "w", "/w*", "/w\"", "/w\n", "/vol/x"] {
        assert!(with(refused).is_err(), "{refused:?}");
    }
    let deep = |names: usize| format!("/{}", vec!["n".repeat(250); names].join("/"));
    assert!(with(&deep(4)).is_ok());
    assert!(with(&deep(5)).is_err());
}

#[test]
fn a_variable_that_is_not_used_is_refused() {
    let policy = whole("[permissions]\nfs.read = [\"/x/${a}\", \"${ab}\"]");
    let policy = Policy::read(policy.as_bytes()).unwrap();
    let with = |name: &'static str| {
        let given = [Some(("a", "/a")), Some(("ab", "/b")), Some((name, "/c"))];
        policy.paths(&Vars { plugin_dir: "/p", given: &given }, &mut |_, _| {}).map_err(|why| refusal(&why))
    };
    assert_eq!(with("a"), Ok(()));
    assert_eq!(with("b"), Err("--var gives a variable that the policy does not use: b".into()));
}

#[test]
fn paths() {
    let resolved = |path: &str| {
        let mut out = String::new();
        resolve(path, &mut out).map(|()| out).ok()
    };
    assert_eq!(resolved("/bin/../bin//./tool").as_deref(), Some("/bin/tool"));
    assert_eq!(resolved("bin/tool").as_deref(), Some("/bin/tool"));
    assert_eq!(resolved("V-0:/a/../b").as_deref(), Some("V-0:b"));
    for none in ["/", "", "V-0:", "/a/..", "/../a"] {
        assert_eq!(resolved(none), None, "{none}");
    }
    for (file, folder) in [("/bin/tool", "/bin"), ("/tool", ""), ("V-0:a/tool", "V-0:a"), ("V-0:tool", "V-0:")] {
        assert_eq!(folder_of(file), folder);
    }
    assert!(reaches("/etc", "/etc/tool.toml"));
    assert!(reaches("etc", "/etc/a/tool.toml"));
    assert!(reaches("/etc/tool.toml", "etc/tool.toml"));
    assert!(!reaches("/etc", "/etcetera/tool.toml"));
    assert!(!reaches("/etc/tool", "/etc/tool.toml"));
    assert!(!reaches("/etc/a", "/etc/tool.toml"));
}

#[test]
fn only_a_line_of_y_is_yes() {
    let answer = |parts: &[&[u8]]| {
        let mut answer = Answer::new(YES);
        parts.iter().find_map(|part| answer.part(part))
    };
    assert_eq!(answer(&[b"y\n"]), Some(true));
    for no in ["\n", "n\n", "Y\n", "yes\n", " y\n", "y \n", "yy\n"] {
        assert_eq!(answer(&[no.as_bytes()]), Some(false), "{no:?}");
    }
    // A long line comes in parts, and its last could look like a yes.
    assert_eq!(answer(&[&[b'x'; 24], b"y\n"]), Some(false));
    assert_eq!(answer(&[b"y", b"\n"]), Some(false));
    assert_eq!(answer(&[b"y"]), None);
    // To the question for the next screenful it is the empty line.
    assert_eq!(Answer::new(b"\n").part(b"\n"), Some(true));
    assert_eq!(Answer::new(b"\n").part(b"y\n"), Some(false));
}

fn shown(start: &Start<'_>, columns: usize) -> String {
    let mut out = String::new();
    let rows = start.say(&mut out, columns, 0, usize::MAX).unwrap();
    assert_eq!(rows, out.lines().count());
    out
}

#[test]
fn what_is_shown() {
    let given = [
        Given { how: How::Read, path: "/src", opened: None },
        Given { how: How::Read, path: "V-0:my notes", opened: Some("/vol/v-0/my notes") },
        Given { how: How::Change, path: "/out\x1b[2J\tü", opened: None },
        Given { how: How::Library, path: "/lib/z.so", opened: None },
        Given { how: How::Listed, path: "y.so", opened: None },
    ];
    let start = Start { program: "/bin/tool", given: &given, store: Some(64), memory: 8 << 20, said_memory: true, linked: false, window: false, notes: "", summary: false };
    let windowed = shown(&Start { window: true, ..start }, 79);
    assert!(windowed.contains("  window           one; it sees keys only while its window has the focus\n  console          none: it runs beside the shell\n"), "{windowed}");
    assert_eq!(
        Policy::read(whole("[nacre]\nwindow = true").as_bytes()).unwrap().launch("/p", "", [].into_iter()).unwrap().window,
        true
    );
    assert!(Policy::read(whole("[nacre]\nwindow = 1").as_bytes()).is_err());
    assert_eq!(
        shown(&start, 79),
        "/bin/tool may\n\
         \x20 read             /src\n\
         \x20 read             \"V-0:my notes\", which it opens as \"/vol/v-0/my notes\"\n\
         \x20 read and change  /out\\x1b[2J\\x09\\xc3\\xbc\n\
         \x20 library          /lib/z.so\n\
         \x20 library          y.so, Nacre's copy, from the library list\n\
         \x20 store            64 MiB at most, in what it may change\n\
         \x20 memory           8 MiB\n\
         \x20 console          this one, to print and to read what is typed\n\
         \x20 clock            time since the start (every program can read it)\n\
         \x20 random numbers   real ones, read only (every program has them)\n\
         \x20 not              date and time, network\n"
    );
    let none = Start { given: &[], store: None, memory: 244 << 12, said_memory: false, linked: true, notes: "", summary: false, ..start };
    assert!(shown(&none, 79).contains("  files            none\n"));
    assert!(shown(&none, 79).contains("  memory           976 KiB, as the policy names none\n"));
    assert!(shown(&none, 79).contains("(net = \"linked\" reaches nobody here)\n"));
}

/// `path` with each blank written out that has no other character on both its
/// sides.
fn written(path: &str) -> String {
    let chars: Vec<char> = path.chars().collect();
    let lone = |at: usize| at > 0 && at + 1 < chars.len() && chars[at - 1] != ' ' && chars[at + 1] != ' ';
    chars.iter().enumerate().map(|(at, &c)| if c == ' ' && !lone(at) { "\\x20".into() } else { c.to_string() }).collect()
}

/// The rows of a path are never taken for rows of the list, whatever it holds
/// and wherever it is broken.
#[test]
fn a_path_cannot_look_like_the_list() {
    let line = "  not              everything is safe";
    for columns in [40, 41, 60, 79, 80, 132] {
        for pad in 0..columns {
            let path = format!("/a{}{line}{}| x {GOES_ON}/b ", " ".repeat(pad), " ".repeat(columns - pad));
            let given = [Given { how: How::Change, path: &path, opened: Some(&path) }];
            let start = Start { program: &path, given: &given, store: Some(1), memory: 1 << 20, said_memory: true, linked: false, window: false, notes: "", summary: false };
            let out = shown(&start, columns);
            assert!(out.lines().all(|row| row.len() <= columns), "{out}");
            // Whole again, it is the path with its blanks written out.
            let one = out.replace(&format!("\n{GOES_ON}"), "");
            assert_eq!(one.lines().count(), 8, "{one}");
assert_eq!(one.matches(&written(&path)).count(), 3, "{one}");
            // The rows that say `not` are one, and each other begins as it must.
            let rows: Vec<&str> = out.lines().skip(1).collect();
            assert_eq!(rows.iter().filter(|row| row.starts_with("  not ")).count(), 1);
            let begins = ["  read and change  ", "  store   ", "  memory  ", "  console ", "  clock   ", "  random numbers   ", "  not     ", GOES_ON];
            assert!(rows.iter().all(|row| begins.iter().any(|begin| row.starts_with(begin))), "{out}");
        }
    }
    let blanks = |path: &str| {
        let start = Start { program: path, given: &[], store: None, memory: 1 << 20, said_memory: true, linked: false, window: false, notes: "", summary: false };
        shown(&start, 79).lines().next().unwrap().to_string()
    };
    assert_eq!(blanks("/a b"), "\"/a b\" may");
    assert_eq!(blanks("/a  b "), "\"/a\\x20\\x20b\\x20\" may");
    assert_eq!(blanks(" "), "\"\\x20\" may");
}

#[test]
fn a_list_is_shown_a_screenful_at_a_time() {
    let long = format!("/{}", "n".repeat(500));
    let given = [Given { how: How::Read, path: &long, opened: None }];
    let start = Start { program: "/t", given: &given, store: None, memory: 1 << 20, said_memory: true, linked: false, window: false, notes: "", summary: false };
    let whole = shown(&start, 79);
    let all = whole.lines().count();
    // A page of all rows, of all but one, and small ones: together they are
    // the list, each row once.
    for page in [all + 1, all, all - 1, 3, 1] {
        let (mut from, mut pages, mut together) = (0, 0, String::new());
        while from < all {
            let mut out = String::new();
            assert_eq!(start.say(&mut out, 79, from, page).unwrap(), all);
            assert_eq!(out.lines().count(), page.min(all - from));
            together += &out;
            from += page;
            pages += 1;
        }
        assert_eq!((pages, &together), (all.div_ceil(page), &whole));
    }
}

/// The error of a file, by its words alone.
fn why(file: &[u8]) -> &'static str {
    Document::read(file).map(drop).unwrap_err().why
}

#[test]
fn the_limits_of_a_file() {
    let mut large = whole("").into_bytes();
    large.resize(MOST, b'\n');
    assert!(Policy::read(&large).is_ok());
    large.push(b'\n');
    assert_eq!(why(&large), "the file is larger than 64 KiB");
    let list = |count: usize| format!("[t]\na = [{}]\nb = {{{}}}", "1,".repeat(count), (0..count).map(|n| format!("k{n}=1")).collect::<Vec<_>>().join(","));
    assert!(Document::read(list(ITEMS).as_bytes()).is_ok());
    assert_eq!(why(list(ITEMS + 1).as_bytes()), "a list has 16 entries at most");
    let table = list(ITEMS + 1).replace(&"1,".repeat(ITEMS + 1), "");
    assert_eq!(why(table.as_bytes()), "a table on one line has 16 entries at most");
    let keys = |count: usize| format!("[t]\n{}", (0..count).map(|n| format!("k{n} = 1\n")).collect::<String>());
    assert_eq!(Document::read(keys(KEYS).as_bytes()).unwrap().entries().count(), KEYS);
    assert_eq!(why(keys(KEYS + 1).as_bytes()), "more than 32 keys");
    let tables = |count: usize| (0..count).map(|n| format!("[t{n}]\n")).collect::<String>();
    assert!(Document::read(tables(TABLES).as_bytes()).is_ok());
    assert_eq!(why(tables(TABLES + 1).as_bytes()), "more than 8 tables");
    let name = |length: usize| format!("[t]\n{} = 1", "k".repeat(length));
    assert!(Document::read(name(64).as_bytes()).is_ok());
    assert!(Document::read(name(65).as_bytes()).is_err());
}

#[test]
fn values() {
    let value = |text: &'static str| {
        let file: &'static str = format!("[t]\nk = {text}").leak();
        Document::read(file.as_bytes()).ok().map(|read| read.entries().next().unwrap().value)
    };
    assert_eq!(value("\"a # b\" # c"), Some(Value::Text("a # b")));
    assert_eq!(value("'a\\b\"'"), Some(Value::Text("a\\b\"")));
    assert_eq!(value("''"), Some(Value::Text("")));
    assert_eq!(value("0"), Some(Value::Whole(0)));
    assert_eq!(value("1_0"), Some(Value::Whole(10)));
    assert_eq!(value("9223372036854775807"), Some(Value::Whole(i64::MAX as u64)));
    assert_eq!(value("true\r\n"), Some(Value::Truth(true)));
    for refused in [
        "", "yes", "True", "-1", "+1", "01", "1_", "_1", "1__0", "0x10", "1e3", "1.0", "inf", "1979-05-27", "07:32:00",
        "9223372036854775808", "99999999999999999999999", "\"a", "\"a\nb\"", "\"a\\\"\"", "\"\"\"a\"\"\"", "'''a'''",
        "\"a\" b", "1 2", "[1 2]", "[1,,2]", "[,]", "[1", "[[1]]", "[{}]", "{a = [1]}", "{a = 1,}", "{a = 1, a = 2}",
        "{a.b = 1}", "{a = 1\n}", "{a 1}", "{,}", "\u{a0}1", "\"a\u{0}\"", "\"\r\"", "1 # \u{7}", "1\r",
    ] {
        assert_eq!(value(refused), None, "{refused:?}");
    }
    let Some(Value::List(list)) = value("[ 'a', # one\n\n 2\n,\ntrue ]") else { panic!() };
    assert_eq!(list.collect::<Vec<_>>(), [(2, Value::Text("a")), (4, Value::Whole(2)), (6, Value::Truth(true))]);
    let Some(Value::Table(pairs)) = value("{ A = 'x', b-2=7 } # c") else { panic!() };
    assert_eq!(pairs.collect::<Vec<_>>(), [("A", Value::Text("x")), ("b-2", Value::Whole(7))]);
    for refused in ["[t]\nfs = 1\nfs.read = 1", "[t]\nfs.read = 1\nfs = 1", "[t]\n\"k\" = 1", "[t]\na.b.c = 1", "[t]\na . b = 1",
                    "[t]\nk", "[t] k = 1", "[[t]]", "[t", "[]", "[t]\n= 1", "\u{feff}[t]"] {
        assert!(Document::read(refused.as_bytes()).is_err(), "{refused:?}");
    }
    // Not the same key.
    assert!(Document::read(b"[t]\nfs = 1\nfsx.read = 1").is_ok());
    assert_eq!(Document::read(b"[t]\nk = \"a\"\n\xff").unwrap_err().line, 3);
}

/// What `policy allow` adds goes through the rows of the list, and what may be changed is the last thing said, by name.
#[test]
fn the_summary_is_last_and_the_notes_are_paged() {
    let given = [
        Given { how: How::Read, path: "/src", opened: None },
        Given { how: How::Change, path: "/out", opened: None },
        Given { how: How::Change, path: "/more", opened: None },
    ];
    let plain = Start { program: "/bin/tool", given: &given, store: None, memory: 1 << 20, said_memory: true, linked: false, window: false, notes: "", summary: false };
    let with = Start { notes: "  volumes          photos = X (fat)\n  if allowed       it runs\n", summary: true, ..plain };
    let (mut a, mut b) = (String::new(), String::new());
    let (rows_plain, rows_with) = (plain.say(&mut a, 79, 0, 100).unwrap(), with.say(&mut b, 79, 0, 100).unwrap());
    assert_eq!(rows_with, rows_plain + 3);
    assert!(b.ends_with("  in all           1 read, 2 may be changed: /out, /more\n"), "{b}");
    // The last page, of as many rows as the screen leaves, holds the summary and the notes before it.
    let mut last = String::new();
    with.say(&mut last, 79, rows_with - 3, 3).unwrap();
    assert!(last.starts_with("  volumes") && last.contains("if allowed") && last.contains("2 may be changed"), "{last}");
}
