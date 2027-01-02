//! `run --policy` and `inspect --policy` (`docs/design-policy-file.md`): a
//! file says what a program may reach. What the file means is
//! `console::policy`'s; it comes to the [`Launch`](console::shell::Launch) that
//! the same options would give, and that goes the way of every other start. On
//! that way it is noted what is really handed over, and this is shown and
//! asked about when all of it is there, last before the start.
//!
//! The policy is read once and the program is read once: what is checked,
//! shown and started is that copy.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use console::policy::{ALLOW_QUESTION, Answer, Asked, Given, How, Policy, QUESTION, Start, VARS, Vars, YES, folder_of, reaches, resolve, say_refused};
use console::protocol::Mode;
use console::shell::{At, ERROR, Failure as Refusal, MORE, PLAIN, print_bytes};
use console::toml::MOST;
use console::volume::Named;
use nacre_linker::list::Hash;
use nacre_linker::policies::Entry;
use user::terminal::{Failed, Input};
use user::{Error, clock, delete};

use super::storage::{ProgramFile, Words};
use super::volumes::Place;
use super::{Cow, Jobs, LIBRARIES, NO_ROOM, room_for, stick};

const POLICY: Words = Words {
    not_a_file: "the policy is not a file",
    empty: "the policy is empty",
    large: "too large a policy: 64 KiB at most",
};

/// How long nothing must have come from the keyboard before the question is
/// asked: what was typed before it is no answer.
const QUIET_NS: u64 = 200_000_000;
/// What Ctrl-C gives where it interrupts nothing.
const CTRL_C: u8 = 3;

/// What `policy allow` keeps when the answer is yes.
pub struct Allowing {
    /// The program's path as the list keeps it.
    pub key: String,
    /// The policy as it was read, which is what is shown and what is kept.
    pub copy: Vec<u8>,
    /// Each `--var` given.
    pub vars: Vec<(String, String)>,
    /// Each library read by path, and the runner of a component, with the SHA-256 of the bytes that are mapped: set when the question
    /// is built.
    pub libs: Vec<(String, Hash)>,
    pub runner: Option<Hash>,
    pub reach: Hash,
}

/// How a start with a policy is asked about.
pub enum Kind {
    Ask,
    /// `inspect`: shown, nothing is started.
    Look,
    /// `policy allow`.
    Allow(Allowing),
    /// A plain `run` of a program that was allowed its policy.
    Remembered(Entry),
}

/// What is noted of a start with a policy.
pub struct Showing {
    /// It is shown, and nothing is started.
    look: bool,
    /// `policy allow`: a yes is kept.
    pub(super) allow: Option<Allowing>,
    /// A start by what was allowed: nothing is asked.
    pub remembered: Option<Entry>,
    /// The SHA-256 of the program's file, once it is read.
    pub program_hash: Option<Hash>,
    /// The stick volumes that were handed over, by the name each has in the policy.
    stick: Vec<(String, Named)>,
    said_memory: bool,
    linked: bool,
    window: bool,
    /// The policy's path, if it is in the pool.
    policy: Option<String>,
    /// The program's, as it is shown, and if it is in the pool.
    from: String,
    /// The program's place and path as a remembered policy keeps them.
    from_key: String,
    program: Option<String>,
    /// The program is a compiled component, which is run by the runner in the pool (`RUNNER_PATH`): a policy may not let it change that
    /// either, wherever the component itself lies (on a stick too).
    pub runner: bool,
    /// Of a `.wasm` (a plain component, translated and then run): what is pinned in the place of the runner's hash (`wasm_run::pin`), and the
    /// files of the pool that are the runner and the translator, which a policy may not let it change either.
    pub pin: Option<Hash>,
    pub tools: Vec<String>,
    paths: Vec<Shown>,
    /// The libraries read from where a path says, each with its place among
    /// those of the start. One that is not here is from the owner's list.
    libraries: Vec<(usize, Shown)>,
    /// How often Ctrl-C had been pressed when the command began.
    interrupts: u64,
    /// The most it may store, in MiB, where it may write.
    pub store: Option<u64>,
}

struct Shown {
    /// Where it is: `pool`, or a stick's identity (`remembered::identity_text`), whatever the stick is called.
    at: String,
    /// What a remembered policy keeps of it: where it is and its path there (and whether it may be changed), exactly.
    key: String,
    /// In the pool.
    pool: bool,
    write: bool,
    path: String,
    opened: Option<String>,
}

/// Where `place` is, by what tells it from another volume.
fn whereis(place: &Place) -> String {
    match place {
        Place::Pool => String::from("pool"),
        Place::Stick { session, .. } => super::remembered::identity_text(&super::volumes::named_of(session)),
        Place::Pearl { .. } => String::from("pearl"),
    }
}

/// `path` in `place`, as it is shown.
fn shown(place: &Place, path: &str) -> String {
    match place {
        Place::Pool => alloc::format!("/{path}"),
        Place::Stick { called, .. } | Place::Pearl { called, .. } => alloc::format!("{called}:{path}"),
    }
}

impl Showing {
    /// Each path handed over as the policy's paths mean now: the path as shown, and where it is.
    pub fn paths_now(&self) -> Vec<(String, String)> {
        self.paths.iter().map(|shown| (shown.path.clone(), if shown.at == "pool" { String::from("the pool") } else { alloc::format!("the stick {}", shown.at) })).collect()
    }

    /// The stick volumes that were handed over, each by the name it has in the policy.
    pub fn stick(&self) -> &[(String, Named)] {
        &self.stick
    }

    /// Notes the volume of `place`, if it is a stick's.
    fn volume(&mut self, place: &Place) {
        if let Place::Stick { called, session } = place {
            // A second stick under the name is looked at too: there is one entry for each identity.
            let named = super::volumes::named_of(session);
            if !self.stick.iter().any(|(name, had)| name == called && had.identity == named.identity) {
                self.stick.push((called.clone(), named));
            }
        }
    }

    /// Notes what is handed over: `path` in `place`, opened as `opened`.
    pub fn path(&mut self, place: &Place, path: &str, write: bool, opened: &str) {
        self.volume(place);
        let raw = path;
        let path = shown(place, path);
        let opened = (opened != path).then(|| opened.into());
        let at = whereis(place);
        let key = alloc::format!("{} {at} {raw}", if write { "w" } else { "r" });
        self.paths.push(Shown { at, key, pool: matches!(place, Place::Pool), write, path, opened });
    }

    /// Notes where the `n`th library is read from.
    pub fn library(&mut self, n: usize, place: &Place, path: &str) {
        self.volume(place);
        let at = whereis(place);
        let key = alloc::format!("{at} {path}");
        let shown = Shown { at, key, pool: matches!(place, Place::Pool), write: false, path: shown(place, path), opened: None };
        self.libraries.push((n, shown));
    }

    /// Notes where the program is read from.
    pub fn program(&mut self, place: &Place, path: &str) {
        self.volume(place);
        self.from_key = alloc::format!("{} {path}", whereis(place));
        self.from = shown(place, path);
        self.program = matches!(place, Place::Pool).then(|| self.from.clone());
    }
}

impl Jobs {
    pub fn run_policy(&mut self, asked: Asked<'_>) -> Result<u32, Refusal> {
        let interrupts = self.interrupts()?;
        let (mut file, mut program) = (String::new(), String::new());
        resolve(asked.policy, &mut file).map_err(Refusal::Said)?;
        resolve(asked.program, &mut program).map_err(Refusal::Said)?;
        let kind = if asked.allow {
            // Before the policy is read, and before anything is asked: a list that cannot be read, or is full, is said first.
            self.attended(|shell| shell.allowable())?;
            let vars = asked.vars.iter().flatten().map(|(name, value)| (String::from(*name), String::from(*value))).collect();
            Kind::Allow(Allowing { key: self.key_of(asked.program)?, copy: Vec::new(), vars, libs: Vec::new(), runner: None, reach: [0; 32] })
        } else if asked.look {
            Kind::Look
        } else {
            Kind::Ask
        };
        let (text, policy_at) = self.attended(|shell| shell.read_policy(&file))?;
        let kind = match kind {
            Kind::Allow(allowing) => Kind::Allow(Allowing { copy: text.clone(), ..allowing }),
            other => other,
        };
        self.policy_start(&file, &text, policy_at, &program, asked.arguments, &asked.vars, interrupts, kind)
    }

    /// Starts `program` with the policy in `text` (from the file `file`, for what is said of it): shown and asked about, or by what was
    /// allowed. The one way every start with a policy goes.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn policy_start(
        &mut self,
        file: &str,
        text: &[u8],
        policy_at: Option<String>,
        program: &str,
        arguments: &str,
        given: &[Option<(&str, &str)>; VARS],
        interrupts: u64,
        kind: Kind,
    ) -> Result<u32, Refusal> {
        let policy = match Policy::read(text) {
            Ok(policy) => policy,
            Err(why) => return Err(self.policy_refused(file, &why)),
        };
        let vars = Vars { plugin_dir: folder_of(program), given };
        let mut paths = Vec::new();
        if let Err(why) = policy.paths(&vars, &mut |which, path| paths.push((which, String::from(path)))) {
            return Err(self.policy_refused(file, &why));
        }
        let launch = policy
            .launch(program, arguments, paths.iter().map(|(which, path)| (*which, path.as_str())))
            .ok_or(Refusal::Said("the policy has too many paths"))?;
        let (look, allow, remembered) = match kind {
            Kind::Ask => (false, None, None),
            Kind::Look => (true, None, None),
            Kind::Allow(allowing) => (false, Some(allowing), None),
            Kind::Remembered(entry) => (false, None, Some(entry)),
        };
        self.showing = Some(Showing {
            look,
            allow,
            remembered,
            program_hash: None,
            stick: Vec::new(),
            said_memory: launch.mem.is_some(),
            linked: policy.linked,
            window: launch.window,
            policy: policy_at,
            from: String::new(),
            from_key: String::new(),
            program: None,
            runner: false,
            pin: None,
            tools: Vec::new(),
            paths: Vec::new(),
            libraries: Vec::new(),
            interrupts,
            store: None,
        });
        let started = console::shell::System::launch(self, launch);
        self.showing = None;
        started
    }

    /// The content of the policy at `path`, which is resolved, and its path in
    /// the pool if it is there.
    fn read_policy(&mut self, path: &str) -> Result<(Vec<u8>, Option<String>), Refusal> {
        // For the text, and what is made from it.
        if !room_for(2 * MOST.div_ceil(4096), MOST.div_ceil(4096)) {
            return Err(Refusal::Said(NO_ROOM));
        }
        let at = At::typed(path);
        let place = match at.volume {
            Some(name) => self.place(name, at.path)?,
            None => self.unnamed()?,
        };
        let pool = matches!(place, Place::Pool).then(|| shown(&place, at.path));
        // Where the first library goes: none is there yet.
        let file = self
            .read_in(place, path, 0, MOST as u64, &POLICY)?
            .map_err(|(prefix, failure)| match (prefix.as_str(), failure) {
                ("", Refusal::Said(why)) => self.cannot(format_args!("the policy: {why}")),
                (prefix, failure) => stick::said_on(self, prefix, failure),
            })?;
        // SAFETY: `read_in` left `bytes` bytes mapped there, which nothing
        // writes, until the capability is deleted below.
        let text = unsafe { core::slice::from_raw_parts(LIBRARIES[0].here() as *const u8, file.bytes) }.to_vec();
        let _ = delete(file.memory);
        self.unstopped()?;
        Ok((text, pool))
    }

    fn policy_refused(&mut self, file: &str, why: &console::toml::Refused<'_>) -> Refusal {
        self.failed += 1;
        let said = write!(self, "{ERROR}")
            .and_then(|()| print_bytes(self, file.as_bytes(), false))
            .and_then(|()| self.write_str(": "))
            .and_then(|()| say_refused(self, why))
            .and_then(|()| writeln!(self, "{PLAIN}"));
        match said {
            Ok(()) => Refusal::Reported,
            Err(_) => Refusal::Print,
        }
    }

    /// Shows what the program is about to be started with, and asks. An error
    /// is every answer but yes. `read` are its libraries, `pages` its memory.
    pub fn wanted(&mut self, mut showing: Showing, read: &[(Cow<'_, str>, ProgramFile)], pages: usize) -> Result<(), Refusal> {
        // A program that can write its own policy, or what it is made of,
        // gives itself more the next time. By where each is, not by how it was
        // typed.
        let libraries = showing.libraries.iter().filter(|(_, shown)| shown.pool).map(|(_, shown)| ("one of its libraries", &shown.path));
        // The runner of a compiled component is a fixed file; the runner and translator of a `.wasm` are those of this Nacre in the pool.
        let runner = (showing.runner && showing.pin.is_none()).then(|| String::from(super::RUNNER_PATH));
        let own = [("the policy file itself", &showing.policy), ("the program itself", &showing.program), ("the WebAssembly runner", &runner)];
        let tools = showing.tools.iter().map(|path| ("the WebAssembly runner or translator", path));
        for (what, file) in own.into_iter().filter_map(|(what, file)| Some((what, file.as_ref()?))).chain(libraries).chain(tools) {
            if showing.paths.iter().any(|shown| shown.write && shown.pool && reaches(&shown.path, file)) {
                return Err(self.cannot(format_args!("refused: with this policy the program could change {what}")));
            }
        }
        let paths = showing.paths.iter().map(|shown| Given {
            how: if shown.write { How::Change } else { How::Read },
            path: &shown.path,
            opened: shown.opened.as_deref(),
        });
        let libraries = read.iter().enumerate().map(|(n, (name, _))| match showing.libraries.iter().find(|(at, _)| *at == n) {
            Some((_, shown)) => Given { how: How::Library, path: &shown.path, opened: None },
            None => Given { how: How::Listed, path: name, opened: None },
        });
        let given = paths.chain(libraries).collect::<Vec<_>>();
        // What runs with these rights and is read by a path: its bytes are hashed as they are mapped, and are those that start.
        let libs: Vec<(String, Hash)> = showing.libraries.iter().map(|(n, shown)| (shown.key.clone(), super::library::digest(*n, &read[*n].1))).collect();
        // What each thing handed over is, and where: the same words at the yes and at every start.
        let mut reach_text = alloc::format!("reach 1\n{}\n", showing.from_key);
        for shown in &showing.paths {
            reach_text.push_str(&shown.key);
            reach_text.push('\n');
        }
        // A window is part of what a yes is to: one more line, so that the
        // hash of a policy without one is what it was.
        if showing.window {
            reach_text.push_str("window\n");
        }
        let reach = nacre_linker::list::hash(reach_text.as_bytes());
        // A `.wasm` pins the one value of its runner and translator; a compiled component the hash of the runner file that was read.
        let runner = if showing.runner { showing.pin.or(self.runner_read.map(|(_, hash, _)| hash)) } else { None };
        // A `.wasm` that has no pin is never given the hash of a file in its place: it is refused (it cannot happen, `plain_first` refuses first).
        if showing.runner && showing.tools.is_empty() != showing.pin.is_none() {
            return Err(self.cannot(format_args!("refused: what starts this .wasm is not named")));
        }
        let mut notes = String::new();
        if let Some(allowing) = showing.allow.take() {
            let allowing = Allowing { libs: libs.clone(), runner, reach, ..allowing };
            notes = self.allowing_notes(&showing, &allowing)?;
            showing.allow = Some(allowing);
        }
        let start = Start {
            program: &showing.from,
            given: &given,
            store: showing.store,
            memory: pages as u64 * 4096,
            said_memory: showing.said_memory,
            linked: showing.linked,
            window: showing.window,
            notes: &notes,
            summary: showing.allow.is_some(),
        };
        // What was allowed is not asked about again: the program, the policy, each library by path and the runner are the files that
        // were allowed, and every stick is the one.
        if let Some(entry) = &showing.remembered {
            self.same_as_allowed(entry, &showing, &libs, runner, &reach)?;
            start.brief(self).map_err(|_| Refusal::Print)?;
            return Ok(());
        }
        // A screen may say its size, but a terminal at the serial port shows
        // the same and does not: no more than the smallest of those has.
        let (rows, columns) = match self.console.size() {
            Ok((rows, columns)) if rows > 2 && columns > 0 => (usize::from(rows).min(24), usize::from(columns).min(80)),
            _ => (24, 80),
        };
        // The last column stays free, where some terminals begin a new row,
        // and the last row is the question's.
        let (page, mut from) = (rows - 1, 0);
        let wanted = loop {
            let all = start.say(self, columns - 1, from, page).map_err(|_| Refusal::Print)?;
            from += page;
            if from >= all {
                let question = if showing.allow.is_some() { ALLOW_QUESTION } else { QUESTION };
                break showing.look || self.ask(question, YES, showing.interrupts)?;
            }
            if !self.ask(MORE, b"\n", showing.interrupts)? {
                break false;
            }
        };
        if showing.look {
            return Err(Refusal::Reported);
        }
        if wanted {
            return match showing.allow {
                Some(allowing) => {
                    self.remember(&showing.stick, showing.program_hash, allowing)?;
                    Err(Refusal::Reported)
                }
                None => Ok(()),
            };
        }
        if showing.allow.is_some() {
            writeln!(self, "not allowed").map_err(|_| Refusal::Print)?;
            return Err(Refusal::Reported);
        }
        writeln!(self, "not started").map_err(|_| Refusal::Print)?;
        Err(Refusal::Reported)
    }

    /// How often Ctrl-C was pressed so far, whoever heard it.
    pub(super) fn interrupts(&mut self) -> Result<u64, Refusal> {
        let counts = self.console.interrupts().map_err(|_| Refusal::Print)?;
        Ok(counts.iter().sum())
    }

    /// Asks `question`, to which only the line `yes` is yes. Nothing typed
    /// before it is an answer, and Ctrl-C since there were `interrupts` of it,
    /// Ctrl-D and Ctrl-] are no.
    pub(super) fn ask(&mut self, question: &str, yes: &'static [u8], interrupts: u64) -> Result<bool, Refusal> {
        let answer = self.answer_to(question, yes, interrupts);
        // What was typed before was taken with a reset, and the watch with it:
        // Ctrl-C is to stop what follows a yes.
        if self.watched {
            self.watch_keys();
        }
        answer
    }

    fn answer_to(&mut self, question: &str, yes: &'static [u8], interrupts: u64) -> Result<bool, Refusal> {
        let _ = self.out.flush();
        if self.forget_typed()? || self.interrupts()? != interrupts || self.unstopped().is_err() {
            return Ok(false);
        }
        self.write_str(question).map_err(|_| Refusal::Print)?;
        self.out.flush().map_err(|_| Refusal::Print)?;
        let mut answer = Answer::new(yes);
        loop {
            match self.console.read() {
                Ok(Input::Data(data)) => {
                    if let Some(yes) = answer.part(data.as_bytes()) {
                        return Ok(yes && self.unstopped().is_ok());
                    }
                }
                Ok(Input::Interrupted | Input::End) => {
                    // What is left of a line would be taken for a command.
                    self.forget_typed()?;
                    self.write_str("\n").map_err(|_| Refusal::Print)?;
                    return Ok(false);
                }
                Err(_) => return Err(Refusal::Print),
            }
        }
    }

    /// Takes all that was typed and not read, a line begun too, until nothing
    /// more comes. Whether Ctrl-C was in it, or may have been.
    fn forget_typed(&mut self) -> Result<bool, Refusal> {
        self.console.mode(Mode { raw: true, echo: false }).map_err(|_| Refusal::Print)?;
        let mut stopped = false;
        let done = loop {
            let before = self.console.stats().map_err(|_| Refusal::Print)?[0];
            match self.console.read_until(clock().saturating_add(QUIET_NS)) {
                Ok(Input::Data(data)) => stopped |= data.as_bytes().contains(&CTRL_C),
                Ok(_) => {}
                Err(Failed::Call(Error::TimedOut)) => break Ok(before),
                Err(_) => break Err(Refusal::Print),
            }
        };
        // Lines again; and it ends the read that was given up. What came for
        // that one is lost, and could have been Ctrl-C.
        self.console.reset().map_err(|_| Refusal::Print)?;
        let after = self.console.stats().map_err(|_| Refusal::Print)?[0];
        Ok(stopped || after != done?)
    }
}
