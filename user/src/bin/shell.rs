//! The shell (docs/terminal.md): built-ins over the embedded programs. What it
//! runs is lent the console and has the terminal until it ends or the
//! attention key, Ctrl-], is pressed; then the shell takes it back with `REVOKE`, which
//! needs nothing from the program.
#![no_std]
#![no_main]

extern crate alloc;

use user::mapping::Spot;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicU8, Ordering::Relaxed};

use console::shell::{DateCommand, Destination, EndError, Failure as Refusal, FileCommand, NetCommand, RunError, Shell, System};
use nacre_supervise::off::{Report, State, Step};
use user::boot::Boot;
use user::link::shell::{
    CONSOLE, DISK_IN_DOUBT, FILES, LENT_CONSOLE, NETWORK, OFF_ANSWER, OFF_ASK, TLS_CLOCK, TLS_ENTROPY, WITH_FILES, WITH_NETWORK, WITH_OFF, WITH_STICK, WITH_TLS, WITH_USB,
};
use user::rights::{GRANT, SEND, SPEND};
use user::spawn::{Failure, Give, Program, spawn_with};
use user::terminal::{Client, Input, LENT};
use user::{
    BUDGET, Error, Fault, NEVER, allocate, clock, create_endpoint, create_notification,
    create_reply, delete, derive, destroy, domain_info, end_faulted_program, fault_handler, map,
    println, receive, reply, revoke, signal, split, thread_create, thread_start, wait_until,
};

#[path = "shell/storage.rs"]
mod storage;
#[path = "shell/date.rs"]
mod date;
#[path = "shell/network.rs"]
mod network;
#[path = "shell/stick.rs"]
mod stick;
#[path = "shell/volumes.rs"]
mod volumes;
use user::stick::wiring::SHELL as STICK;

/// What each program the shell runs may have the kernel use for it: 2 MiB.
const PAGES: usize = 512;
/// The most programs running at once.
const RUNNING: usize = 8;
/// The most in a kernel with the USB programs, which leave that many of the
/// kernel's domains (`docs/design-one-kernel.md` 4.3).
const RUNNING_WITH_USB: usize = 2;
/// How often the shell looks whether its foreground program has ended: there
/// is no way to wait for that and for the attention key at once.
const LOOK_NS: u64 = 20_000_000;
/// What a command on files is answered once `off` was typed.
const FILES_OFF: &str = "files are off until the next start";
/// How long after a take-back the shell waits to say whether the program ended.
const SETTLE_NS: u64 = 100_000_000;

/// Where the stack of the thread that hears of crashes goes.
const STACK: Spot = user::spot!(0x8000_0000, STACK_PAGES * 4096);
const STACK_PAGES: usize = 4;

/// The names of the images, by their place in the boot information, for that
/// thread: written before it starts. A fault's badge is the job's number above
/// the image's place.
static NAMES: [[AtomicU8; abi::NAME_BYTES]; abi::boot::MAX_IMAGES] =
    [const { [const { AtomicU8::new(0) }; abi::NAME_BYTES] }; abi::boot::MAX_IMAGES];

/// Waits for the faults of the programs the shell runs, says what happened and
/// ends the program. A thread of its own, because the shell's other one waits
/// for the keyboard. `packed` is the endpoint and, above it, the reply object.
extern "C" fn crashes(packed: usize) -> ! {
    let (faults, answer) = ((packed & 0xffff) as u64, (packed >> 16) as u64);
    let mut console = Client { endpoint: CONSOLE };
    loop {
        let got = match receive(faults, answer, 0, NEVER) {
            Ok(got) => got,
            Err(error) => {
                println!("shell: WRONG, waiting for faults gave {error:?}");
                user::thread_exit()
            }
        };
        let Some(fault) = Fault::of(&got.message) else {
            println!("shell: WRONG, something called the fault endpoint");
            continue;
        };
        let number = got.badge >> 8;
        let mut name = [0; abi::NAME_BYTES];
        if let Some(stored) = NAMES.get((got.badge & 0xff) as usize) {
            for (byte, stored) in name.iter_mut().zip(stored) {
                *byte = stored.load(Relaxed);
            }
        }
        let name = name.split(|&b| b == 0).next().unwrap_or(&[]);
        let name = core::str::from_utf8(name).unwrap_or("?");
        let Fault { address, ip, .. } = fault;
        let _ = match fault.kind {
            abi::fault::kind::MEMORY => writeln!(
                console,
                "\x1b[91mshell: {number} {name} crashed: {} of {address:#x} at {ip:#x}\x1b[0m",
                fault.doing()
            ),
            abi::fault::kind::ILLEGAL_INSTRUCTION => writeln!(
                console,
                "\x1b[91mshell: {number} {name} crashed: illegal instruction at {ip:#x}\x1b[0m"
            ),
            abi::fault::kind::BREAKPOINT => {
                writeln!(
                    console,
                    "\x1b[91mshell: {number} {name} crashed: breakpoint at {ip:#x}\x1b[0m"
                )
            }
            _ => writeln!(
                console,
                "\x1b[91mshell: {number} {name} crashed at {ip:#x}\x1b[0m"
            ),
        };
        if reply(answer, &end_faulted_program()).is_err() {
            println!("shell: WRONG, could not end {name}");
        }
    }
}

/// Starts the thread above: returns the endpoint faults are to go to.
fn hear_crashes(boot: &Boot) -> Result<u64, Error> {
    for (stored, (name, _)) in NAMES.iter().zip(boot.entries()) {
        for (byte, &from) in stored.iter().zip(name.as_bytes()) {
            byte.store(from, Relaxed);
        }
    }
    let faults = create_endpoint(BUDGET)?;
    let answer = create_reply(BUDGET)?;
    let stack = allocate(STACK_PAGES)?;
    map(stack, STACK.at(STACK_PAGES * 4096))?;
    let thread = thread_create(BUDGET)?;
    let packed = (faults | answer << 16) as usize;
    thread_start(thread, crashes, STACK.here() + STACK_PAGES * 4096, packed)?;
    // It runs on; a slot is worth more than naming it.
    delete(thread)?;
    Ok(faults)
}

#[derive(Clone, Copy)]
struct Job {
    number: u32,
    name: &'static str,
    domain: u64,
    /// The program's budget, which pays for it and all it makes: destroying
    /// it ends the program and takes everything back.
    budget: u64,
}

struct Jobs {
    console: Client,
    boot: Boot,
    /// Signalled by the console when the attention key is pressed.
    interrupt: u64,
    jobs: [Option<Job>; RUNNING],
    /// How many of `jobs` are used.
    running_most: usize,
    /// The last number given.
    number: u32,
    /// Where the faults of what the shell runs go.
    faults: u64,
    /// The capability the foreground program's console derives from.
    lent: Option<u64>,
    started: u64,
    ended: u64,
    failed: u64,
    taken_back: u64,
    /// Whether `FILES` holds a grant.
    files: bool,
    /// Where `off` is.
    off: State,
    /// What the shell was started with.
    argument: u64,
    /// Whether `NETWORK` holds one.
    network: bool,
    /// Whether `STICK` holds a capability.
    stick: bool,
    /// Where `log` has got to.
    log: Option<nacre_klog::Reader>,
}

impl Write for Jobs {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.console.write_str(s)
    }
}

/// Whether the program in `domain` has ended: its domain has, or has been
/// destroyed with its budget.
fn ended(domain: u64) -> bool {
    match domain_info(domain) {
        Ok(info) => info.state == abi::domain::state::ENDED,
        Err(error) => error == Error::Gone,
    }
}

/// Destroys what is left of a program's budget, and forgets both capabilities.
fn reclaim(job: Job) -> Result<(), Error> {
    // `end` has destroyed it already.
    match destroy(job.budget) {
        Ok(()) | Err(Error::Gone) => {}
        Err(error) => return Err(error),
    }
    delete(job.budget)?;
    delete(job.domain)
}

impl Jobs {
    /// Forgets the programs that have ended.
    fn reap(&mut self) {
        for slot in &mut self.jobs {
            if let Some(job) = *slot
                && ended(job.domain)
            {
                if let Err(error) = reclaim(job) {
                    println!("shell: WRONG, could not reclaim {}: {error:?}", job.name);
                }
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

    /// Whether `name` is for `run`: the root task gave this program its image.
    fn runs(&self, name: &str) -> bool {
        !self.boot.image(name).is_empty()
    }

    /// Does `work`, a command of the shell's own, with Ctrl-C signalling
    /// `interrupt` as the attention key always does: the shell watches the
    /// terminal as a program it runs would. What was pressed before is not for
    /// it.
    fn attended<T>(&mut self, work: impl FnOnce(&mut Self) -> T) -> T {
        let watching = derive(CONSOLE, SEND | GRANT, LENT);
        let _ = self.console.reset();
        let _ = wait_until(self.interrupt, 0, 0);
        if let Ok(endpoint) = watching {
            if (Client { endpoint }).watch(self.interrupt, 1).is_err() {
                println!("shell: Ctrl-C will not stop this; Ctrl-] will");
            }
            let _ = delete(endpoint);
        }
        let done = work(self);
        // The watch goes, and so does a key pressed as the command ended.
        let _ = self.console.reset();
        let _ = wait_until(self.interrupt, 0, 0);
        done
    }

    /// Whether a command on files may be begun.
    fn files_there(&self) -> Result<(), Refusal> {
        if self.off.files_off() {
            Err(Refusal::Said(FILES_OFF))
        } else if !self.files {
            Err(Refusal::Said("there is no file system"))
        } else {
            Ok(())
        }
    }

    /// Waits for the root task's answer to `off`. Ctrl-C ends the wait alone:
    /// what was asked goes on.
    fn off_answer(&mut self) -> Result<Report, Refusal> {
        writeln!(self, "finishing the files; no more are changed until the next start")?;
        let interrupt = self.interrupt;
        let report = self.attended(|_| {
            loop {
                match wait_until(OFF_ANSWER, 0, clock() + LOOK_NS) {
                    Ok(bits) => {
                        if let Some(report) = Report::of(bits) {
                            return Ok(report);
                        }
                    }
                    Err(Error::TimedOut) => {}
                    Err(_) => return Err(Refusal::Said("nobody can say whether it is safe to power off")),
                }
                if wait_until(interrupt, 0, 0).is_ok() {
                    return Err(Refusal::Said("still finishing, NOT safe to power off yet; type off to wait again"));
                }
            }
        })?;
        self.off = State::Answered(report);
        Ok(report)
    }

    /// Says what the root task answered.
    fn say_off(&mut self, report: Report) -> Result<(), Refusal> {
        for line in report.lines() {
            writeln!(self, "{line}")?;
        }
        if report.safe() {
            writeln!(self, "safe to power off")?;
            return Ok(());
        }
        writeln!(self, "what a command said it wrote, copied, fetched or removed was flushed to the disk by then")?;
        if report.in_doubt() {
            writeln!(self, "that is in doubt for what came after a write or a flush of the disk that failed, if one did")?;
        }
        Err(Refusal::Said("the end was NOT confirmed"))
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
        // The reset is of the modes; colours the program left are ours to end.
        let _ = self.console.write_str(console::shell::PLAIN);
    }

    /// Starts `name`: returns the capabilities to its domain and its budget.
    fn start(&mut self, name: &str) -> Result<(u64, u64), RunError> {
        let image = self.boot.image(name);
        let index = self.boot.entries().position(|(n, _)| n == name).unwrap_or(0);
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
            starts_programs: false,
        };
        // Typed before the program had the console: not for it to act on. The
        // reset forgets an interrupt key the console kept for the next read.
        let _ = wait_until(self.interrupt, 0, 0);
        let _ = self.console.reset();
        let (mut console, number, faults) = (self.console, self.number + 1, self.faults);
        // `tls` does big-number arithmetic, whose frames are deeper than 16 KiB (the stack of a fetch is the same: network.rs).
        let stack = if name == "tls" { nacre_tlswire::STACK_PAGES } else { user::spawn::STACK_PAGES };
        let started = spawn_with(&program, budget, stack, &mut |child| {
            let badge = u64::from(number) << 8 | index as u64;
            if let Err(error) = fault_handler(child, faults, badge) {
                println!("shell: WRONG, could not handle its faults: {error:?}");
            }
            let _ = writeln!(console, "started {number}");
        });
        match started {
            Ok(spawned) => {
                let _ = delete(spawned.thread);
                self.lent = Some(lent);
                Ok((spawned.child, budget))
            }
            Err(failure) => {
                // Whatever was made of it goes too.
                let _ = destroy(budget);
                let _ = delete(budget);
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
    fn has_log(&self) -> bool {
        self.boot.has_log()
    }

    fn log(&mut self, first: bool) -> Result<bool, console::shell::Failure> {
        let Some(view) = self.boot.log() else {
            return Err(console::shell::Failure::Said("there is no log"));
        };
        // A screen says its size; on the serial port alone, 24 rows of 80.
        let (rows, columns) = match self.console.size() {
            Ok((rows, columns)) if rows > 2 && columns > 0 => (usize::from(rows), usize::from(columns)),
            _ => (24, 80),
        };
        let mut reader = match self.log.take() {
            Some(reader) if !first => reader,
            _ => nacre_klog::Reader::new(view),
        };
        let mut out = self.console;
        let more = reader.page(view, rows - 2, columns, &mut out).map_err(|_| console::shell::Failure::Print)?;
        self.log = more.then_some(reader);
        Ok(more)
    }

    // Said again, for whoever has scrolled it away.
    fn after_help(&mut self) -> fmt::Result {
        if self.off.files_off() {
            return writeln!(self, "{FILES_OFF}");
        }
        let argument = self.argument;
        say_files(self, argument)
    }

    fn off(&mut self) -> Result<(), Refusal> {
        if self.argument & WITH_OFF == 0 {
            writeln!(self, "there are no files to finish")?;
            if self.argument & DISK_IN_DOUBT != 0 {
                return Err(Refusal::Said("the disk did NOT confirm that it is ready for the power to go"));
            }
            writeln!(self, "safe to power off")?;
            return Ok(());
        }
        let report = match self.off.step() {
            Step::Ask => {
                signal(OFF_ASK).map_err(|_| Refusal::Said("the files cannot be finished: nobody can be asked"))?;
                self.off = State::Asked;
                self.off_answer()?
            }
            Step::Wait => self.off_answer()?,
            Step::Again(report) => {
                writeln!(self, "{FILES_OFF}")?;
                report
            }
        };
        self.say_off(report)
    }

    fn program(&self, index: usize) -> Option<&str> {
        self.boot
            .entries()
            .map(|(name, _)| name)
            .filter(|name| self.runs(name))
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
            .find(|&n| n == name && self.runs(n))
        else {
            return Err(RunError::NoSuchProgram);
        };
        let Some(free) = self.jobs[..self.running_most].iter().position(Option::is_none) else {
            self.failed += 1;
            return Err(RunError::NoRoom);
        };
        let (domain, budget) = self.start(name).inspect_err(|_| self.failed += 1)?;
        self.number += 1;
        self.started += 1;
        self.jobs[free] = Some(Job {
            number: self.number,
            name,
            domain,
            budget,
        });
        Ok(self.number)
    }

    /// `start` has said it, before the program could write.
    fn announce(&mut self, _number: u32) -> fmt::Result {
        Ok(())
    }

    /// Waits for program `number` to end, or for the attention key, and takes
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
            // It may be about to end: give it a moment to.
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
        // It ends, however it would not, and everything it took comes back.
        destroy(job.budget).map_err(|_| EndError::Failed)?;
        self.reap();
        Ok(())
    }

    fn has_files(&self) -> bool {
        self.files
    }

    fn file(&mut self, command: FileCommand<'_>) -> Result<(), Refusal> {
        self.files_there()?;
        let interrupt = self.interrupt;
        self.attended(|shell| storage::run(command, FILES, interrupt, shell))
    }

    fn has_stick(&self) -> bool {
        self.stick
    }

    fn stick(&mut self, folder: &str) -> Result<(), Refusal> {
        if !self.stick {
            return Err(Refusal::Said("there is no USB"));
        }
        let interrupt = self.interrupt;
        self.attended(|shell| stick::run(folder, STICK, interrupt, shell))
    }

    fn copy(&mut self, from: &str, to: Destination<'_>) -> Result<(), Refusal> {
        if !self.stick {
            return Err(Refusal::Said("there is no USB"));
        }
        self.files_there()?;
        let interrupt = self.interrupt;
        self.attended(|shell| stick::copy(from, to, STICK, FILES, interrupt, shell))
    }

    fn volumes(&mut self) -> Result<(), Refusal> {
        let sources = volumes::Sources {
            files: self.files.then_some(FILES),
            off: self.off.files_off(),
            stick: self.stick.then_some(STICK),
            argument: self.argument,
        };
        let interrupt = self.interrupt;
        self.attended(|shell| volumes::run(sources, interrupt, shell))
    }

    fn has_clock(&self) -> bool {
        self.argument & WITH_TLS != 0
    }

    fn date(&mut self, command: DateCommand) -> Result<(), Refusal> {
        if self.argument & WITH_TLS == 0 {
            return Err(Refusal::Said("there is no clock to set"));
        }
        date::run(command, TLS_CLOCK, self)
    }

    fn has_network(&self) -> bool {
        self.network
    }

    fn net(&mut self, command: NetCommand<'_>) -> Result<(), Refusal> {
        if !self.network {
            return Err(Refusal::Said("there is no network"));
        }
        if matches!(command, NetCommand::Fetch(..)) && self.off.files_off() {
            return Err(Refusal::Said(FILES_OFF));
        }
        let (files, interrupt) = (self.files.then_some(FILES), self.interrupt);
        // `fetch https://` needs the image, the generator and the clock; not every kernel has them.
        let image = self.boot.image("tls");
        let index = self.boot.entries().position(|(n, _)| n == "tls").unwrap_or(0);
        let tls = (self.argument & WITH_TLS != 0 && !image.is_empty()).then_some(network::Tls { image, faults: self.faults, badge: index as u64 });
        self.attended(|shell| network::run(command, NETWORK, files, interrupt, tls, shell))
    }

    fn stats(&mut self) -> fmt::Result {
        self.reap();
        let (started, ended, failed, taken_back) =
            (self.started, self.ended, self.failed, self.taken_back);
        writeln!(
            self,
            "programs: {started} started, {ended} ended, {failed} refused"
        )?;
        writeln!(self, "console take-backs: {taken_back}")?;
        match self.console.stats() {
            Ok([bytes_in, bytes_out, dropped, resets]) => {
                writeln!(self, "console: {bytes_in} bytes in, {bytes_out} out")?;
                writeln!(self, "console: {dropped} dropped, {resets} resets")?;
            }
            Err(_) => writeln!(self, "console: no counters")?,
        }
        // Where each Ctrl-C went: one that is kept came between a program's
        // prompt and its read.
        match self.console.interrupts() {
            Ok([read, watch, kept]) => writeln!(
                self,
                "console: interrupts: {read} to a read, {watch} to a watch, {kept} kept"
            ),
            Err(_) => Ok(()),
        }
    }
}

fn setup(argument: u64) -> Result<Jobs, Error> {
    let boot = Boot::read()?;
    // What this program was given is where an answer's capabilities must not
    // be told to go (`user::slots`).
    for slot in [CONSOLE, abi::boot::INFO_SLOT as u64] {
        user::slots::reserve(slot);
    }
    for (with, slot) in [(WITH_FILES, FILES), (WITH_OFF, OFF_ASK), (WITH_OFF, OFF_ANSWER), (WITH_NETWORK, NETWORK), (WITH_STICK, STICK), (WITH_TLS, TLS_ENTROPY), (WITH_TLS, TLS_CLOCK)] {
        if argument & with != 0 {
            user::slots::reserve(slot);
        }
    }
    for (name, slot) in boot.entries() {
        if !boot.image(name).is_empty() {
            user::slots::reserve(slot);
        }
    }
    let interrupt = create_notification(BUDGET)?;
    let console = Client { endpoint: CONSOLE };
    console.watch(interrupt, 1).map_err(|_| Error::Refused)?;
    let faults = hear_crashes(&boot)?;
    Ok(Jobs {
        console,
        boot,
        interrupt,
        jobs: [None; RUNNING],
        running_most: if argument & WITH_USB != 0 { RUNNING_WITH_USB } else { RUNNING },
        number: 0,
        faults,
        lent: None,
        started: 0,
        ended: 0,
        failed: 0,
        taken_back: 0,
        argument,
        files: argument & WITH_FILES != 0,
        off: State::On,
        network: argument & WITH_NETWORK != 0,
        stick: argument & WITH_STICK != 0,
        log: None,
    })
}

/// In `full`, where the files are and what of the boot options must be known:
/// said on the shell's own screen, which keeps it, unlike the kernel's lines.
fn say_files(out: &mut impl Write, argument: u64) -> core::fmt::Result {
    use user::link::shell::*;
    if argument & SAYS_FILES == 0 {
        return Ok(());
    }
    let note = argument >> NOTE_SHIFT & NOTE_MASK;
    // Of the laptop's drive, or any NVMe drive, writing is said outright: it
    // is not the drive's ordinary state in this kernel.
    let access = match (argument & READ_ONLY != 0, argument & ON_NVME != 0) {
        (true, _) => ", read-only",
        (false, true) => "; files on it can be written",
        (false, false) => "",
    };
    let disk = if argument & ON_NVME != 0 { "the NVMe drive" } else { "the virtio disk" };
    if argument & WITH_FILES != 0 {
        writeln!(out, "files: on {disk}{access}")?;
    } else if note == NOTE_OFF {
        writeln!(out, "files: none; nvme=off is set, so no NVMe drive is used")?;
    } else {
        writeln!(out, "files: none")?;
    }
    match note {
        NOTE_NOT_OPENED => writeln!(out, "note: Secure Boot: NACRE.CFG is not read; nvme=off in it has no effect"),
        NOTE_CUT => writeln!(out, "note: NACRE.CFG was cut or not read; the NVMe drive is NOT switched off"),
        NOTE_UNKNOWN => writeln!(out, "note: NACRE.CFG has words not understood; the NVMe drive is NOT off"),
        _ => Ok(()),
    }
}

user::program!(main);

fn main(argument: usize) {
    let mut jobs = match setup(argument as u64) {
        Ok(jobs) => jobs,
        Err(error) => {
            println!("shell: WRONG, could not start: {error:?}");
            return;
        }
    };
    let console = jobs.console;
    let mut shell = Shell::new();
    const BUILD: &str = env!("NACRE_BUILD_LINE");
    let mut said = writeln!(jobs, "nacre shell; type help")
        .and_then(|()| if BUILD.is_empty() { Ok(()) } else { writeln!(jobs, "{}", core::hint::black_box(BUILD)) })
        .and_then(|()| say_files(&mut jobs, argument as u64))
        .and_then(|()| shell.start(&mut jobs));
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

const _: () = assert!(user::mapping::apart(&[
    &[STACK],
    user::boot::SPOTS,
    user::files::SPOTS,
    user::net::SPOTS,
    network::SPOTS,
    user::spawn::SPOTS,
    user::stick::SPOTS,
]));
