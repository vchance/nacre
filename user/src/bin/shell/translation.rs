//! `translation list`, `translation remove`, and what is kept of a translated WebAssembly file (`docs/design-wasm-direct.md`, sections 3 and 8).
//! What the list may hold is `nacre_linker::translations`'s.
//!
//! The list and a **copy** of each translation are in `.nacre/` **of the pool**, never on a stick, read and written through the shell's own
//! grant and no other way: no other command, no `--write` and no component's file system reaches `.nacre`. Every copy is read whole and
//! hashed, and it is of those bytes that a start is made. A list that is not whole gives no list: nothing is used from it and nothing is
//! kept into it until `translation remove all` sets it aside.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use console::shell::{ERROR, Failure as Refusal, PLAIN, SHELLS, TranslationCommand};
use nacre_linker::list::{Hash, hash, hex};
use nacre_linker::translations::{self, COPY_MOST, ENTRIES_MOST, Entry, FILE_MOST, Translations, copy_of, hint, is_copy};
use user::link::shell::FILES;

use super::storage;
use super::{Jobs, room_for};

/// The list's file, in [`SHELLS`].
const FILE: &str = "translations";
/// Where `translation remove all` puts one that cannot be read.
const DAMAGED: &str = "translations.damaged";
/// What the file system says of a file that is not as a copy should be; any other failure (busy, restarted, not allowed) is passed on.
const COPY_NOT_WHOLE: [&str; 6] = [
    storage::NOT_THERE,
    "a part of the path is not a folder",
    "that is a folder",
    "what is on the disk is damaged",
    "the file is shorter than it said",
    "too large to read here",
];
/// What is said where nothing is started: the shell has not the memory for the list or a copy now.
const NO_ROOM_HERE: &str = "no room: the shell has not the memory for this now (end a program, or wait for one to end)";
const UNREADABLE: &str = "the list of kept translations cannot be read, so none is used and none is kept\n    translation remove all";

impl Jobs {
    fn tr_say(&mut self, line: core::fmt::Arguments<'_>) -> Result<(), Refusal> {
        writeln!(self, "{line}").map_err(|_| Refusal::Print)
    }

    fn tr_no(&mut self, why: core::fmt::Arguments<'_>) -> Refusal {
        match writeln!(self, "{ERROR}{why}{PLAIN}") {
            Ok(()) => Refusal::Reported,
            Err(_) => Refusal::Print,
        }
    }

    /// The list; `None` where the one that is there cannot be read.
    pub(super) fn load_translations(&mut self) -> Result<Option<Translations>, Refusal> {
        self.files_there()?;
        // For the file, the list read from it, and what is made of it.
        if !room_for(translations::ROOM.div_ceil(4096), 0) {
            return Err(Refusal::Said(NO_ROOM_HERE));
        }
        let path = alloc::format!("{SHELLS}/{FILE}");
        Ok(match storage::read_whole(FILES, &path, FILE_MOST)? {
            None => Some(Translations::default()),
            Some(file) => Translations::read(&file).ok(),
        })
    }

    /// The copy the list names for `entry`, if it is there whole: its bytes are as many as the list says and have the SHA-256 it says.
    ///
    /// It is read into a memory object of its own (the length, 8 bytes, and then the bytes: as a program's file is), **never through the
    /// shell's heap**, which gives nothing back and would leave a translator less than its 48 MiB. The object is mapped at `OUTPUT_AT`, where it
    /// is looked at, and is the caller's to delete, which takes its mapping with it; it is also the object a runner is given. `None` where
    /// there is no copy or it is not the one the list names.
    pub(super) fn translation_copy(&mut self, entry: &Entry) -> Result<Option<storage::ProgramFile>, Refusal> {
        let path = alloc::format!("{SHELLS}/{}", copy_of(&entry.wasm));
        let file = match storage::read_program(&path, FILES, self.interrupt, super::OUTPUT_AT) {
            Ok(file) => file,
            // A Ctrl-C and a lack of room are said as they are.
            Err(Refusal::Said("interrupted")) => return Err(Refusal::Said("interrupted")),
            Err(Refusal::Said("no room to read it")) => return Err(Refusal::Said(NO_ROOM_HERE)),
            // A copy that is not there, is not a file or does not read is a copy that is not whole.
            Err(Refusal::Said(why)) if COPY_NOT_WHOLE.contains(&why) || storage::PROGRAM_WORDS.contains(&why) => return Ok(None),
            Err(other) => return Err(other),
        };
        // SAFETY: `read_program` left `bytes` bytes mapped at `OUTPUT_AT` after the length, which nothing writes until the capability is deleted.
        let bytes = unsafe { core::slice::from_raw_parts((super::OUTPUT_AT.here() + storage::HEADER) as *const u8, file.bytes) };
        if file.bytes == entry.size as usize && file.bytes <= COPY_MOST as usize && hash(bytes) == entry.copy {
            Ok(Some(file))
        } else {
            let _ = user::delete(file.memory);
            Ok(None)
        }
    }

    /// Keeps `bytes`, the translation of the `.wasm` whose SHA-256 is `wasm` made by the translator `translator`: the copy first, whole or
    /// absent and with no versions, then the list, replaced whole in one durable step; what the list throws away goes after. A power cut at
    /// any step leaves a list that is whole and a copy that is whole or absent or does not match its entry (which is then a miss), never
    /// half of either. Nothing is kept into a list that cannot be read.
    pub(super) fn keep_translation(&mut self, wasm: Hash, translator: Hash, bytes: &[u8], secs: u32, name: &str) -> Result<(), Refusal> {
        let Some(mut list) = self.load_translations()? else {
            return Err(self.tr_no(format_args!("{UNREADABLE}")));
        };
        let Ok(size) = u32::try_from(bytes.len()) else {
            return Err(Refusal::Said("this translation is too large to keep"));
        };
        let entry = Entry { wasm, translator, copy: hash(bytes), size, secs: secs.min(translations::SECS_MOST), name: hint(name) };
        let gone = list.insert(entry, &translator).map_err(|_| Refusal::Said("this translation cannot be kept"))?;
        // What is written must read back as what it is.
        let sealed = list.write();
        if Translations::read(&sealed).as_ref() != Ok(&list) {
            return Err(Refusal::Said("this translation cannot be kept: the list would not read back"));
        }
        self.unstopped()?;
        storage::replace_without_history(FILES, SHELLS, &copy_of(&wasm), bytes)?;
        storage::replace_without_history(FILES, SHELLS, FILE, &sealed)?;
        for entry in &gone {
            let _ = storage::discard(FILES, SHELLS, &copy_of(&entry.wasm));
        }
        // The list was read whole: a copy that it does not name is a power cut's, or a keep that did not end.
        let named: Vec<String> = list.entries().iter().map(|entry| copy_of(&entry.wasm)).collect();
        let _ = storage::discard_where(FILES, SHELLS, &|name| is_copy(name) && !named.iter().any(|kept| kept == name));
        Ok(())
    }

    pub(super) fn translation_watched(&mut self, command: TranslationCommand<'_>) -> Result<(), Refusal> {
        match command {
            TranslationCommand::List => self.translation_list(),
            TranslationCommand::Remove(which) => self.translation_remove(which),
            TranslationCommand::Setup => self.wasm_setup(),
        }
    }

    /// `translation list`.
    fn translation_list(&mut self) -> Result<(), Refusal> {
        let Some(list) = self.load_translations()? else {
            return Err(self.tr_no(format_args!("{UNREADABLE}")));
        };
        if list.entries().is_empty() {
            return self.tr_say(format_args!("no translation is kept"));
        }
        for entry in list.entries() {
            self.unstopped()?;
            let state = match self.translation_copy(entry) {
                Ok(Some(file)) => {
                    let _ = user::delete(file.memory);
                    "the copy is whole"
                }
                Ok(None) => "the copy is missing or damaged: the file is translated again at its next start",
                // The rest of the list is still shown.
                Err(Refusal::Said(NO_ROOM_HERE)) => "the copy was not looked at: no memory for it now",
                Err(other) => return Err(other),
            };
            let (digits, translator) = (list.digits(&entry.wasm), hex(&entry.translator));
            let current = super::wasm_run::hashes().is_some_and(|(_, now)| now == entry.translator);
            self.tr_say(format_args!("{}  {digits}", entry.name))?;
            self.tr_say(format_args!("  {} KiB, translated in {} s by translator {} ({}); {state}", entry.size.div_ceil(1024), entry.secs, &translator[..8], if current { "this Nacre's" } else { "stale: another translator's, made again at the next start" }))?;
        }
        self.tr_say(format_args!("{} of {ENTRIES_MOST} kept, {} KiB of {} MiB", list.entries().len(), list.bytes().div_ceil(1024), translations::BYTES_MOST >> 20))
    }

    /// `translation remove`.
    fn translation_remove(&mut self, which: &str) -> Result<(), Refusal> {
        let list = match self.load_translations()? {
            Some(list) => list,
            None if which == "all" => {
                self.unstopped()?;
                storage::put_aside(FILES, SHELLS, FILE, DAMAGED)?;
                storage::discard_all(FILES, SHELLS, is_copy)?;
                return self.tr_say(format_args!("no translation is kept; the list that could not be read is {SHELLS}/{DAMAGED}"));
            }
            None => return Err(self.tr_no(format_args!("{UNREADABLE}"))),
        };
        let (after, gone) = if which == "all" {
            (Translations::default(), list.entries().to_vec())
        } else if which == "stale" {
            // Those made by another translator than this Nacre's: they are made again at the next start.
            let Some((_, current)) = super::wasm_run::hashes() else {
                return Err(Refusal::Said("this Nacre was made without the WebAssembly translator: nothing is stale"));
            };
            let mut after = list.clone();
            let gone = after.remove_stale(&current);
            (after, gone)
        } else {
            let found = list.find_digits(which);
            let [one] = found.as_slice() else {
                return Err(Refusal::Said(if found.is_empty() {
                    "no kept translation begins with those digits: translation list"
                } else {
                    "more than one kept translation begins with those digits: type more of them"
                }));
            };
            let mut after = list.clone();
            let entry = after.remove(one).ok_or(Refusal::Said("no kept translation begins with those digits: translation list"))?;
            (after, alloc::vec![entry])
        };
        self.unstopped()?;
        storage::replace_without_history(FILES, SHELLS, FILE, &after.write())?;
        if which == "all" {
            // Those nothing names too, which a power cut can leave.
            storage::discard_all(FILES, SHELLS, is_copy)?;
            return self.tr_say(format_args!("no translation is kept"));
        }
        for entry in &gone {
            let _ = storage::discard(FILES, SHELLS, &copy_of(&entry.wasm));
            self.tr_say(format_args!("{} is no longer kept; its next start translates it again", entry.name))?;
        }
        if which == "stale" && gone.is_empty() {
            self.tr_say(format_args!("no kept translation is stale"))?;
        }
        Ok(())
    }
}
