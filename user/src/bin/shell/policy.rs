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

use console::policy::{Answer, Asked, Given, How, Policy, QUESTION, Start, Vars, folder_of, reaches, resolve, say_refused};
use console::protocol::Mode;
use console::shell::{At, ERROR, Failure as Refusal, PLAIN, print_bytes};
use console::toml::MOST;
use user::terminal::{Failed, Input};
use user::{Error, clock, delete, wait_until};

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

/// What is noted of a start with a policy.
pub struct Showing {
    /// It is shown, and nothing is started.
    look: bool,
    said_memory: bool,
    linked: bool,
    /// The policy's path, if it is in the pool.
    policy: Option<String>,
    /// The program's, as it is shown, and if it is in the pool.
    from: String,
    program: Option<String>,
    paths: Vec<Shown>,
    /// The most it may store, in MiB, where it may write.
    pub store: Option<u64>,
}

struct Shown {
    /// In the pool.
    pool: bool,
    write: bool,
    path: String,
    opened: Option<String>,
}

/// `path` in `place`, as it is shown.
fn shown(place: &Place, path: &str) -> String {
    match place {
        Place::Pool => alloc::format!("/{path}"),
        Place::Stick { called, .. } => alloc::format!("{called}:{path}"),
    }
}

impl Showing {
    /// Notes what is handed over: `path` in `place`, opened as `opened`.
    pub fn path(&mut self, place: &Place, path: &str, write: bool, opened: &str) {
        let path = shown(place, path);
        let opened = (opened != path).then(|| opened.into());
        self.paths.push(Shown { pool: matches!(place, Place::Pool), write, path, opened });
    }

    /// Notes where the program is read from.
    pub fn program(&mut self, place: &Place, path: &str) {
        self.from = shown(place, path);
        self.program = matches!(place, Place::Pool).then(|| self.from.clone());
    }
}

impl Jobs {
    pub fn run_policy(&mut self, asked: Asked<'_>) -> Result<u32, Refusal> {
        let (mut file, mut program) = (String::new(), String::new());
        resolve(asked.policy, &mut file).map_err(Refusal::Said)?;
        resolve(asked.program, &mut program).map_err(Refusal::Said)?;
        let (text, policy_at) = self.attended(|shell| shell.read_policy(&file))?;
        let policy = match Policy::read(&text) {
            Ok(policy) => policy,
            Err(why) => return Err(self.policy_refused(&file, &why)),
        };
        let vars = Vars { plugin_dir: folder_of(&program), given: &asked.vars };
        let mut paths = Vec::new();
        if let Err(why) = policy.paths(&vars, &mut |which, path| paths.push((which, String::from(path)))) {
            return Err(self.policy_refused(&file, &why));
        }
        let launch = policy
            .launch(&program, asked.arguments, paths.iter().map(|(which, path)| (*which, path.as_str())))
            .ok_or(Refusal::Said("the policy has too many paths"))?;
        self.showing = Some(Showing {
            look: asked.look,
            said_memory: launch.mem.is_some(),
            linked: policy.linked,
            policy: policy_at,
            from: String::new(),
            program: None,
            paths: Vec::new(),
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
    pub fn wanted(&mut self, showing: Showing, read: &[(Cow<'_, str>, ProgramFile)], pages: usize) -> Result<(), Refusal> {
        // A program that can write its own policy gives itself more the next
        // time. By where each is, not by how it was typed.
        for (what, file) in [("policy file", &showing.policy), ("program", &showing.program)] {
            let Some(file) = file else { continue };
            if showing.paths.iter().any(|shown| shown.write && shown.pool && reaches(&shown.path, file)) {
                return Err(self.cannot(format_args!("refused: with this policy the program could change the {what} itself")));
            }
        }
        let paths = showing.paths.iter().map(|shown| Given {
            how: if shown.write { How::Change } else { How::Read },
            path: &shown.path,
            opened: shown.opened.as_deref(),
        });
        let libraries = read.iter().map(|(path, _)| Given { how: How::Library, path, opened: None });
        let given = paths.chain(libraries).collect::<Vec<_>>();
        let start = Start {
            program: &showing.from,
            given: &given,
            store: showing.store,
            memory: pages as u64 * 4096,
            said_memory: showing.said_memory,
            linked: showing.linked,
        };
        start.say(self).map_err(|_| Refusal::Print)?;
        if showing.look {
            return Err(Refusal::Reported);
        }
        // As `log` has it.
        let (rows, columns) = match self.console.size() {
            Ok((rows, columns)) if rows > 2 && columns > 0 => (usize::from(rows), usize::from(columns)),
            _ => (24, 80),
        };
        let lines = start.rows(columns);
        if lines + 2 > rows {
            writeln!(self, "these were {lines} lines: look at the first of them too").map_err(|_| Refusal::Print)?;
        }
        if self.ask()? {
            return Ok(());
        }
        writeln!(self, "not started").map_err(|_| Refusal::Print)?;
        Err(Refusal::Reported)
    }

    /// Asks whether to start it. Nothing typed before the question is an
    /// answer, and neither is Ctrl-C, Ctrl-D or Ctrl-].
    fn ask(&mut self) -> Result<bool, Refusal> {
        let _ = self.out.flush();
        if self.forget_typed()? {
            return Ok(false);
        }
        let _ = wait_until(self.interrupt, 0, 0);
        self.write_str(QUESTION).map_err(|_| Refusal::Print)?;
        self.out.flush().map_err(|_| Refusal::Print)?;
        let mut answer = Answer::default();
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
    /// more comes. Whether Ctrl-C was in it.
    fn forget_typed(&mut self) -> Result<bool, Refusal> {
        self.console.mode(Mode { raw: true, echo: false }).map_err(|_| Refusal::Print)?;
        let mut stopped = false;
        let done = loop {
            match self.console.read_until(clock().saturating_add(QUIET_NS)) {
                Ok(Input::Data(data)) => stopped |= data.as_bytes().contains(&CTRL_C),
                Ok(_) => {}
                Err(Failed::Call(Error::TimedOut)) => break Ok(stopped),
                Err(_) => break Err(Refusal::Print),
            }
        };
        // Lines again; and it ends the read that was given up.
        self.console.reset().map_err(|_| Refusal::Print)?;
        done
    }
}
