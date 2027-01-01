//! `run tool.wasm`: a raw WebAssembly file, translated on its first start and the result kept (`docs/design-wasm-direct.md`).
//!
//! The order is the design's (section 2): every refusal that needs no work first; then the person's yes (a policy's question, if there is
//! one: `launch_file` asks it before it comes here); then the store; then, on a miss, the translator, in the place the job already has, with
//! the **same object** the file was read into (read only) and one output object, and **no console**; its words come back in the output
//! object and are cleaned here before they are said. What is started is the object that was checked and kept.
//!
//! The runner and the translator are files of `.nacre/wasm/`, named by their SHA-256, which this build's image holds
//! (`NACRE_WASM_RUNNER_SHA256`, `NACRE_WASM_TRANSLATE_SHA256`, way C of the design, section 7): only bytes with that hash are started,
//! and the files are copied there by the shell from a stick that holds them (`wasm install`, or by itself at the first need).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use console::shell::{ERROR, Failure as Refusal, Launch, PLAIN, SHELLS, WasmCommand};
use console::volume::name as volume_name;
use nacre_linker::list::{Hash, hash, hex, printable, unhex};
use nacre_linker::translations::{COPY_MOST, hint};
use user::link::shell::FILES;
use user::rights;
use user::{clock, delete, derive, destroy, wait_until};

use super::storage;
use super::volumes::{self, Place};
use super::{COMPONENT_LEAST, INPUT_MOST, Job, Jobs, LOOK_NS, Name, OUTPUT_AT, RunError, Spot, Start, TOOL, ended, reclaim};

/// What the image says of the runner and the translator: the SHA-256 of each, in digits, or nothing where this build was made without
/// them (a `.wasm` is then refused in words, and a compiled component runs from `/bin/wasm-run` as it always did).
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
const _: () = {
    match (RUNNER_SHA256, TRANSLATE_SHA256) {
        (None, None) => {}
        (Some(a), Some(b)) => assert!(well_formed(a) && well_formed(b), "NACRE_WASM_RUNNER_SHA256 and NACRE_WASM_TRANSLATE_SHA256 are 64 lower-case hex digits"),
        _ => panic!("NACRE_WASM_RUNNER_SHA256 and NACRE_WASM_TRANSLATE_SHA256 are both set or both not"),
    }
};

/// The runner's and the translator's hash, if this build has them.
pub(super) fn wanted() -> Option<(Hash, Hash)> {
    Some((unhex(RUNNER_SHA256?)?, unhex(TRANSLATE_SHA256?)?))
}

/// The folder of `.nacre` that holds them.
const DIR: &str = ".nacre/wasm";
/// What they are called on a stick, beside `EFI`.
const RUNNER_ON_STICK: &str = "WASMRUN.BIN";
const TRANSLATE_ON_STICK: &str = "TRANSLAT.BIN";
/// The most seconds a translation is given.
const GIVE_UP_NS: u64 = 600 * 1_000_000_000;
/// The most characters of what the translator said that are shown.
const SAID_MOST: usize = 500;

/// The path of the runner of this image, in the pool.
pub(super) fn runner_path(hash: &Hash) -> String {
    format!("{DIR}/run-{}", hex(hash))
}

fn translator_path(hash: &Hash) -> String {
    format!("{DIR}/tr-{}", hex(hash))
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
}

/// `text` as said of a stranger's words: printable ASCII and no more than [`SAID_MOST`] of it.
fn cleaned(bytes: &[u8]) -> String {
    let mut text: String = bytes.iter().take(SAID_MOST).map(|&b| if matches!(b, b' '..=b'~') { b as char } else { '?' }).collect();
    if bytes.len() > SAID_MOST {
        text.push_str(" ...");
    }
    text
}

impl Jobs {
    fn wr_say(&mut self, line: core::fmt::Arguments<'_>) -> Result<(), Refusal> {
        writeln!(self, "{line}").map_err(|_| Refusal::Print)
    }

    /// The refusals of a plain component that need no work, before the runner is read: what `--input`, `--output`, `--lib`, the build and
    /// the size say. `pages` is what the run has: a component has the least that runs one unless `--mem` says more.
    pub(super) fn plain_first(&mut self, launch: &Launch<'_>, image: &[u8], memory: u64, pages: &mut usize) -> Result<Plain, Refusal> {
        if launch.input.is_some() || launch.output.is_some() {
            return Err(self.cannot(format_args!(
                "--input and --output are for programs that are native code: a WebAssembly component is given its files with --read and --write"
            )));
        }
        if launch.libs[0].is_some() {
            return Err(self.cannot(format_args!("a WebAssembly component has no shared libraries: leave out --lib")));
        }
        if wanted().is_none() {
            return Err(self.cannot(format_args!(
                "this Nacre was made without the WebAssembly runner and translator, so it cannot translate a .wasm: compile it on another machine with nacre-wasm-compile and run the .cwasm it makes (a compiled component runs from /bin/wasm-run in this build, as before)"
            )));
        }
        if image.len() > INPUT_MOST {
            return Err(self.cannot(format_args!(
                "this WebAssembly file is {} bytes: the translator takes 4 MiB at most (and a result of 4 MiB at most): compile it on another machine with nacre-wasm-compile",
                image.len()
            )));
        }
        // A plain component has the run's memory as a compiled one has: the least that runs one, unless `--mem` says more.
        if launch.mem.is_none() {
            *pages = COMPONENT_LEAST / 4096;
        }
        if *pages < COMPONENT_LEAST / 4096 {
            let how = if self.showing.is_some() { "put memory = \"8MiB\" or more under [limits] in the policy" } else { "give it --mem 8M or more" };
            return Err(self.cannot(format_args!(
                "a WebAssembly component needs more memory than this run has ({} KiB): {how} (the runner, its stacks and its heap do not fit in less; a larger component needs more)",
                *pages * 4
            )));
        }
        let name = hint(At::typed(launch.program).path.rsplit('/').next().unwrap_or("?"));
        Ok(Plain { wasm: hash(image), name, bytes: image.len(), memory })
    }

    /// The object that holds the compiled component of `plain`, read only for whoever it is given to, and whether it was made just now.
    /// Nothing is done before this is asked for: the refusals and the person's yes are behind it.
    pub(super) fn translation_of(&mut self, plain: &Plain, place: usize) -> Result<(u64, bool), Refusal> {
        self.attended(|shell| shell.translation_watched_of(plain, place))
    }

    fn translation_watched_of(&mut self, plain: &Plain, place: usize) -> Result<(u64, bool), Refusal> {
        let Some((_, translator)) = wanted() else { return Err(Refusal::Said("no translator in this build")) };
        // The list. One that cannot be read is said once, and nothing is kept into it (`translation remove all`).
        let listed = self.load_translations()?;
        let mut keep = true;
        match &listed {
            Some(list) => {
                if let Some(entry) = list.find(&plain.wasm, &translator).cloned() {
                    match self.translation_copy(&entry)? {
                        Some(bytes) if matches!(nacre_start::wasm::classify(&bytes), nacre_start::wasm::File::Compiled(made) if made.fits().is_ok()) => {
                            let file = storage::handed(bytes.len(), OUTPUT_AT, |into| {
                                into.copy_from_slice(&bytes);
                                Ok(())
                            })?;
                            return Ok((file.memory, false));
                        }
                        _ => self.wr_say(format_args!("{}: its kept translation is not whole: translating it again", printable(&plain.name)))?,
                    }
                }
            }
            None => {
                keep = false;
                self.wr_say(format_args!("{}: the list of kept translations cannot be read: the result is not kept (translation remove all)", printable(&plain.name)))?;
            }
        }
        self.translate_now(plain, place, &translator, keep).map(|memory| (memory, true))
    }

    /// The translator's bytes, read from `.nacre/wasm/` and hashed: only the file of the image's hash. Fetched from a stick first if it is not there.
    fn read_tool(&mut self, path: &str, want: &Hash, what: &str) -> Result<storage::ProgramFile, Refusal> {
        self.files_there()?;
        let interrupt = self.interrupt;
        let mut tried = false;
        loop {
            match storage::read_program(path, FILES, interrupt, TOOL) {
                Ok(file) => {
                    // SAFETY: `read_program` left `bytes` bytes mapped there after the length, which nothing writes until the capability is deleted.
                    let bytes = unsafe { core::slice::from_raw_parts((TOOL.here() + storage::HEADER) as *const u8, file.bytes) };
                    if hash(bytes) == *want {
                        return Ok(file);
                    }
                    let _ = delete(file.memory);
                    return Err(self.cannot(format_args!("{path} is not the {what} this Nacre was made with: put the stick it was made with in and type `wasm install`")));
                }
                Err(Refusal::Said(why)) if why == storage::NOT_THERE && !tried => {
                    tried = true;
                    if self.install_from_sticks(false)? == 0 {
                        return Err(self.cannot(format_args!(
                            "a WebAssembly file needs the runner and translator of this Nacre ({}...): put the stick it was made with in, and run it again (the folder copied to an ordinary FAT32 stick, with WASMRUN.BIN and TRANSLAT.BIN beside EFI)",
                            &hex(want)[..8]
                        )));
                    }
                }
                Err(Refusal::Said(why)) if why == storage::NOT_THERE => {
                    return Err(self.cannot(format_args!("the {what} of this Nacre is not on a stick that is in: put the stick it was made with in")));
                }
                Err(other) => return Err(other),
            }
        }
    }

    /// Copies the runner and the translator from a stick to `.nacre/wasm/`, each only if its bytes have the image's hash; with `force` also the
    /// ones that are there. The number of files put. Says one line for each.
    fn install_from_sticks(&mut self, force: bool) -> Result<usize, Refusal> {
        let Some((runner, translator)) = wanted() else {
            return Err(self.cannot(format_args!("this Nacre was made without the WebAssembly runner and translator: there is nothing to install")));
        };
        let (sources, interrupt) = (self.sources(), self.interrupt);
        let known = volumes::plugged(sources, interrupt).unwrap_or_default();
        let mut put = 0;
        for (on_stick, path, want, what) in
            [(RUNNER_ON_STICK, runner_path(&runner), runner, "runner"), (TRANSLATE_ON_STICK, translator_path(&translator), translator, "translator")]
        {
            if !force && self.is_there(&path)? {
                continue;
            }
            // The pool is first among the volumes; every other is a stick.
            for at in 1..known.len() {
                let Some(called) = volume_name(&known, at).map(|name| alloc::string::ToString::to_string(&name)) else { continue };
                let Ok(Place::Stick { called, session }) = self.place(&called, on_stick) else { continue };
                let Ok(file) = super::stick::read_program(session, on_stick, interrupt, TOOL, self) else { continue };
                // SAFETY: the file was just read there, `bytes` bytes after the length, which nothing writes until it is deleted below.
                let bytes = unsafe { core::slice::from_raw_parts((TOOL.here() + storage::HEADER) as *const u8, file.bytes) };
                let right = hash(bytes) == want;
                let done = if right { storage::replace_without_history(FILES, DIR, path.rsplit('/').next().unwrap_or(""), bytes) } else { Ok(()) };
                let _ = delete(file.memory);
                if !right {
                    self.wr_say(format_args!("{called}:{on_stick} is not the {what} of this Nacre (its SHA-256 is not the one this image holds): not copied"))?;
                    continue;
                }
                done?;
                self.wr_say(format_args!("the {what} of this Nacre ({}...) is copied from {called} to {DIR}", &hex(&want)[..8]))?;
                put += 1;
                break;
            }
        }
        if put > 0 {
            // Others of an older Nacre are of no use.
            let keep = [runner_path(&runner), translator_path(&translator)];
            let _ = storage::discard_where(FILES, DIR, &|name| (name.starts_with("run-") || name.starts_with("tr-")) && !keep.iter().any(|path| path.ends_with(name)));
        }
        Ok(put)
    }

    fn is_there(&mut self, path: &str) -> Result<bool, Refusal> {
        // Only whether it is there: a file of the size a translator is would be read whole to ask it otherwise.
        match storage::target(FILES, path, 0) {
            Ok(there) => Ok(there),
            Err(Refusal::Said(_)) => Ok(false),
            Err(other) => Err(other),
        }
    }

    /// `wasm install`.
    pub(super) fn wasm_watched(&mut self, command: WasmCommand) -> Result<(), Refusal> {
        match command {
            WasmCommand::Install => {
                self.files_there()?;
                let put = self.install_from_sticks(true)?;
                if put == 0 {
                    return Err(self.cannot(format_args!(
                        "no stick that is in holds the runner and translator of this Nacre: put the stick it was made with in (WASMRUN.BIN and TRANSLAT.BIN beside EFI)"
                    )));
                }
                Ok(())
            }
        }
    }

    /// A new output object of the translator: 4 MiB and its length word, which it is told is the room it has.
    fn translation_output(&mut self) -> Option<u64> {
        let bytes = nacre_start::OUTPUT_HEADER + nacre_start::OUTPUT_MOST;
        let memory = user::allocate(bytes.div_ceil(4096)).ok()?;
        if user::map(memory, OUTPUT_AT.at(bytes)).is_err() {
            let _ = delete(memory);
            return None;
        }
        // SAFETY: the object is mapped writable there, and nothing else touches it before the translator has it. The word is its whole size
        // (above any length the translator may give), so that a translator that gave none is told from one that did.
        unsafe { (OUTPUT_AT.here() as *mut u64).write((bytes as u64).to_le()) };
        let kept = derive(memory, rights::READ | rights::WRITE, 0);
        let _ = delete(memory);
        kept.ok()
    }

    /// The translation, done now, in this job's place: the compiled file's object. Nothing is kept unless `keep`.
    fn translate_now(&mut self, plain: &Plain, place: usize, translator: &Hash, keep: bool) -> Result<u64, Refusal> {
        let name = printable(&plain.name);
        let tool = self.read_tool(&translator_path(translator), translator, "translator")?;
        // Its bytes stay mapped at `TOOL` until it has been started: it is the image of the job.
        // SAFETY: `read_tool` left `bytes` bytes mapped there after the length, which nothing writes until the capability is deleted.
        let image = unsafe { core::slice::from_raw_parts((TOOL.here() + storage::HEADER) as *const u8, tool.bytes) };
        self.wr_say(format_args!("{name}: first start of this file: translating it ({} KiB) and keeping the result. A few seconds; Ctrl-C stops it.", plain.bytes.div_ceil(1024)))?;
        let began = clock();
        // 24 MiB for a small file, else 48 MiB, and 48 MiB once more if the first said the memory was not enough (exit 3).
        let mut mebibytes: usize = if plain.bytes < 256 << 10 { 24 } else { 48 };
        let result = loop {
            let Some(output) = self.translation_output() else {
                let _ = delete(tool.memory);
                return Err(self.cannot(format_args!("{name}: no room for the translator's output (4 MiB, from the shell's own memory)")));
            };
            let pages = mebibytes << 8;
            let files = [("input", plain.memory)];
            let arguments: [&[u8]; 1] = [b"translate"];
            let started = self.take_on(&Start {
                name: Name::new("translate"),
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
            });
            let number = match started {
                Ok(number) => number,
                Err(error) => {
                    let _ = delete(output);
                    let _ = delete(tool.memory);
                    return Err(match error {
                        RunError::NoRoom => self.cannot(format_args!(
                            "{name}: too big to translate with the memory free now ({mebibytes} MiB needed beside the shell's own; jobs holding memory: `list`)"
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
                    let _ = self.wr_say(format_args!("{name}: translation stopped; nothing was kept"));
                    return Err(Refusal::Reported);
                }
                Waited::GaveUp => {
                    let _ = delete(output);
                    let _ = delete(tool.memory);
                    return Err(self.cannot(format_args!("{name}: gave up after 10 minutes; nothing was kept")));
                }
            }
            // The translator's domain is gone: its output is the shell's alone.
            if code == Some(3) && mebibytes < 48 {
                let _ = delete(output);
                mebibytes = 48;
                continue;
            }
            break (code, output);
        };
        let _ = delete(tool.memory);
        let (code, output) = result;
        let said = match self.read_output(output) {
            Some(range) => range,
            None => (0, 0),
        };
        // SAFETY: the output is mapped at `OUTPUT_AT` by `read_output`, `said.1` bytes after its length word, which nobody writes any more.
        let bytes: &[u8] = unsafe { core::slice::from_raw_parts((OUTPUT_AT.here() + nacre_start::OUTPUT_HEADER) as *const u8, said.1) };
        if code != Some(0) {
            let text = cleaned(bytes);
            let _ = delete(output);
            return Err(match code {
                Some(3) => self.cannot(format_args!("{name}: too big to translate with the memory free now (48 MiB needed beside the shell's own: jobs holding memory: `list`)")),
                Some(2) if !text.is_empty() => self.cannot(format_args!("{name}: cannot be translated: {text}")),
                Some(2) => self.cannot(format_args!("{name}: cannot be translated (the translator gave no reason; its memory may have run out)")),
                Some(other) => self.cannot(format_args!("{name}: the translator ended with code {other}: nothing was kept")),
                None => self.cannot(format_args!("{name}: the translator ended without an answer: nothing was kept")),
            });
        }
        // What it made is checked as the runner's own file is: a compiled component, for this Wasmtime and this processor.
        let checked = match nacre_start::wasm::classify(bytes) {
            nacre_start::wasm::File::Compiled(made) => made.fits().map_err(|why| format!("{why}")),
            _ => Err(String::from("the translator's result is not a compiled WebAssembly file")),
        };
        if let Err(why) = checked {
            let _ = delete(output);
            return Err(self.cannot(format_args!("{name}: {}", cleaned(why.as_bytes()))));
        }
        let secs = (clock().saturating_sub(began) / 1_000_000_000) as u32;
        if keep {
            match self.keep_translation(plain.wasm, *translator, bytes, secs, &plain.name) {
                Ok(()) => {
                    self.wr_say(format_args!("{name}: translated in {secs} s and kept ({} KiB).", bytes.len().div_ceil(1024)))?;
                }
                Err(Refusal::Said(why)) => {
                    self.wr_say(format_args!("{name}: could not keep the translation ({why}); it will be made again next time"))?;
                }
                Err(_) => {
                    self.wr_say(format_args!("{name}: could not keep the translation; it will be made again next time"))?;
                }
            }
        }
        if bytes.len() > COPY_MOST as usize {
            let _ = delete(output);
            return Err(self.cannot(format_args!("{name}: the result is over 4 MiB")));
        }
        Ok(output)
    }

    /// Waits for the job, listening to Ctrl-C and the clock.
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
            // Everything it took comes back, and it ends however it would not.
            let _ = destroy(job.budget);
            let settle = clock() + 100_000_000;
            while !ended(job.domain) && clock() < settle {
                let _ = wait_until(self.interrupt, 0, clock() + LOOK_NS);
            }
        }
        waited
    }

    /// Takes the translator's job off its place, with what it held: the place is the run's again.
    fn finish_job(&mut self, job: Job, place: usize) {
        if let Some(page) = job.status {
            let _ = delete(page);
        }
        if let Err(error) = reclaim(job) {
            user::println!("shell: WRONG, could not reclaim {}: {error:?}", job.name.text());
        }
        self.jobs[place] = None;
        self.ended += 1;
    }

    /// Maps the output and says how many bytes it holds, after its length word: `(0, length)`. None where it cannot be mapped, or the word
    /// is above what an output holds (a translator that put none leaves the word it was given, which is taken as an empty one).
    fn read_output(&mut self, output: u64) -> Option<(usize, usize)> {
        let object = nacre_start::OUTPUT_HEADER + nacre_start::OUTPUT_MOST;
        user::map(output, OUTPUT_AT.at(object)).ok()?;
        // SAFETY: the object is mapped there, at least 8 bytes of it, and this is the one read of the length.
        let length = u64::from_le(unsafe { core::ptr::read_volatile(OUTPUT_AT.here() as *const u64) });
        if length > nacre_start::OUTPUT_MOST as u64 {
            return Some((0, 0));
        }
        Some((0, length as usize))
    }
}

/// How the wait for the translator ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Waited {
    Ended,
    Interrupted,
    GaveUp,
}

use console::shell::At;
use core::fmt;

impl fmt::Debug for Waited {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Waited::Ended => "ended",
            Waited::Interrupted => "interrupted",
            Waited::GaveUp => "gave up",
        })
    }
}

// The refusals are said in the shell's own colours.
const _: (&str, &str, &str) = (ERROR, PLAIN, SHELLS);
const _: Option<Spot> = None;
const _: Option<Vec<u8>> = None;
