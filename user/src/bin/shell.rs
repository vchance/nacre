//! The shell (docs/terminal.md): built-ins over the embedded programs. What it
//! runs is lent the console and has the terminal until it ends or the
//! interrupt key is pressed; then the shell takes it back with `REVOKE`, which
//! needs nothing from the program.
#![no_std]
#![no_main]

use core::fmt::{self, Write};

use console::shell::{EndError, RunError, Shell, System};
use user::boot::Boot;
use user::link::shell::{CONSOLE, LENT_CONSOLE};
use user::rights::{GRANT, SEND, SPEND};
use user::spawn::{Failure, Give, Program, spawn_then};
use user::terminal::{Client, Input, LENT};
use user::{
    BUDGET, Error, clock, create_notification, delete, derive, domain_end, domain_info, println,
    revoke, split, wait_until,
};

/// What each program the shell runs may have the kernel use for it: 2 MiB.
const PAGES: usize = 512;
/// The most programs running at once.
const RUNNING: usize = 8;
/// How often the shell looks whether its foreground program has ended: there
/// is no way to wait for that and for the interrupt key at once.
const LOOK_NS: u64 = 20_000_000;
/// How long after a take-back the shell waits to say whether the program ended.
const SETTLE_NS: u64 = 100_000_000;

/// The images that are not for `run`.
const HIDDEN: [&str; 3] = ["console", "shell", "devicetree"];

#[derive(Clone, Copy)]
struct Job {
    number: u32,
    name: &'static str,
    domain: u64,
}

struct Jobs {
    console: Client,
    boot: Boot,
    /// Signalled by the console when the interrupt key is pressed.
    interrupt: u64,
    jobs: [Option<Job>; RUNNING],
    /// The last number given.
    number: u32,
    /// The capability the foreground program's console derives from.
    lent: Option<u64>,
    started: u64,
    ended: u64,
    failed: u64,
    taken_back: u64,
}

impl Write for Jobs {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.console.write_str(s)
    }
}

fn ended(domain: u64) -> bool {
    domain_info(domain).is_ok_and(|i| i.state == abi::domain::state::ENDED)
}

impl Jobs {
    /// Forgets the programs that have ended.
    fn reap(&mut self) {
        for slot in &mut self.jobs {
            if let Some(job) = slot
                && ended(job.domain)
            {
                let _ = delete(job.domain);
                *slot = None;
                self.ended += 1;
            }
        }
    }

    fn find(&self, number: u32) -> Option<Job> {
        self.jobs
            .iter()
            .flatten()
            .find(|j| j.number == number)
            .copied()
    }

    /// Takes back what was lent, if anything is, and returns the console to
    /// its defaults.
    fn take_back(&mut self) {
        let Some(lent) = self.lent.take() else {
            return;
        };
        let _ = revoke(lent);
        let _ = delete(lent);
        // A read of the program's ends here, and its watch goes.
        if self.console.reset().is_err() || self.console.watch(self.interrupt, 1).is_err() {
            println!("shell: WRONG, could not reset the console");
        }
    }

    fn start(&mut self, name: &str) -> Result<u64, RunError> {
        let image = self.boot.image(name);
        let lent = derive(CONSOLE, SEND | GRANT, LENT).map_err(|_| RunError::Failed)?;
        let budget = match split(BUDGET, PAGES) {
            Ok(budget) => budget,
            Err(error) => {
                let _ = delete(lent);
                return Err(why(error));
            }
        };
        let capabilities = [
            Give {
                from: lent,
                to: LENT_CONSOLE,
                rights: SEND | GRANT,
                badge: 0,
            },
            Give {
                from: budget,
                to: abi::BUDGET_SLOT as u64,
                rights: SPEND,
                badge: 0,
            },
        ];
        let program = Program {
            name,
            image,
            argument: 0,
            capabilities: &capabilities,
        };
        // Typed before the program had the console: not for it to act on.
        let _ = wait_until(self.interrupt, 0, 0);
        let (mut console, number) = (self.console, self.number + 1);
        let started = spawn_then(&program, budget, &mut || {
            let _ = writeln!(console, "started {number}");
        });
        // The child has its own capability to the budget, if it started.
        let _ = delete(budget);
        match started {
            Ok(spawned) => {
                let _ = delete(spawned.thread);
                self.lent = Some(lent);
                Ok(spawned.child)
            }
            Err(failure) => {
                let _ = revoke(lent);
                let _ = delete(lent);
                match failure {
                    Failure::Call(e) => Err(why(e.error)),
                    _ => Err(RunError::Failed),
                }
            }
        }
    }
}

/// Whether an error says there is no room.
fn why(error: Error) -> RunError {
    match error {
        Error::OutOfMemory | Error::Full => RunError::NoRoom,
        _ => RunError::Failed,
    }
}

impl System for Jobs {
    fn program(&self, index: usize) -> Option<&str> {
        self.boot
            .entries()
            .map(|(name, _)| name)
            .filter(|name| !HIDDEN.contains(name))
            .nth(index)
    }

    fn running(&mut self, each: &mut dyn FnMut(u32, &str)) {
        self.reap();
        for job in self.jobs.iter().flatten() {
            each(job.number, job.name);
        }
    }

    fn run(&mut self, name: &str) -> Result<u32, RunError> {
        self.reap();
        let Some(name) = self
            .boot
            .entries()
            .map(|(n, _)| n)
            .find(|&n| n == name && !HIDDEN.contains(&n))
        else {
            return Err(RunError::NoSuchProgram);
        };
        let Some(free) = self.jobs.iter().position(Option::is_none) else {
            self.failed += 1;
            return Err(RunError::NoRoom);
        };
        let domain = self.start(name).inspect_err(|_| self.failed += 1)?;
        self.number += 1;
        self.started += 1;
        self.jobs[free] = Some(Job {
            number: self.number,
            name,
            domain,
        });
        Ok(self.number)
    }

    /// `start` has said it, before the program could write.
    fn announce(&mut self, _number: u32) -> fmt::Result {
        Ok(())
    }

    /// Waits for program `number` to end, or for the interrupt key, and takes
    /// the console back.
    fn foreground(&mut self, number: u32) -> fmt::Result {
        let Some(job) = self.find(number) else {
            return Ok(());
        };
        let interrupted = loop {
            if ended(job.domain) {
                break false;
            }
            match wait_until(self.interrupt, 0, clock() + LOOK_NS) {
                Ok(_) => break true,
                Err(Error::TimedOut) => {}
                Err(error) => {
                    println!("shell: WRONG, waiting gave {error:?}");
                    break true;
                }
            }
        };
        self.take_back();
        if interrupted {
            self.taken_back += 1;
            // Most programs end at the key: give this one a moment to.
            let until = clock() + SETTLE_NS;
            while !ended(job.domain) && clock() < until {
                let _ = wait_until(self.interrupt, 0, clock() + LOOK_NS);
            }
            let running = if ended(job.domain) {
                "has ended"
            } else {
                "is still running"
            };
            writeln!(self, "console taken back: {number} {running}")?;
        }
        self.reap();
        Ok(())
    }

    fn end(&mut self, number: u32) -> Result<(), EndError> {
        self.reap();
        let job = self.find(number).ok_or(EndError::NoSuchProgram)?;
        match domain_end(job.domain) {
            Ok(()) | Err(Error::Gone) => {}
            Err(_) => return Err(EndError::Failed),
        }
        // Until it has gone, or `list` would still show it.
        let until = clock() + SETTLE_NS * 10;
        while !ended(job.domain) && clock() < until {}
        self.reap();
        Ok(())
    }

    fn stats(&mut self) -> fmt::Result {
        self.reap();
        let (started, ended, failed, taken_back) =
            (self.started, self.ended, self.failed, self.taken_back);
        writeln!(
            self,
            "programs: {started} started, {ended} ended, {failed} refused"
        )?;
        writeln!(self, "console take-backs on interrupt: {taken_back}")?;
        match self.console.stats() {
            Ok([bytes_in, bytes_out, dropped, resets]) => {
                writeln!(self, "console: {bytes_in} bytes in, {bytes_out} out")?;
                writeln!(self, "console: {dropped} dropped, {resets} resets")
            }
            Err(_) => writeln!(self, "console: no counters"),
        }
    }
}

fn setup() -> Result<Jobs, Error> {
    let boot = Boot::read()?;
    let interrupt = create_notification(BUDGET)?;
    let console = Client { endpoint: CONSOLE };
    console.watch(interrupt, 1).map_err(|_| Error::Refused)?;
    Ok(Jobs {
        console,
        boot,
        interrupt,
        jobs: [None; RUNNING],
        number: 0,
        lent: None,
        started: 0,
        ended: 0,
        failed: 0,
        taken_back: 0,
    })
}

user::program!(main);

fn main(_: usize) {
    let mut jobs = match setup() {
        Ok(jobs) => jobs,
        Err(error) => {
            println!("shell: WRONG, could not start: {error:?}");
            return;
        }
    };
    let console = jobs.console;
    let mut shell = Shell::new();
    let mut said = writeln!(jobs, "nacre shell; type help").and_then(|()| shell.start(&mut jobs));
    loop {
        if said.is_err() {
            println!("shell: WRONG, lost the console");
            return;
        }
        said = match console.read() {
            Ok(Input::Data(data)) => shell.input(data.as_bytes(), &mut jobs),
            Ok(Input::Interrupted) => shell.interrupted(&mut jobs),
            // Ctrl-D: there is nothing to leave to.
            Ok(Input::End) => Ok(()),
            Err(error) => {
                println!("shell: WRONG, reading gave {error:?}");
                return;
            }
        };
    }
}
