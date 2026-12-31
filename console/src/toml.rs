//! The part of TOML that a policy file is written in
//! (`docs/design-policy-file.md` 6). **It takes less than TOML and refuses the
//! rest**: whatever is read here, a whole reader of TOML reads as the same
//! (`fuzz/fuzz_targets/policy.rs`), so that one file does not say one thing
//! here and more in watoots.
//!
//! Taken are comments, `[table]`, `key = value` and `key.key = value` in a
//! table, `"text"` with no `\` in it and `'text'`, whole numbers, `true` and
//! `false`, lists of these, and a table of these on one line. Nothing is
//! skipped: a file with anything else gives no [`Document`] at all.
//!
//! There is no heap here: what is read are parts of the file's text, and a
//! file with more than there is room for is refused.

/// The largest file, in bytes.
pub const MOST: usize = 64 << 10;
/// The most entries of a list or of a table on one line.
pub const ITEMS: usize = 16;
/// The most keys of a file, of all its tables.
pub const KEYS: usize = 32;
/// The most tables.
pub const TABLES: usize = 8;
/// The longest name of a table, or part of a key.
pub const NAME: usize = 64;

/// Why a file is refused, and where.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused<'a> {
    /// From 1; 0 where no line is at fault.
    pub line: u32,
    /// The table and the key, where they are known; or empty.
    pub table: &'a str,
    pub key: &'a str,
    pub why: &'static str,
    /// The word of the file it is about, if that is another than the key.
    pub word: &'a str,
}

impl<'a> Refused<'a> {
    pub const fn at(line: u32, table: &'a str, key: &'a str, why: &'static str) -> Self {
        Refused { line, table, key, why, word: "" }
    }
}

/// What a key is given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value<'a> {
    Text(&'a str),
    Whole(u64),
    Truth(bool),
    List(List<'a>),
    Table(Pairs<'a>),
}

/// One `key = value`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry<'a> {
    pub line: u32,
    pub table: &'a str,
    /// As it is written: `memory`, or `fs.read`.
    pub key: &'a str,
    pub value: Value<'a>,
}

impl<'a> Entry<'a> {
    /// This entry refused.
    pub const fn refused(&self, why: &'static str) -> Refused<'a> {
        Refused::at(self.line, self.table, self.key, why)
    }
}

/// A file that was read to its end.
#[derive(Clone, Debug)]
pub struct Document<'a> {
    entries: [Option<Entry<'a>>; KEYS],
    /// The tables' names, each with its line.
    tables: [Option<(&'a str, u32)>; TABLES],
}

impl<'a> Document<'a> {
    /// In the file's order.
    pub fn entries(&self) -> impl Iterator<Item = &Entry<'a>> {
        self.entries.iter().flatten()
    }

    /// The tables, those with nothing in them too, each with its line.
    pub fn tables(&self) -> impl Iterator<Item = (&'a str, u32)> + '_ {
        self.tables.iter().copied().flatten()
    }

    pub fn read(file: &'a [u8]) -> Result<Self, Refused<'a>> {
        if file.len() > MOST {
            return Err(Refused::at(0, "", "", "the file is larger than 64 KiB"));
        }
        let line_of = |at: usize| 1 + file[..at].iter().filter(|&&b| b == b'\n').count() as u32;
        let text = core::str::from_utf8(file)
            .map_err(|error| Refused::at(line_of(error.valid_up_to()), "", "", "not text (UTF-8)"))?;
        // A `\r` ends a line with the `\n` behind it, and is nothing else.
        let control = |(at, &b): (usize, &u8)| match b {
            b'\n' | b'\t' => false,
            b'\r' => file.get(at + 1) != Some(&b'\n'),
            _ => b < b' ' || b == 0x7f,
        };
        if let Some(at) = file.iter().enumerate().position(control) {
            return Err(Refused::at(line_of(at), "", "", "a control character"));
        }
        let mut read = Document { entries: [None; KEYS], tables: [None; TABLES] };
        let mut scan = Scan { rest: text, line: 1 };
        let mut table = "";
        loop {
            scan.over_lines();
            let line = scan.line;
            if scan.rest.is_empty() {
                return Ok(read);
            }
            if scan.next_is(b'[') {
                table = scan.header().map_err(|why| Refused::at(line, "", "", why))?;
                if read.tables().any(|(name, _)| name == table) {
                    return Err(Refused::at(line, table, "", "this table is in the file twice"));
                }
                let free = read.tables.iter_mut().find(|t| t.is_none());
                *free.ok_or(Refused::at(line, table, "", "more than 8 tables"))? = Some((table, line));
                continue;
            }
            let key = scan.key().map_err(|why| Refused::at(line, table, "", why))?;
            let refused = |why| Refused::at(line, table, key, why);
            if table.is_empty() {
                return Err(refused("a key comes after the [table] it is in"));
            }
            let value = scan.given().map_err(refused)?;
            if !scan.line_end() {
                return Err(refused("something follows the value on its line"));
            }
            // `fs` is also given again by `fs.read`.
            let within = |a: &str, b: &str| b.strip_prefix(a).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'));
            if read.entries().any(|e| e.table == table && (within(e.key, key) || within(key, e.key))) {
                return Err(refused("this key is given twice"));
            }
            let free = read.entries.iter_mut().find(|e| e.is_none());
            *free.ok_or(refused("more than 32 keys"))? = Some(Entry { line, table, key, value });
        }
    }
}

/// A list's entries, each with its line. None of them is a list or a table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct List<'a>(Scan<'a>);

impl<'a> Iterator for List<'a> {
    type Item = (u32, Value<'a>);

    // `Scan::value` has been over all of it.
    fn next(&mut self) -> Option<Self::Item> {
        self.0.over_lines();
        if self.0.next_is(b']') {
            return None;
        }
        let line = self.0.line;
        let value = self.0.scalar().ok()?;
        self.0.over_lines();
        self.0.took(b',');
        Some((line, value))
    }
}

/// The names and values of a table on one line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pairs<'a>(Scan<'a>);

impl<'a> Iterator for Pairs<'a> {
    type Item = (&'a str, Value<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        self.0.blanks();
        if self.0.next_is(b'}') {
            return None;
        }
        let pair = self.0.pair().ok()?;
        self.0.took(b',');
        Some(pair)
    }
}

const NO_NAME: &str = "a name is missing, or has more in it than letters, digits, _ and -";
const NO_NUMBER: &str = "not a value: \"text\", a whole number from 0, true, false or a list";

/// What is left of the text, and the line it begins on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Scan<'a> {
    rest: &'a str,
    line: u32,
}

impl<'a> Scan<'a> {
    fn next_is(&self, byte: u8) -> bool {
        self.rest.as_bytes().first() == Some(&byte)
    }

    /// Goes over `byte` if it is next.
    fn took(&mut self, byte: u8) -> bool {
        let is = self.next_is(byte);
        if is {
            self.rest = &self.rest[1..];
        }
        is
    }

    /// The bytes from here for which `is` holds, all of them ASCII.
    fn run(&mut self, is: impl Fn(u8) -> bool) -> &'a str {
        let end = self.rest.bytes().position(|b| !b.is_ascii() || !is(b)).unwrap_or(self.rest.len());
        let (run, rest) = self.rest.split_at(end);
        self.rest = rest;
        run
    }

    fn blanks(&mut self) {
        self.run(|b| matches!(b, b' ' | b'\t'));
    }

    /// Goes over blanks, a comment and the line's end. `false`: something else
    /// is there.
    fn line_end(&mut self) -> bool {
        self.blanks();
        if self.next_is(b'#') {
            self.rest = &self.rest[self.rest.find('\n').unwrap_or(self.rest.len())..];
        }
        self.took(b'\r');
        if self.took(b'\n') {
            self.line += 1;
            return true;
        }
        self.rest.is_empty()
    }

    /// Goes to the next thing that is no blank, comment or empty line.
    fn over_lines(&mut self) {
        while self.line_end() && !self.rest.is_empty() {}
    }

    fn name(&mut self) -> Result<&'a str, &'static str> {
        match self.run(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) {
            "" => Err(NO_NAME),
            name if name.len() > NAME => Err("a name is longer than 64 letters"),
            name => Ok(name),
        }
    }

    /// `[table]`, to the end of its line.
    fn header(&mut self) -> Result<&'a str, &'static str> {
        self.took(b'[');
        if self.next_is(b'[') {
            return Err("a list of tables is not taken");
        }
        self.blanks();
        let name = self.name()?;
        self.blanks();
        if self.next_is(b'.') {
            return Err("a table in a table is not taken: write fs.read = under [permissions]");
        }
        if !self.took(b']') {
            return Err("a table's name ends with ]");
        }
        if !self.line_end() {
            return Err("something follows the table's name on its line");
        }
        Ok(name)
    }

    /// `memory` or `fs.read`, with no blanks in it.
    fn key(&mut self) -> Result<&'a str, &'static str> {
        let from = self.rest;
        self.name()?;
        if self.took(b'.') {
            self.name()?;
        }
        if self.next_is(b'.') {
            return Err("a key has two parts at most");
        }
        Ok(&from[..from.len() - self.rest.len()])
    }

    /// `= value`.
    fn given(&mut self) -> Result<Value<'a>, &'static str> {
        self.blanks();
        if !self.took(b'=') {
            return Err("= is missing after the key");
        }
        self.blanks();
        self.value()
    }

    fn value(&mut self) -> Result<Value<'a>, &'static str> {
        if self.took(b'[') {
            let list = List(*self);
            let mut count = 0;
            loop {
                self.over_lines();
                if self.took(b']') {
                    return Ok(Value::List(list));
                }
                if count == ITEMS {
                    return Err("a list has 16 entries at most");
                }
                self.scalar()?;
                count += 1;
                self.over_lines();
                if !self.took(b',') && !self.next_is(b']') {
                    return Err("a list goes on with , or ends with ]");
                }
            }
        }
        if self.took(b'{') {
            let pairs = Pairs(*self);
            self.blanks();
            if self.took(b'}') {
                return Ok(Value::Table(pairs));
            }
            for count in 0.. {
                if count == ITEMS {
                    return Err("a table on one line has 16 entries at most");
                }
                self.blanks();
                let (name, _) = self.pair()?;
                if pairs.take(count).any(|(before, _)| before == name) {
                    return Err("a name is in the table twice");
                }
                if self.took(b'}') {
                    break;
                }
                if !self.took(b',') {
                    return Err("a table on one line goes on with , or ends with }");
                }
            }
            return Ok(Value::Table(pairs));
        }
        self.scalar()
    }

    /// One entry of a table on one line, and the blanks after it.
    fn pair(&mut self) -> Result<(&'a str, Value<'a>), &'static str> {
        let name = self.name()?;
        self.blanks();
        if !self.took(b'=') {
            return Err("= is missing after a name");
        }
        self.blanks();
        let value = self.scalar()?;
        self.blanks();
        Ok((name, value))
    }

    /// A value that holds no others.
    fn scalar(&mut self) -> Result<Value<'a>, &'static str> {
        for (quote, three) in [('"', "\"\"\""), ('\'', "'''")] {
            if !self.rest.starts_with(quote) {
                continue;
            }
            if self.rest.starts_with(three) {
                return Err("text of several lines is not taken");
            }
            let inside = &self.rest[1..];
            let Some(end) = inside.find([quote, '\n']).filter(|&end| inside[end..].starts_with(quote)) else {
                return Err("a text is not closed on its line");
            };
            let text = &inside[..end];
            if quote == '"' && text.contains('\\') {
                return Err("\\ is not taken in \"text\": write 'text'");
            }
            self.rest = &inside[end + 1..];
            return Ok(Value::Text(text));
        }
        if self.next_is(b'[') || self.next_is(b'{') {
            return Err("a list or a table in another is not taken");
        }
        // All that a date, a fraction or another base could go on with.
        match self.run(|b| b.is_ascii_alphanumeric() || b"_+-.:".contains(&b)) {
            "true" => Ok(Value::Truth(true)),
            "false" => Ok(Value::Truth(false)),
            digits => whole(digits).map(Value::Whole).ok_or(NO_NUMBER),
        }
    }
}

/// A whole number in digits, with `_` between two of them where one likes.
/// None over what TOML's have, which are signed.
pub(crate) fn whole(word: &str) -> Option<u64> {
    if word.len() > 1 && word.starts_with('0') {
        return None;
    }
    let mut number = 0u64;
    for part in word.split('_') {
        if part.is_empty() {
            return None;
        }
        for b in part.bytes() {
            let digit = b.is_ascii_digit().then(|| u64::from(b - b'0'))?;
            number = number.checked_mul(10)?.checked_add(digit)?;
        }
    }
    i64::try_from(number).is_ok().then_some(number)
}
