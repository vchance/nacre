//! `run tool.wasm`: a raw WebAssembly file, translated on its first start and the result kept (`docs/design-wasm-direct.md`).
//!
//! The order is the design's (section 2): every refusal that needs no work first; then the person's yes (the policy question, if there
//! is one, which `launch` asks before it calls [`Jobs::translation_of`]); then the store; then, on a miss, the translator, in the place the
//! job already has, with the **same object** the file was read into (read only) and one output object, and **no console**: its words
//! come back in the output object, and are cleaned here before they are said. What is started is the object that was checked and kept.
//!
//! The runner and the translator are files of `.nacre` (`wasm-run-<hash>`, `wasm-tr-<hash>`) named by their SHA-256, which this build's image holds
//! (`NACRE_WASM_RUNNER_SHA256`, `NACRE_WASM_TRANSLATE_SHA256`; way C of the design, section 7): only bytes with that hash are started. The
//! files are copied there by the shell from a stick that holds them (`wasm setup`, or by itself at the first need). A compiled
//! component (`.cwasm`) is not touched by any of this: it runs from `/bin/wasm-run` in every build, as it always did.

use alloc::format;
use alloc::string::{String, ToString};
use core::fmt::Write;

use console::shell::{At, Failure as Refusal, Launch};
use console::volume::name as volume_name;
use nacre_linker::list::{Hash, hash, hex, printable, unhex};
use nacre_linker::translations::{COPY_MOST, hint};
use user::link::shell::FILES;
use user::{clock, delete, derive, destroy, rights, wait_until};

use super::storage;
use user::mapping::Spot;

// The translator's output and a program file have the same header (the length), which `seal_component` maps after.
const _: () = assert!(nacre_start::OUTPUT_HEADER == storage::HEADER);
use super::volumes::{self, Place};
use super::{COMPONENT_LEAST, INPUT_MOST, Job, Jobs, LOOK_NS, Name, OUTPUT_AT, RunError, SETTLE_NS, Start, TOOL, ended, reclaim};

/// The most the translator is given, in MiB, where the shell has it free. Measured (`translate`'s own peak of heap): 24 MiB for 782 KiB of
/// input, 27 for 910 KiB, 49 for 1.6 MiB, 79 for 2.7 MiB of many small functions, 65 for the 3.5 MiB of jaq; and about 10 MiB more of --mem
/// than the peak. 192 covers the 4 MiB an input may be and the 8 MiB a translation may be.
const TRANSLATOR_MOST: usize = 192;
/// The smallest file the translator is first given room for a result of [`nacre_start::TRANSLATION_MOST`]: a result has been up to 2.2
/// times its file, so one under this has its result well inside an ordinary output's 4 MiB.
const LARGE_FROM: usize = 1 << 20;

/// What the image says of the runner and the translator: the SHA-256 of each, in digits, or nothing where this build was made without
/// them (a `.wasm` is then refused in words).
const RUNNER_SHA256: Option<&str> = option_env!("NACRE_WASM_RUNNER_SHA256");
const TRANSLATE_SHA256: Option<&str> = option_env!("NACRE_WASM_TRANSLATE_SHA256");

/// Whether `value` is 64 lower-case digits.
const fn well_formed(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 64 {
        return false;
    }
    let mut at = 0;
    while at < bytes.len() {
        if !matches!(bytes[at], b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
        at += 1;
    }
    true
}

// A value of the wrong form, or one of the two without the other, fails the build.
const _: () = match (RUNNER_SHA256, TRANSLATE_SHA256) {
    (None, None) => {}
    (Some(a), Some(b)) => assert!(well_formed(a) && well_formed(b), "NACRE_WASM_RUNNER_SHA256 and NACRE_WASM_TRANSLATE_SHA256 are 64 lower-case hex digits"),
    _ => panic!("NACRE_WASM_RUNNER_SHA256 and NACRE_WASM_TRANSLATE_SHA256 are both set, or both not"),
};

/// What the image says, in words a script can find (`scripts/laptop-stick.py` checks it against the files beside the image): `nacre-wasm:
/// none;`, or the two hashes. Each half is the digits it was made with and no other.
const MARK_NONE: &[u8] = b"nacre-wasm: none;";
const MARK_RUNNER: &[u8] = b"nacre-wasm: runner=";
const MARK_TRANSLATE: &[u8] = b"; translate=";
const MARK_LEN: usize = match (RUNNER_SHA256, TRANSLATE_SHA256) {
    (Some(_), Some(_)) => MARK_RUNNER.len() + 64 + MARK_TRANSLATE.len() + 64 + 1,
    _ => MARK_NONE.len(),
};

const fn put(into: &mut [u8], at: usize, from: &[u8]) -> usize {
    let mut n = 0;
    while n < from.len() {
        into[at + n] = from[n];
        n += 1;
    }
    at + from.len()
}

const fn mark() -> [u8; MARK_LEN] {
    let mut made = [0_u8; MARK_LEN];
    match (RUNNER_SHA256, TRANSLATE_SHA256) {
        (Some(runner), Some(translate)) => {
            let at = put(&mut made, 0, MARK_RUNNER);
            let at = put(&mut made, at, runner.as_bytes());
            let at = put(&mut made, at, MARK_TRANSLATE);
            let at = put(&mut made, at, translate.as_bytes());
            put(&mut made, at, b";");
        }
        _ => {
            put(&mut made, 0, MARK_NONE);
        }
    }
    made
}

#[used]
static WASM_MARK: [u8; MARK_LEN] = mark();

/// The runner's and the translator's hash, if this build has them.
pub(super) fn hashes() -> Option<(Hash, Hash)> {
    // Kept in the image, where the stick's check reads it.
    core::hint::black_box(&WASM_MARK);
    Some((unhex(RUNNER_SHA256?)?, unhex(TRANSLATE_SHA256?)?))
}

/// What a policy pins of a `.wasm`'s start in the place of the runner's hash (`policy.rs`, `remembered.rs`): one value that is made of the
/// hash of the runner and that of the translator of this image, with a fixed head and two fields of 32 bytes. A compiled component's entry holds
/// the hash of the file `/bin/wasm-run`, so the two kinds of entry are never equal, whatever the files are; and the value changes with either
/// tool. What is read from the pool was checked against those very hashes (`read_wasm_tool`).
/// (`nacre_linker::policies::wasm_pin`, which has the host tests.)
pub(super) fn pin() -> Option<Hash> {
    let (runner, translator) = hashes()?;
    Some(nacre_linker::policies::wasm_pin(&runner, &translator))
}

/// The files a `.wasm`'s start is made of, in the pool: the runner and the translator of this Nacre. No program may change them.
pub(super) fn tool_paths() -> alloc::vec::Vec<String> {
    match hashes() {
        Some((runner, translator)) => alloc::vec![runner_path(&runner), translator_path(&translator)],
        None => alloc::vec::Vec::new(),
    }
}

/// The folder that holds them: `.nacre` itself, in names of their own (`wasm-run-<hash>`, `wasm-tr-<hash>`: not `tr-`, which the kept translations sweep).
const DIR: &str = ".nacre";
const PREFIX: &str = "wasm-";
/// What they are called on a stick, beside `EFI`.
const RUNNER_ON_STICK: &str = "WASMRUN.BIN";
const TRANSLATE_ON_STICK: &str = "TRANSLAT.BIN";
/// The most a translation is given.
const GIVE_UP_NS: u64 = 600 * 1_000_000_000;
/// The most characters of what the translator said that are shown.
const SAID_MOST: usize = 500;
/// What is said where this build has no hashes.
const WITHOUT: &str = "this Nacre was made without the WebAssembly runner and translator, so it cannot translate a .wasm: compile it on another machine with nacre-wasm-compile and run the .cwasm it makes (a compiled component runs from /bin/wasm-run, as before)";

fn runner_path(hash: &Hash) -> String {
    format!("{DIR}/{PREFIX}run-{}", hex(hash))
}

fn translator_path(hash: &Hash) -> String {
    format!("{DIR}/{PREFIX}tr-{}", hex(hash))
}

/// A plain WebAssembly component that `run` is to translate: what the reading of it found.
pub(super) struct Plain {
    /// The SHA-256 of the file.
    pub wasm: Hash,
    /// The name shown of it.
    pub name: String,
    /// Its size.
    pub bytes: usize,
    /// The object it was read into: the input of the translator, read only.
    pub memory: u64,
    /// A component (WASI 0.3), else a core module (WASI 0.1): what a kept copy and the translation must be too.
    pub component: bool,
}

/// A stranger's words as they may be said: printable ASCII, and no more than [`SAID_MOST`] of it.
fn cleaned(bytes: &[u8]) -> String {
    let mut text: String = bytes.iter().take(SAID_MOST).map(|&b| if matches!(b, b' '..=b'~') { b as char } else { '?' }).collect();
    if bytes.len() > SAID_MOST {
        text.push_str(" ...");
    }
    text
}

/// Whether `bytes` is a compiled file of the kind of the source (`component`) that this runner takes.
fn fitted(bytes: &[u8], component: bool) -> bool {
    nacre_start::wasm::copy_is_of_kind(bytes, component)
}

/// How the wait for the translator ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Waited {
    Ended,
    Interrupted,
    GaveUp,
}

impl Jobs {
    /// Takes away, for good, the right of this shell to write a compiled program's object, and gives back a capability that can only read it. The
    /// runner runs the program where it lies (`deserialize_raw`): nobody may write it from the moment the runner starts to use it.
    ///
    /// `memory` is the object the shell made and filled, with its length word and then the file, mapped at `at`. It is consumed: the
    /// capability that can write it is deleted (and the writable mapping with it), on success and on failure alike, and what is returned is a
    /// capability of the same object with `READ` alone, which the caller deletes when the runner has started and which is mapped read only at `at`
    /// here. The translator, if there was one, has ended (`translate_now` waits for it), so no other holder of a right to write is left.
    ///
    /// Then the bytes are looked at again, through the mapping that cannot be written: they are a compiled component or module that fits, and, if
    /// `expected` says a digest (a program allowed its policy), they are the file that was allowed. The shell also asks for the right to write
    /// back, and must be refused (`stats` counts them).
    pub(super) fn seal_component(&mut self, memory: u64, at: Spot, bytes: usize, component: bool, expected: Option<Hash>) -> Result<u64, Refusal> {
        let through = derive(memory, rights::READ, 0);
        // The capability that writes is gone whatever follows, with the mapping that was made through it.
        let _ = delete(memory);
        let Ok(read) = through else {
            return Err(self.cannot(format_args!("the compiled program could not be sealed: it was not started")));
        };
        // Asked for, through the slot it was written through, and refused: that capability is gone, and the one that is left cannot give a right it lacks.
        match derive(memory, rights::READ | rights::WRITE, 0) {
            // What it shows: the old place is empty. Another error (a full table) is not a refusal and is not counted as one.
            Err(user::Error::NoCapability) => self.write_refused += 1,
            Err(_) => {
                let _ = delete(read);
                return Err(self.cannot(format_args!("the compiled program could not be sealed: it was not started")));
            }
            Ok(writer) => {
                let _ = delete(writer);
                let _ = delete(read);
                return Err(self.cannot(format_args!("the compiled program could not be sealed: a right to write it is still to be had, so it was not started")));
            }
        }
        if user::map(read, at.at(storage::HEADER + bytes)).is_err() {
            let _ = delete(read);
            return Err(self.cannot(format_args!("the compiled program could not be looked at again after it was sealed: it was not started")));
        }
        // SAFETY: the object is mapped at `at`, read only, and nobody can write it now: the shell's capability that could was deleted above.
        let again = unsafe { core::slice::from_raw_parts((at.here() + storage::HEADER) as *const u8, bytes) };
        let same = expected.is_none_or(|digest| hash(again) == digest);
        if !same || !fitted(again, component) {
            let _ = delete(read);
            return Err(self.cannot(format_args!(
                "the compiled program is not what it was when it was read: it has changed, or is not whole: it was not started (`policy allow` it again, or `run --bare`)"
            )));
        }
        self.sealed += 1;
        Ok(read)
    }

    fn wr_say(&mut self, line: core::fmt::Arguments<'_>) -> Result<(), Refusal> {
        writeln!(self, "{line}").map_err(|_| Refusal::Print)
    }

    /// The refusals of a plain component that need no work: what `--input`, `--output`, `--lib`, the build, the size and the memory say.
    /// `pages` is what the run has, which is made the least that runs a component where `--mem` said nothing.
    pub(super) fn plain_first(&mut self, launch: &Launch<'_>, image: &[u8], memory: u64, pages: &mut usize, component: bool) -> Result<Plain, Refusal> {
        if launch.input.is_some() || launch.output.is_some() {
            return Err(self.cannot(format_args!(
                "--input and --output are for programs that are native code: a WebAssembly program is given its files with --read and --write"
            )));
        }
        if launch.libs[0].is_some() {
            return Err(self.cannot(format_args!("a WebAssembly program has no shared libraries: leave out --lib")));
        }
        // A build without the hashes does not translate, as before: the words of old, which say what to do instead.
        if hashes().is_none() {
            return Err(self.cannot(format_args!("{}", if component { nacre_start::wasm::PLAIN } else { nacre_start::wasm::PLAIN_MODULE })));
        }
        // A core module that is a library has no program in it: said before anything is translated or kept.
        if !component && nacre_start::wasm::module_exports_start(image) == Some(false) {
            return Err(self.cannot(format_args!("{}", nacre_start::wasm::MODULE_WITHOUT_START)));
        }
        if image.len() > INPUT_MOST {
            return Err(self.cannot(format_args!(
                "this WebAssembly file is {} bytes: the translator takes 4 MiB at most (and makes {} MiB at most): compile it on another machine with nacre-wasm-compile, and run the .cwasm, which the runner takes up to 8 MiB",
                image.len(),
                COPY_MOST >> 20
            )));
        }
        if launch.mem.is_none() {
            *pages = COMPONENT_LEAST / 4096;
        }
        if *pages < COMPONENT_LEAST / 4096 {
            let how = if self.showing.is_some() { "put memory = \"8MiB\" or more under [limits] in the policy" } else { "give it --mem 8M or more" };
            return Err(self.cannot(format_args!(
                "a WebAssembly program needs more memory than this run has ({} KiB): {how} (the runner, its stacks and its heap do not fit in less; a larger program needs more)",
                *pages * 4
            )));
        }
        // A memory the shell cannot give is said before the file is translated, not after: the run would end in this.
        if !super::room_for(0, *pages) {
            return Err(self.cannot(format_args!("no room to start it with that memory{}", super::free_now())));
        }
        let name = hint(At::typed(launch.program).path.rsplit('/').next().unwrap_or("?"));
        Ok(Plain { wasm: hash(image), name, bytes: image.len(), memory, component })
    }

    /// The runner (`runner`) or the translator of this Nacre, read whole from `.nacre` into `at`, and hashed: only bytes with the
    /// hash the image holds are given. One that is not there is looked for on the sticks that are in, once.
    pub(super) fn read_wasm_tool(&mut self, at: user::mapping::Spot, runner: bool) -> Result<storage::ProgramFile, Refusal> {
        let Some((run, translate)) = hashes() else {
            return Err(self.cannot(format_args!("{WITHOUT}")));
        };
        let (want, path, what) = if runner { (run, runner_path(&run), "runner") } else { (translate, translator_path(&translate), "translator") };
        self.files_there()?;
        let mut fetched = false;
        loop {
            match storage::read_program(&path, FILES, self.interrupt, at) {
                Ok(file) => {
                    // SAFETY: `read_program` left `bytes` bytes mapped at `at` after the length, which nothing writes until the capability is deleted.
                    let bytes = unsafe { core::slice::from_raw_parts((at.here() + storage::HEADER) as *const u8, file.bytes) };
                    let found = hash(bytes);
                    // Not `runner_read`: that is `/bin/wasm-run`'s, and what is said of it is not changed by this one.
                    if found == want {
                        return Ok(file);
                    }
                    let _ = delete(file.memory);
                    return Err(self.cannot(format_args!(
                        "{path} is not the {what} this Nacre was made with (SHA-256 {}, not {}): put in the stick it was made with and type `wasm setup`",
                        &hex(&found)[..8],
                        &hex(&want)[..8]
                    )));
                }
                Err(Refusal::Said(why)) if why == storage::NOT_THERE && !fetched => {
                    fetched = true;
                    if self.setup_from_sticks(false)? == 0 {
                        return Err(self.cannot(format_args!(
                            "a WebAssembly file needs the {what} of this Nacre ({}...), which is not here: put in the stick it was made with (an ordinary FAT32 stick with WASMRUN.BIN and TRANSLAT.BIN beside the EFI folder; not the boot .img) and run it again",
                            &hex(&want)[..8]
                        )));
                    }
                }
                Err(Refusal::Said(why)) if why == storage::NOT_THERE => {
                    return Err(self.cannot(format_args!("the {what} of this Nacre could not be put in place: `wasm setup`")));
                }
                Err(other) => return Err(other),
            }
        }
    }

    /// Whether the file at `path` is there with the bytes that hash to `want`.
    fn tool_there(&mut self, path: &str, want: &Hash) -> bool {
        match storage::read_program(path, FILES, self.interrupt, TOOL) {
            Ok(file) => {
                // SAFETY: as in `read_wasm_tool`.
                let bytes = unsafe { core::slice::from_raw_parts((TOOL.here() + storage::HEADER) as *const u8, file.bytes) };
                let right = hash(bytes) == *want;
                let _ = delete(file.memory);
                right
            }
            Err(_) => false,
        }
    }

    /// Copies the runner and the translator from a stick to `.nacre`, each only if its bytes have the image's hash; with `force`
    /// also those that are there. The number of files put. Says one line for each.
    fn setup_from_sticks(&mut self, force: bool) -> Result<usize, Refusal> {
        let Some((runner, translator)) = hashes() else {
            return Err(self.cannot(format_args!("{WITHOUT}")));
        };
        let (sources, interrupt) = (self.sources(), self.interrupt);
        let known = volumes::plugged(sources, interrupt)?;
        let mut put = 0;
        for (on_stick, path, want, what) in
            [(RUNNER_ON_STICK, runner_path(&runner), runner, "runner"), (TRANSLATE_ON_STICK, translator_path(&translator), translator, "translator")]
        {
            if !force && self.tool_there(&path, &want) {
                continue;
            }
            // The pool is first among the volumes when there is one; a stick is any other.
            for at in 0..known.len() {
                let Some(typed) = volume_name(&known, at).map(|name| name.to_string()) else { continue };
                let Ok(Place::Stick { called, session }) = self.place(&typed, on_stick) else { continue };
                let Ok(file) = super::stick::read_program(session, on_stick, interrupt, TOOL, self) else { continue };
                // SAFETY: the file was just read at `TOOL`, `bytes` bytes after the length, which nothing writes until it is deleted below.
                let bytes = unsafe { core::slice::from_raw_parts((TOOL.here() + storage::HEADER) as *const u8, file.bytes) };
                let right = hash(bytes) == want;
                let done = if right { storage::replace_without_history(FILES, DIR, path.rsplit('/').next().unwrap_or(""), bytes) } else { Ok(()) };
                let _ = delete(file.memory);
                if !right {
                    self.wr_say(format_args!("{called}: {on_stick} is not the {what} of this Nacre (its SHA-256 is not the one this image holds): not copied"))?;
                    continue;
                }
                // A pool that takes no writes (an NVMe drive that this build cannot write) cannot hold them: nothing starts, and that is said.
                if let Err(Refusal::Said("the file system takes no writes")) = &done {
                    return Err(self.cannot(format_args!(
                        "the runner and translator cannot be copied: the file system takes no writes here (a pool on an NVMe drive needs the stick that writes it)"
                    )));
                }
                done?;
                self.wr_say(format_args!("the {what} of this Nacre ({}...) is copied from {called} to {DIR}", &hex(&want)[..8]))?;
                put += 1;
                break;
            }
        }
        if put > 0 {
            // Only the files of this Nacre are kept: those of another are of no use (their hash is not the image's).
            let keep = [runner_path(&runner), translator_path(&translator)];
            // A copy that a power cut left half written is `.incoming-` and the name: it goes too, as in the other sweeps.
            let ours = |name: &str| {
                let name = name.strip_prefix(".incoming-").unwrap_or(name);
                name.starts_with("wasm-run-") || name.starts_with("wasm-tr-")
            };
            let _ = storage::discard_where(FILES, DIR, &|name| ours(name) && !keep.iter().any(|path| path.ends_with(name)));
        }
        Ok(put)
    }

    /// `wasm setup`.
    pub(super) fn wasm_setup(&mut self) -> Result<(), Refusal> {
        self.files_there()?;
        let put = self.setup_from_sticks(true)?;
        if put == 1 {
            self.wr_say(format_args!("only one of the two files was found: the other is not on a stick that is in (WASMRUN.BIN and TRANSLAT.BIN, both beside EFI), or is not the one of this Nacre"))?;
        }
        if put == 0 {
            return Err(self.cannot(format_args!(
                "no stick that is in holds the runner and translator of this Nacre: put in the stick it was made with (an ordinary FAT32 stick with WASMRUN.BIN and TRANSLAT.BIN beside EFI; the boot .img does not hold them)"
            )));
        }
        Ok(())
    }

    /// The object that holds the compiled component of `plain`, and whether it was made just now. Nothing is done before this is asked
    /// for: the refusals and the person's yes are behind it. A whole copy that was kept is taken, else the file is translated and the
    /// result kept where that can be.
    pub(super) fn translation_of(&mut self, plain: &Plain, place: usize) -> Result<(u64, usize, bool), Refusal> {
        let Some((_, translator)) = hashes() else { return Err(self.cannot(format_args!("{WITHOUT}"))) };
        let name = printable(&plain.name);
        // An unreadable list is said once, and nothing is kept into it (`translation remove all`).
        let mut keep = true;
        match self.load_translations()? {
            Some(list) => {
                if let Some(entry) = list.find(&plain.wasm, &translator).cloned() {
                    // The copy is read into the object the runner is given, and looked at there: the bytes that were checked are the bytes that
                    // start, and the heap is not touched by them.
                    match self.translation_copy(&entry)? {
                        Some(file) => {
                            // SAFETY: `translation_copy` left `bytes` bytes mapped at `OUTPUT_AT` after the length, which nothing writes.
                            let bytes = unsafe { core::slice::from_raw_parts((OUTPUT_AT.here() + storage::HEADER) as *const u8, file.bytes) };
                            if fitted(bytes, plain.component) {
                                // A Ctrl-C typed while the copy was read stops the start: it would be lost when the watch ends.
                                if let Err(stopped) = self.unstopped() {
                                    let _ = delete(file.memory);
                                    return Err(stopped);
                                }
                                return Ok((file.memory, file.bytes, false));
                            }
                            let _ = delete(file.memory);
                            self.wr_say(format_args!("{name}: its kept translation is not whole: translating it again"))?
                        }
                        None => self.wr_say(format_args!("{name}: its kept translation is not whole: translating it again"))?,
                    }
                }
            }
            None => {
                keep = false;
                self.wr_say(format_args!("{name}: the list of kept translations cannot be read: the result is not kept (translation remove all)"))?;
            }
        }
        let (made, length) = self.translate_now(plain, place, &translator, keep)?;
        // A Ctrl-C typed while the result was kept stops the start too.
        if let Err(stopped) = self.unstopped() {
            let _ = delete(made);
            return Err(stopped);
        }
        Ok((made, length, true))
    }

    /// A new output object for the translator: room for `holds` bytes and its length word, which holds the object's whole size, so that
    /// a translator that put nothing is told from one that did.
    fn translation_output(&mut self, holds: usize) -> Option<u64> {
        let bytes = nacre_start::OUTPUT_HEADER + holds;
        let memory = user::allocate(bytes.div_ceil(4096)).ok()?;
        let Ok(through) = derive(memory, rights::READ | rights::WRITE, 0) else {
            let _ = delete(memory);
            return None;
        };
        let mapped = user::map(through, OUTPUT_AT.at(bytes));
        if mapped.is_ok() {
            // SAFETY: the object is mapped writable at `OUTPUT_AT`, where nothing else of this program's is, and is at least 8 bytes.
            unsafe { (OUTPUT_AT.here() as *mut u64).write((bytes as u64).to_le()) };
        }
        // The mapping goes with the capability it was made through.
        let _ = delete(through);
        if mapped.is_err() {
            let _ = delete(memory);
            return None;
        }
        Some(memory)
    }

    /// The translation, done now, in this job's place: the object of the compiled file. Nothing is kept unless `keep`.
    fn translate_now(&mut self, plain: &Plain, place: usize, translator: &Hash, keep: bool) -> Result<(u64, usize), Refusal> {
        let name = printable(&plain.name);
        // The translator is never given less than 24 MiB for a small file and 48 for another (below).
        let floor: usize = if plain.bytes < 256 << 10 { 24 } else { 48 };
        // A shell that has not that much in all cannot translate, whatever runs: said before anything is read.
        let all = super::pool() >> 8;
        if all < floor {
            return Err(self.cannot(format_args!(
                "{name}: this computer has too little memory to translate it: the shell has {all} MiB for programs, and translating needs {floor} MiB or more; nothing was kept"
            )));
        }
        let tool = self.read_wasm_tool(TOOL, false)?;
        // SAFETY: `read_wasm_tool` left `bytes` bytes mapped at `TOOL` after the length, which nothing writes until the capability is deleted.
        let image = unsafe { core::slice::from_raw_parts((TOOL.here() + storage::HEADER) as *const u8, tool.bytes) };
        self.wr_say(format_args!(
            "{name}: first start of this file: translating it ({} KiB) and keeping the result; a few seconds, Ctrl-C stops it",
            plain.bytes.div_ceil(1024)
        ))?;
        let began = clock();
        // Room for the most a translation is for a file that may need it, where that leaves the translator its least and the shell 2 MiB;
        // else the room of any output. A file that then has too little memory is translated again with that room, and so with all that it
        // had before a translation could be larger: what a computer could translate it still can.
        let enough = (nacre_start::TRANSLATION_MOST >> 12) + ((floor + 2) << 8);
        let large = plain.bytes >= LARGE_FROM && super::free_pages() >= enough;
        let mut holds = if large { nacre_start::TRANSLATION_MOST } else { nacre_start::OUTPUT_MOST };
        let (output, code) = loop {
            let Some(output) = self.translation_output(holds) else {
                let _ = delete(tool.memory);
                return Err(self.cannot(format_args!("{name}: no room for the translator's output ({} MiB, from the shell's own memory)", holds >> 20)));
            };
            // What the shell has free, less 2 MiB for itself, and TRANSLATOR_MOST at the most; never less than the floor above, which is what
            // a shell of 64 MiB gives. The budget is taken whole while it runs: where under 194 MiB are free, only 2 are left for anything
            // else paid from the shell, which waits for the translator.
            let mebibytes = (super::free_pages() >> 8).saturating_sub(2).min(TRANSLATOR_MOST).max(floor);
            let pages = mebibytes << 8;
            let files = [("input", plain.memory)];
            let arguments: [&[u8]; 1] = [b"translate"];
            let label = format!("{name} (translating)");
            let started = self.take_on(&Start {
                name: Name::new(&label),
                image,
                index: abi::boot::MAX_IMAGES + place,
                pages,
                arguments: Some(&arguments),
                place,
                said: None,
                files: &files,
                libraries: &[],
                library_paths: &[],
                needing: None,
                folders: None,
                on_stick: None,
                asked: pages,
                component: false,
                output: Some(output),
                console: false,
                window: false,
            });
            let number = match started {
                Ok(number) => number,
                Err(error) => {
                    let _ = delete(output);
                    let _ = delete(tool.memory);
                    return Err(match error {
                        RunError::NoRoom => self.cannot(format_args!(
                            "{name}: no memory for the translator now ({mebibytes} MiB beside the shell's own): end a program (`list`) or wait for one to end"
                        )),
                        _ => self.cannot(format_args!("{name}: the translator could not be started")),
                    });
                }
            };
            let Some(job) = self.find(number) else {
                let _ = delete(output);
                let _ = delete(tool.memory);
                return Err(self.cannot(format_args!("{name}: the translator ended at its start")));
            };
            let waited = self.wait_for(&job);
            let code = Self::exit_code(&job, place);
            self.finish_job(job, place);
            match waited {
                Waited::Ended => {}
                Waited::Interrupted => {
                    let _ = delete(output);
                    let _ = delete(tool.memory);
                    self.wr_say(format_args!("{name}: translation stopped; nothing was kept"))?;
                    return Err(Refusal::Reported);
                }
                Waited::GaveUp => {
                    let _ = delete(output);
                    let _ = delete(tool.memory);
                    return Err(self.cannot(format_args!("{name}: gave up after 10 minutes; nothing was kept")));
                }
            }
            // 3: the translator had too little memory.
            if code == Some(3) && holds > nacre_start::OUTPUT_MOST {
                let _ = delete(output);
                holds = nacre_start::OUTPUT_MOST;
                self.wr_say(format_args!("{name}: too little memory beside room for a large result: trying again with room for {} MiB", holds >> 20))?;
                continue;
            }
            break (output, code);
        };
        // The translator's domain is gone: its output is the shell's alone.
        let _ = delete(tool.memory);
        let secs = (clock().saturating_sub(began) / 1_000_000_000) as u32;
        // Read through a capability of its own, read only, so that the mapping goes with it.
        let object = nacre_start::OUTPUT_HEADER + holds;
        let Ok(through) = derive(output, rights::READ, 0) else {
            let _ = delete(output);
            return Err(self.cannot(format_args!("{name}: its output could not be read")));
        };
        let mut made_length = 0usize;
        let checked = if user::map(through, OUTPUT_AT.at(object)).is_ok() {
            // SAFETY: the object is mapped at `OUTPUT_AT`, at least 8 bytes of it, and this is the one read of the length.
            let length = u64::from_le(unsafe { core::ptr::read_volatile(OUTPUT_AT.here() as *const u64) });
            // A length that is not one (the word as the shell left it, or more than an output holds) is no words and no result.
            let length = if length > holds as u64 { 0 } else { length as usize };
            made_length = length;
            // SAFETY: the object is mapped there, `length` bytes after its length word, and the translator's domain has ended.
            let bytes = unsafe { core::slice::from_raw_parts((OUTPUT_AT.here() + nacre_start::OUTPUT_HEADER) as *const u8, length) };
            self.checked_translation(plain, translator, code, bytes, secs, keep, &name)
        } else {
            Err(self.cannot(format_args!("{name}: its output could not be read (no room to map it)")))
        };
        let _ = delete(through);
        match checked {
            Ok(()) => Ok((output, made_length)),
            Err(refusal) => {
                let _ = delete(output);
                Err(refusal)
            }
        }
    }

    /// What the translator gave, looked at: words if it failed, else a compiled component for this runner, which is kept.
    #[allow(clippy::too_many_arguments)]
    fn checked_translation(&mut self, plain: &Plain, translator: &Hash, code: Option<u32>, bytes: &[u8], secs: u32, keep: bool, name: &str) -> Result<(), Refusal> {
        if code != Some(0) {
            let text = cleaned(bytes);
            return Err(match code {
                Some(3) => self.cannot(format_args!("{name}: too big to translate with the memory this shell has (it was given what is free, {TRANSLATOR_MOST} MiB at the most; the larger the file, the more it needs): {text}")),
                Some(2) if !text.is_empty() => self.cannot(format_args!("{name}: cannot be translated: {text}")),
                Some(2) => self.cannot(format_args!("{name}: cannot be translated (the translator gave no reason)")),
                Some(other) => self.cannot(format_args!("{name}: the translator ended with code {other}: nothing was kept")),
                None => self.cannot(format_args!("{name}: the translator ended without an answer (it faulted, or was ended): nothing was kept")),
            });
        }
        if bytes.is_empty() {
            return Err(self.cannot(format_args!("{name}: the translator said it was done and put no result in its output: nothing was kept")));
        }
        // What it made is checked as the runner's own file is: a compiled component, for this Wasmtime and this processor.
        match nacre_start::wasm::classify(bytes) {
            nacre_start::wasm::File::Compiled(made) if made.component == plain.component => {
                if let Err(why) = made.fits() {
                    return Err(self.cannot(format_args!("{name}: the translation does not fit this runner: {}", cleaned(format!("{why}").as_bytes()))));
                }
            }
            _ => return Err(self.cannot(format_args!("{name}: what the translator made is not a compiled WebAssembly {}: nothing was kept", if plain.component { "component" } else { "module" }))),
        }
        if bytes.len() > COPY_MOST as usize {
            return Err(self.cannot(format_args!("{name}: the translation is over {} MiB, which is the most this machine makes and keeps: nothing was kept", COPY_MOST >> 20)));
        }
        if !keep {
            return Ok(());
        }
        match self.keep_translation(plain.wasm, *translator, bytes, secs, &plain.name) {
            Ok(()) => self.wr_say(format_args!("{name}: translated in {secs} s and kept ({} KiB)", bytes.len().div_ceil(1024))),
            // Ctrl-C while it was kept: the person stopped it, and it does not start.
            Err(Refusal::Said(why)) if why == "interrupted" => Err(Refusal::Said(why)),
            // Not kept is not a refusal: it runs, and is translated again the next time.
            Err(Refusal::Said(why @ storage::UNCERTAIN)) => self.wr_say(format_args!("{name}: translated in {secs} s; it may or may not be kept: {why}")),
            Err(Refusal::Said(why)) => self.wr_say(format_args!("{name}: translated in {secs} s; not kept: {why}; it will be translated again at the next start")),
            Err(_) => self.wr_say(format_args!("{name}: translated in {secs} s; not kept; it will be translated again at the next start")),
        }
    }

    /// Waits for the job, listening to Ctrl-C and the clock; what it took comes back if it did not end.
    fn wait_for(&mut self, job: &Job) -> Waited {
        let until = clock().saturating_add(GIVE_UP_NS);
        let waited = loop {
            if ended(job.domain) {
                break Waited::Ended;
            }
            if clock() >= until {
                break Waited::GaveUp;
            }
            match wait_until(self.interrupt, 0, clock() + LOOK_NS) {
                Ok(_) => break Waited::Interrupted,
                Err(user::Error::TimedOut) => {}
                Err(_) => break Waited::Interrupted,
            }
        };
        if waited != Waited::Ended {
            let _ = destroy(job.budget);
            let settle = clock() + SETTLE_NS;
            while !ended(job.domain) && clock() < settle {
                let _ = wait_until(self.interrupt, 0, clock() + LOOK_NS);
            }
        }
        waited
    }

    /// Takes the translator's job off its place with what it held: the place is the run's again, and the job's number is not used up.
    fn finish_job(&mut self, job: Job, place: usize) {
        if let Some(page) = job.status {
            let _ = delete(page);
        }
        if let Err(error) = reclaim(job) {
            user::println!("shell: WRONG, could not reclaim {}: {error:?}", job.name.text());
        }
        self.jobs[place] = None;
        self.ended += 1;
        if self.number == job.number {
            self.number -= 1;
        }
        self.handed.retain(|(number, _)| *number != job.number);
    }
}
