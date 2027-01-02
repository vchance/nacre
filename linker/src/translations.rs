//! The store of translated WebAssembly files (`docs/design-wasm-direct.md`, sections 3 and 8): for each `.wasm` the shell has translated and
//! kept, which translator made the copy, the SHA-256 of the copy (a file of `.nacre`, named [`copy_of`]), its size, the seconds the work took and a
//! name to show. It is a file of the shell's own, sealed as the library list and the list of policies are (`list::seal`), and **a file that is
//! not whole and right gives no list at all**: half a list could run a copy that was made for another file.
//!
//! The key of an entry is the SHA-256 of the `.wasm` (one entry for each) and the SHA-256 of the translator that made the copy: the translator's
//! hash carries everything that changes the result, so an entry of another translator is **stale**, is never used, and goes at the next insert.
//!
//! The list holds at most [`ENTRIES_MOST`] entries and [`BYTES_MOST`] bytes of copies together; the **oldest insert** goes first (the order of the
//! lines is the order of the inserts: reading an entry changes nothing, so a fast start writes nothing).
//!
//! Every byte of the file is hostile: nothing here panics on any, and what a table may cost is bounded by the file it is in.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use crate::list::{Damaged, Hash, SHOWN, hex, seal_whole, unhex, unseal};

#[path = "../../start/src/translation_most.rs"]
mod translation_most;

/// The most entries.
pub const ENTRIES_MOST: usize = 64;
/// The most bytes of copies, all entries together.
pub const BYTES_MOST: u64 = 64 << 20;
/// The largest copy: the most a translation is.
pub const COPY_MOST: u32 = translation_most::TRANSLATION_MOST as u32;
/// The longest name shown for an entry.
pub const NAME_MOST: usize = 64;
/// The most seconds an entry may say its translation took (the shell gives up after 600).
pub const SECS_MOST: u32 = 3600;
/// The fewest digits of a hash that name an entry in [`Translations::find_digits`].
pub const DIGITS_LEAST: usize = 8;
/// The largest file that holds a list: every entry at its longest (about 280 bytes) is less.
pub const FILE_MOST: usize = 32 << 10;
/// The bytes of heap that reading, changing and writing the list take at the most: to be asked for before the list is read.
pub const ROOM: usize = 256 << 10;

const HEAD: &str = "nacre translations 1\n";

/// The name of the copy made for the `.wasm` of this hash, in `.nacre`.
pub fn copy_of(wasm: &Hash) -> String {
    alloc::format!("tr-{}", hex(wasm))
}

/// Whether a file of `.nacre` by this name is a copy of a translation, or one that was on its way to be.
pub fn is_copy(name: &str) -> bool {
    name.strip_prefix(".incoming-").unwrap_or(name).starts_with("tr-")
}

/// `name` as the list keeps it: its printable ASCII, what is not being `?`, at most [`NAME_MOST`] long, with no space at either end, and `-`
/// where nothing is left.
pub fn hint(name: &str) -> String {
    let text: String = name.chars().map(|c| if matches!(c, ' '..='~') { c } else { '?' }).take(NAME_MOST).collect();
    let kept = text.trim_matches(' ');
    if kept.is_empty() { String::from("-") } else { String::from(kept) }
}

fn plain(text: &str) -> bool {
    !text.is_empty() && text.len() <= NAME_MOST && text.bytes().all(|b| matches!(b, b' '..=b'~')) && !text.starts_with(' ') && !text.ends_with(' ')
}

/// One translation that was kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The SHA-256 of the `.wasm` that was translated.
    pub wasm: Hash,
    /// The SHA-256 of the translator that made the copy.
    pub translator: Hash,
    /// The SHA-256 of the copy.
    pub copy: Hash,
    /// The copy's size in bytes.
    pub size: u32,
    /// The seconds the translation took.
    pub secs: u32,
    /// A name to show (see [`hint`]): it is the file's word, so it is never used to find anything.
    pub name: String,
}

impl Entry {
    fn fits(&self) -> bool {
        (1..=COPY_MOST).contains(&self.size) && self.secs <= SECS_MOST && plain(&self.name)
    }
}

/// What is kept.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Translations {
    /// The oldest insert first. Private: what gets on the list is what [`Translations::insert`] takes.
    entries: Vec<Entry>,
}

/// Why an entry was not put on the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// A copy that is empty or over [`COPY_MOST`], a time over [`SECS_MOST`], or a name that cannot be kept as it is.
    Unkeepable,
    /// The entry is of another translator than the one that is current: it would be stale at once.
    Stale,
}

impl Translations {
    /// Every entry, the oldest insert first.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The entry for this `.wasm` made by this translator: the one entry of the file, if it is not stale.
    pub fn find(&self, wasm: &Hash, translator: &Hash) -> Option<&Entry> {
        self.entries.iter().find(|entry| &entry.wasm == wasm && &entry.translator == translator)
    }

    /// The entry of this `.wasm`, of whatever translator.
    pub fn get(&self, wasm: &Hash) -> Option<&Entry> {
        self.entries.iter().find(|entry| &entry.wasm == wasm)
    }

    /// Whether some entry names the copy of this `.wasm`: a file [`copy_of`] it is then not to be thrown away.
    pub fn names(&self, wasm: &Hash) -> bool {
        self.get(wasm).is_some()
    }

    /// The bytes of copies the list holds.
    pub fn bytes(&self) -> u64 {
        self.entries.iter().map(|entry| u64::from(entry.size)).sum()
    }

    /// The first digits of `wasm` that no other entry's `.wasm` begins with, at least [`SHOWN`]: two files can be made to agree in those, so
    /// `list` shows this many and `remove` finds one.
    pub fn digits(&self, wasm: &Hash) -> String {
        let own = hex(wasm);
        let shared = self
            .entries
            .iter()
            .filter(|entry| &entry.wasm != wasm)
            .map(|entry| hex(&entry.wasm).bytes().zip(own.bytes()).take_while(|(a, b)| a == b).count())
            .max()
            .unwrap_or(0);
        String::from(&own[..(shared + 1).clamp(SHOWN, own.len())])
    }

    /// The `.wasm` hashes whose digits, as `list` shows them, begin with `digits` (at least [`DIGITS_LEAST`]): the command is to go on only if
    /// there is one.
    pub fn find_digits(&self, digits: &str) -> Vec<Hash> {
        if digits.len() < DIGITS_LEAST || digits.len() > 64 {
            return Vec::new();
        }
        self.entries.iter().filter(|entry| hex(&entry.wasm).starts_with(digits)).map(|entry| entry.wasm).collect()
    }

    /// Puts `entry` on the list, in place of the one of its `.wasm` (whatever translator made that), after every stale entry (another
    /// translator than `current`) and, as far as the bounds need, the oldest ones. What was thrown away is given back: each copy named
    /// [`copy_of`] its `.wasm` is to go. Nothing is changed if it is refused.
    pub fn insert(&mut self, entry: Entry, current: &Hash) -> Result<Vec<Entry>, Refused> {
        if !entry.fits() {
            return Err(Refused::Unkeepable);
        }
        if &entry.translator != current {
            return Err(Refused::Stale);
        }
        self.entries.retain(|had| had.wasm != entry.wasm);
        let mut gone = self.remove_stale(current);
        while self.entries.len() >= ENTRIES_MOST || self.bytes() + u64::from(entry.size) > BYTES_MOST {
            // The bounds hold for what is left, and an entry alone is within them: the list is never empty here.
            gone.push(self.entries.remove(0));
        }
        self.entries.push(entry);
        Ok(gone)
    }

    /// Takes every entry of another translator than `current` off the list.
    pub fn remove_stale(&mut self, current: &Hash) -> Vec<Entry> {
        let mut gone = Vec::new();
        let mut at = 0;
        while at < self.entries.len() {
            if &self.entries[at].translator != current {
                gone.push(self.entries.remove(at));
            } else {
                at += 1;
            }
        }
        gone
    }

    /// Takes the entry of this `.wasm` off the list.
    pub fn remove(&mut self, wasm: &Hash) -> Option<Entry> {
        let at = self.entries.iter().position(|entry| &entry.wasm == wasm)?;
        Some(self.entries.remove(at))
    }

    /// The file that holds the list.
    pub fn write(&self) -> Vec<u8> {
        let mut out = String::from(HEAD);
        for entry in &self.entries {
            let _ = writeln!(out, "tr {} {} {} {} {} {}", hex(&entry.wasm), hex(&entry.translator), hex(&entry.copy), entry.size, entry.secs, entry.name);
        }
        seal_whole(out)
    }

    /// The list that `file` holds; [`Damaged`] where it is cut, changed, or not what [`Translations::write`] makes.
    pub fn read(file: &[u8]) -> Result<Translations, Damaged> {
        let lines = unseal(HEAD, file, FILE_MOST)?;
        let mut list = Translations::default();
        for line in lines.split_terminator('\n') {
            list.take(line).ok_or(Damaged)?;
        }
        // Nothing but what `write` makes: no second way to say a thing (a sign, a leading zero, a number in other digits).
        if list.write() != file { Err(Damaged) } else { Ok(list) }
    }

    fn take(&mut self, line: &str) -> Option<()> {
        let rest = line.strip_prefix("tr ")?;
        let mut words = rest.splitn(6, ' ');
        let wasm = unhex(words.next()?)?;
        let translator = unhex(words.next()?)?;
        let copy = unhex(words.next()?)?;
        let size: u32 = words.next()?.parse().ok()?;
        let secs: u32 = words.next()?.parse().ok()?;
        let name = String::from(words.next()?);
        let entry = Entry { wasm, translator, copy, size, secs, name };
        if self.entries.len() == ENTRIES_MOST || self.get(&wasm).is_some() || !entry.fits() || self.bytes() + u64::from(size) > BYTES_MOST {
            return None;
        }
        self.entries.push(entry);
        Some(())
    }
}
