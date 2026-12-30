//! The shell (docs/terminal.md): built-ins over the embedded programs. What it
//! runs is lent the console and has the terminal until it ends or the
//! attention key, Ctrl-], is pressed; then the shell takes it back with `REVOKE`, which
//! needs nothing from the program.
//!
//! A program may also be a file (`run /path`, `docs/design-posix.md` 4): the
//! shell reads it, and the loader's checks are the same as for an embedded
//! one. It is given the console and a budget, and nothing else.
#![no_std]
#![no_main]

extern crate alloc;

use user::mapping::Spot;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicU8, Ordering::Relaxed};

use console::shell::{DateCommand, Destination, ERROR, EndError, Failure as Refusal, FileCommand, Launch, NetCommand, PLAIN, RunError, Shell, System, words};
use nacre_supervise::off::{Report, State, Step};
use user::boot::Boot;
use user::link::shell::{
    CONSOLE, DISK_IN_DOUBT, FILES, LENT_CONSOLE, NETWORK, OFF_ANSWER, OFF_ASK, TLS_CLOCK, TLS_ENTROPY, WITH_FILES, WITH_NETWORK, WITH_OFF, WITH_STICK, WITH_TLS, WITH_USB,
};
use user::rights::{self, GRANT, SEND, SPEND};
use nacre_linker::Library;
use user::spawn::{Failure, Give, Program, spawn_prepared};
use user::start;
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
/// The first stack of a program that is a file: 512 KiB, which C that
/// recurses to a limit of its own, as Lua does, needs.
const FILE_STACK_PAGES: u64 = 128;
/// The place of the first handed file in a program's capability table; its
/// runtime hands places out from the top.
const FIRST_FILE: u64 = 1;

/// Where the status pages of the programs that have one are read, a page for
/// each job, and where a program file is while it is loaded.
const STATUSES: Spot = user::spot!(0x2200_0000, RUNNING * 4096);
// A handed file is read here too, after its length: a page more.
const IMAGE: Spot = user::spot!(0x4000_0000, storage::PROGRAM_MOST as usize + 4096);
/// Where the libraries of a program are while it is loaded, one after another.
const LIBRARIES: [Spot; console::shell::LIBS] = [
    user::spot!(0x4800_0000, PART),
    user::spot!(0x4900_0000, PART),
    user::spot!(0x4a00_0000, PART),
    user::spot!(0x4b00_0000, PART),
];
const PART: usize = storage::PROGRAM_MOST as usize + 4096;
/// The names a fault's badge stands for: the images', and after them one for
/// each job that is a file.
const NAMED: usize = abi::boot::MAX_IMAGES + RUNNING;

/// The names of the images, by their place in the boot information, for that
/// thread: written before it starts. A fault's badge is the job's number above
/// the image's place.
static NAMES: [[AtomicU8; abi::NAME_BYTES]; NAMED] = [const { [const { AtomicU8::new(0) }; abi::NAME_BYTES] }; NAMED];

fn keep_name(at: usize, name: &[u8]) {
    if let Some(stored) = NAMES.get(at) {
        for (i, byte) in stored.iter().enumerate() {
            byte.store(name.get(i).copied().unwrap_or(0), Relaxed);
        }
    }
}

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
    for (i, (name, _)) in boot.entries().enumerate() {
        keep_name(i, name.as_bytes());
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
    name: Name,
    /// The status page, mapped at this job's place in `STATUSES`, if the
    /// program was told where one is.
    status: Option<u64>,
    domain: u64,
    /// The program's budget, which pays for it and all it makes: destroying
    /// it ends the program and takes everything back.
    budget: u64,
}

/// What a job is called: the image's name, or the last part of the file's
/// path, as much of it as the kernel keeps of a domain's.
#[derive(Clone, Copy)]
struct Name {
    bytes: [u8; abi::NAME_BYTES],
    length: usize,
}

impl Name {
    /// A file's name is anyone's to choose: what is not printable ASCII is
    /// shown as `?`.
    fn new(name: &str) -> Name {
        let mut bytes = [0; abi::NAME_BYTES];
        let mut length = 0;
        for (to, from) in bytes.iter_mut().zip(name.bytes()) {
            *to = if matches!(from, b' '..=b'~') { from } else { b'?' };
            length += 1;
        }
        Name { bytes, length }
    }

    fn text(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.length]).unwrap_or("?")
    }
}

/// What a program is started from and with.
struct Start<'a> {
    name: Name,
    image: &'a [u8],
    /// The place of its name in `NAMES`.
    index: usize,
    /// Pages of its budget.
    pages: usize,
    /// Its arguments, if it is to be told them, and where its exit code goes.
    arguments: Option<&'a [&'a [u8]]>,
    /// Its job's place in `jobs`.
    place: usize,
    /// What `--read` hands it: (the path as typed, the object).
    files: &'a [(&'a str, u64)],
    /// What `--lib` names, read and checked.
    libraries: &'a [Joined<'a>],
}

/// A shared library to be joined to a program.
struct Joined<'a> {
    /// What `dlopen` finds it by: its soname, or the name of its file.
    name: &'a [u8],
    library: Library<'a>,
}

/// The bytes of addresses a program's image and its libraries take.
type Taken = (u64, u64);

/// Where the `n`th library of a program goes, which needs `span` bytes: at
/// random, on none of `taken`. A shell with no seed puts them where no program
/// that is not moved reaches. `None` if no place was found.
fn somewhere(n: usize, span: u64, taken: &[Taken]) -> Option<u64> {
    let limits = loader::Limits::NACRE;
    let clear = |base: u64| taken.iter().all(|&(from, to)| base + span <= from || base >= to);
    let fixed = limits.user_base + loader::place::IMAGES.0 + (n as u64 + 1) * nacre_linker::SPAN_MOST;
    match user::aslr::library(span) {
        None => Some(fixed).filter(|&base| clear(base)),
        // One try in thousands meets the program or another library.
        Some(first) => core::iter::once(first)
            .chain((0..8).filter_map(|_| user::aslr::library(span)))
            .find(|&base| clear(base)),
    }
}

/// Maps `libraries` into `child`, out of `budget`, joined to `image`, which is
/// loaded at `slide` from where it was linked: what the start block says of
/// each, and the functions to run before `main`.
#[allow(clippy::type_complexity)]
fn join<'a>(
    child: u64,
    budget: u64,
    image: &'a [u8],
    slide: u64,
    libraries: &[Joined<'a>],
) -> Result<(alloc::vec::Vec<alloc::vec::Vec<(&'a [u8], u64)>>, alloc::vec::Vec<u64>), Error> {
    let machine = user::spawn::MACHINE;
    // All of this was done once before the program was made, and said.
    let lent = nacre_linker::exports(image, machine, slide).map_err(|_| Error::Invalid)?;
    let parsed = loader::parse(image, machine, &loader::Limits::NACRE).map_err(|_| Error::Invalid)?;
    let (low, high) = parsed.span();
    let mut taken = alloc::vec![(low + slide, high + slide)];
    let (mut exports, mut starts) = (alloc::vec::Vec::new(), alloc::vec::Vec::new());
    for (n, joined) in libraries.iter().enumerate() {
        let span = joined.library.span();
        let base = somewhere(n, span, &taken).ok_or(Error::Invalid)?;
        taken.push((base, base + span));
        let linked = joined.library.link(base, &lent).map_err(|_| Error::Invalid)?;
        for piece in &linked.pieces {
            user::spawn::map_segment(
                child, budget, piece.address, piece.pages, piece.offset, piece.data, &piece.writes, piece.access,
            )?;
        }
        exports.push(linked.exports);
        starts.extend(linked.starts);
    }
    Ok((exports, starts))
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
    /// Says how a program that has a status page ended, and drops the page.
    /// One that faulted or was ended has been spoken of already, and has no
    /// code to believe.
    fn say_exit(&mut self, job: Job, place: usize) {
        let Some(page) = job.status else {
            return;
        };
        if let Ok(info) = domain_info(job.domain)
            && info.state == abi::domain::state::ENDED
            && matches!(info.how, abi::domain::how::EXIT | abi::domain::how::LAST_THREAD)
        {
            // SAFETY: `prepare` mapped the page there, and its budget has not
            // been destroyed: its domain can still be asked.
            let code = unsafe { start::exit_code(STATUSES.here() + place * 4096) };
            let (number, name) = (job.number, job.name.text());
            let _ = match code {
                Some(code) => writeln!(self, "{number} {name} exited with code {code}"),
                None => writeln!(self, "{number} {name} ended without an exit code"),
            };
        }
        // Gone already with its budget, if that was destroyed.
        let _ = delete(page);
    }

    /// Forgets the programs that have ended.
    fn reap(&mut self) {
        for place in 0..RUNNING {
            if let Some(job) = self.jobs[place]
                && ended(job.domain)
            {
                self.say_exit(job, place);
                if let Err(error) = reclaim(job) {
                    println!("shell: WRONG, could not reclaim {}: {error:?}", job.name.text());
                }
                self.jobs[place] = None;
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

    /// Starts a program: returns the capabilities to its domain, its budget
    /// and, if it has one, its status page.
    fn start(&mut self, start: &Start<'_>) -> Result<(u64, u64, Option<u64>), RunError> {
        let name = start.name.text();
        let lent = derive(CONSOLE, SEND | GRANT, LENT).map_err(|_| RunError::Failed)?;
        let budget = match split(BUDGET, start.pages) {
            Ok(budget) => budget,
            Err(error) => {
                let _ = delete(lent);
                return Err(why(error));
            }
        };
        // The console, the budget and the files of the command line, and
        // nothing else.
        let mut capabilities = alloc::vec![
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
        for (i, &(_, memory)) in start.files.iter().enumerate() {
            capabilities.push(Give { from: memory, to: FIRST_FILE + i as u64, rights: rights::READ, badge: 0 });
        }
        let program = Program {
            name,
            image: start.image,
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
        // A file's program is a stranger: it gets room for what deep code asks.
        let stack = match start.index {
            index if index >= abi::boot::MAX_IMAGES => FILE_STACK_PAGES,
            _ if name == "tls" => nacre_tlswire::STACK_PAGES,
            _ => user::spawn::STACK_PAGES,
        };
        keep_name(start.index, name.as_bytes());
        let (arguments, index, place, files) = (start.arguments, start.index, start.place, start.files);
        let (image, libraries) = (start.image, start.libraries);
        let mut status = None;
        let started = spawn_prepared(&program, budget, stack, &mut |child| {
            let badge = u64::from(number) << 8 | index as u64;
            if let Err(error) = fault_handler(child, faults, badge) {
                println!("shell: WRONG, could not handle its faults: {error:?}");
            }
            let mut argument = 0;
            if let Some(arguments) = arguments {
                let mut handles = alloc::vec![
                    start::Handle { name: "console", kind: start::kind::CONSOLE, slot: LENT_CONSOLE, rights: (SEND | GRANT) as u32 },
                    start::Handle { name: "budget", kind: start::kind::BUDGET, slot: abi::BUDGET_SLOT as u64, rights: SPEND as u32 },
                ];
                for (i, &(path, _)) in files.iter().enumerate() {
                    let slot = FIRST_FILE + i as u64;
                    handles.push(start::Handle { name: path, kind: start::kind::FILE, slot, rights: rights::READ as u32 });
                }
                let page = STATUSES.part(place * 4096, 4096);
                let (exports, starts) = if libraries.is_empty() {
                    Default::default()
                } else {
                    join(child, budget, image, user::spawn::child_slide(), libraries)?
                };
                let mapped: alloc::vec::Vec<start::Library<'_>> = libraries
                    .iter()
                    .zip(&exports)
                    .map(|(joined, exports)| start::Library { name: joined.name, exports })
                    .collect();
                let libraries = start::Libraries { mapped: &mapped, starts: &starts };
                let (address, held) = start::prepare_with(child, budget, arguments, &handles, &libraries, page)?;
                argument = address;
                status = Some(held);
            }
            let _ = writeln!(console, "started {number}");
            Ok(argument)
        });
        match started {
            Ok(spawned) => {
                let _ = delete(spawned.thread);
                self.lent = Some(lent);
                Ok((spawned.child, budget, status))
            }
            Err(failure) => {
                // Whatever was made of it goes too.
                let _ = destroy(budget);
                let _ = delete(budget);
                if let Some(status) = status {
                    let _ = delete(status);
                }
                let _ = revoke(lent);
                let _ = delete(lent);
                match failure {
                    Failure::Call(e) => Err(why(e.error)),
                    _ => Err(RunError::Failed),
                }
            }
        }
    }

    /// A free place for one more program.
    fn free_place(&mut self) -> Option<usize> {
        self.jobs[..self.running_most].iter().position(Option::is_none)
    }

    /// Starts `start` and keeps it among the jobs.
    fn take_on(&mut self, start: &Start<'_>) -> Result<u32, RunError> {
        let (domain, budget, status) = self.start(start).inspect_err(|_| self.failed += 1)?;
        self.number += 1;
        self.started += 1;
        self.jobs[start.place] = Some(Job {
            number: self.number,
            name: start.name,
            status,
            domain,
            budget,
        });
        Ok(self.number)
    }

    /// The image of that name, if it is for `run`, and its place.
    fn embedded(&self, name: &str) -> Option<(&'static [u8], usize)> {
        let index = self.boot.entries().position(|(n, _)| n == name)?;
        self.runs(name).then(|| (self.boot.image(name), index))
    }

    /// Prints why a program file is not one this shell starts.
    fn not_a_program(&mut self, why: core::fmt::Arguments<'_>) -> Refusal {
        self.failed += 1;
        match writeln!(self, "{ERROR}not a program: {why}{PLAIN}") {
            Ok(()) => Refusal::Reported,
            Err(_) => Refusal::Print,
        }
    }

    /// Reads what `--read` names, one object each, into `files`. The IMAGE
    /// spot is free again when this returns.
    fn hand_over<'a>(&mut self, launch: &Launch<'a>, files: &mut alloc::vec::Vec<(&'a str, u64)>) -> Result<(), Refusal> {
        let interrupt = self.interrupt;
        let mut left = storage::PROGRAM_MOST;
        for path in launch.reads.iter().copied().flatten() {
            let file = self.attended(|_| storage::read_handed(path, FILES, interrupt, IMAGE, left))?;
            left -= file.bytes as u64;
            files.push((path, file.memory));
        }
        Ok(())
    }

    /// Reads what `--lib` names into its part of `LIBRARIES`, where each
    /// stays mapped until its capability is deleted.
    fn read_libraries<'a>(
        &mut self,
        launch: &Launch<'a>,
        libraries: &mut alloc::vec::Vec<(&'a str, storage::ProgramFile)>,
    ) -> Result<(), Refusal> {
        let interrupt = self.interrupt;
        let mut left = storage::PROGRAM_MOST;
        for (n, path) in launch.libs.iter().copied().flatten().enumerate() {
            let file = self.attended(|_| storage::read_library(path, FILES, interrupt, LIBRARIES[n], left))?;
            left -= file.bytes as u64;
            libraries.push((path, file));
        }
        Ok(())
    }

    /// Prints why `library` is not joined to the program called `program`.
    fn not_joined(&mut self, library: &[u8], why: nacre_linker::Refusal<'_>, program: &str) -> Refusal {
        self.failed += 1;
        let said = write!(self, "{ERROR}")
            .and_then(|()| console::shell::print_bytes(self, library, false))
            .and_then(|()| self.write_char(' '))
            .and_then(|()| why.say(self, program))
            .and_then(|()| writeln!(self, "{PLAIN}"));
        match said {
            Ok(()) => Refusal::Reported,
            Err(_) => Refusal::Print,
        }
    }

    /// Checks each library that was read against the program in `image`, which
    /// is called `program`, and says what is wrong with one before anything is
    /// made for the program.
    fn check_libraries<'a>(
        &mut self,
        read: &[(&'a str, storage::ProgramFile)],
        image: &'a [u8],
        program: &str,
    ) -> Result<alloc::vec::Vec<Joined<'a>>, Refusal> {
        let mut joined: alloc::vec::Vec<Joined<'a>> = alloc::vec::Vec::new();
        if read.is_empty() {
            return Ok(joined);
        }
        let lent = nacre_linker::exports(image, user::spawn::MACHINE, 0)
            .map_err(|why| self.not_joined(program.as_bytes(), why, program))?;
        if lent.is_empty() {
            return Err(self.cannot(format_args!("{program} takes no libraries: it was not linked to lend them its names")));
        }
        // What the start block holds of their names, and leaves room for.
        let mut listed = 0;
        for (n, &(path, ref file)) in read.iter().enumerate() {
            // SAFETY: `read_library` left `bytes` bytes mapped there, which
            // nothing writes until the capability is deleted, after the
            // program has started.
            let bytes: &'a [u8] =
                unsafe { core::slice::from_raw_parts(LIBRARIES[n].here() as *const u8, file.bytes) };
            let by_path = nacre_posix::path::last(path.as_bytes());
            let library = Library::parse(bytes, user::spawn::MACHINE).map_err(|why| self.not_joined(by_path, why, program))?;
            // At no address in particular: what would refuse it at any.
            let linked = library.link(1 << 40, &lent).map_err(|why| self.not_joined(by_path, why, program))?;
            listed += linked.exports.iter().map(|(name, _)| name.len() + 17).sum::<usize>() + linked.starts.len() * 8;
            if listed > nacre_start::MOST / 2 {
                return Err(self.cannot(format_args!("the libraries have too many names, or start functions")));
            }
            // The name a soname says, which is the file's, and so anyone's.
            let name = library.name().unwrap_or(by_path);
            if joined.iter().any(|j| j.name == name) {
                return Err(self.cannot(format_args!("two of the libraries have one name")));
            }
            joined.push(Joined { name, library });
        }
        Ok(joined)
    }

    /// Prints why the program is not started with what it was to have.
    fn cannot(&mut self, why: core::fmt::Arguments<'_>) -> Refusal {
        self.failed += 1;
        match writeln!(self, "{ERROR}{why}{PLAIN}") {
            Ok(()) => Refusal::Reported,
            Err(_) => Refusal::Print,
        }
    }

    /// `launch` of a file that has been read.
    #[allow(clippy::too_many_arguments)]
    fn launch_file(
        &mut self,
        launch: &Launch<'_>,
        image: &[u8],
        files: &[(&str, u64)],
        read: &[(&str, storage::ProgramFile)],
        arguments: &[&[u8]],
        pages: usize,
        place: usize,
    ) -> Result<u32, Refusal> {
        // The file is anyone's: the loader's checks, before anything is made
        // for it, and said here in words.
        match loader::parse(image, user::spawn::MACHINE, &loader::Limits::NACRE) {
            Err(error) => return Err(self.not_a_program(format_args!("{error:?}"))),
            // Its addresses are random, as other programs' are.
            Ok(parsed) if !parsed.position_independent() => {
                return Err(self.not_a_program(format_args!("not position independent")));
            }
            Ok(parsed) if !loader::place::placeable(&loader::Limits::NACRE, parsed.span(), FILE_STACK_PAGES) => {
                return Err(self.not_a_program(format_args!("its segments are too far apart to be placed at random")));
            }
            // What its own pages and its first stack take, before anything it
            // allocates.
            Ok(parsed) => {
                let (low, high) = parsed.span();
                let least = (high - low).div_ceil(4096) + FILE_STACK_PAGES;
                if (pages as u64) < least {
                    self.failed += 1;
                    let kib = least * 4;
                    return Err(match writeln!(self, "{ERROR}too little memory: this program and its stack need more than {kib} KiB (--mem){PLAIN}") {
                        Ok(()) => Refusal::Reported,
                        Err(_) => Refusal::Print,
                    });
                }
            }
        }
        let name = launch.program.trim_end_matches('/').rsplit('/').next().unwrap_or("?");
        let libraries = self.check_libraries(read, image, name)?;
        // Their pages come out of the program's budget too.
        let theirs: u64 = libraries.iter().map(|l| l.library.pages()).sum();
        if theirs >= pages as u64 {
            return Err(self.cannot(format_args!("too little memory for this program and its libraries (--mem)")));
        }
        let start = Start {
            name: Name::new(name),
            image,
            index: abi::boot::MAX_IMAGES + place,
            pages,
            arguments: Some(arguments),
            place,
            files,
            libraries: &libraries,
        };
        self.take_on(&start).map_err(|error| match error {
            RunError::NoRoom => Refusal::Said("no room to start it: no memory, thread or domain is free (--mem comes out of the shell's 16 MiB)"),
            other => run_said(other),
        })
    }
}

/// `RunError` as what `launch` says.
fn run_said(error: RunError) -> Refusal {
    Refusal::Said(match error {
        RunError::NoSuchProgram => "no such program",
        RunError::NoRoom => "no room to start it",
        RunError::Failed => "could not start it",
    })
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
            each(job.number, job.name.text());
        }
    }

    fn run(&mut self, name: &str) -> Result<u32, RunError> {
        self.reap();
        let Some((image, index)) = self.embedded(name) else {
            return Err(RunError::NoSuchProgram);
        };
        let Some(place) = self.free_place() else {
            self.failed += 1;
            return Err(RunError::NoRoom);
        };
        self.take_on(&Start { name: Name::new(name), image, index, pages: PAGES, arguments: None, place, files: &[], libraries: &[] })
    }

    fn launch(&mut self, launch: Launch<'_>) -> Result<u32, Refusal> {
        self.reap();
        if launch.is_file() || launch.reads[0].is_some() || launch.libs[0].is_some() {
            self.files_there()?;
        }
        if !launch.is_file() && launch.libs[0].is_some() {
            return Err(Refusal::Said("only a program from a file takes libraries"));
        }
        let embedded = if launch.is_file() {
            None
        } else {
            Some(self.embedded(launch.program).ok_or(Refusal::Said("no such program"))?)
        };
        let Some(place) = self.free_place() else {
            self.failed += 1;
            return Err(run_said(RunError::NoRoom));
        };
        // The path as typed, then the words after it.
        let mut arguments = alloc::vec::Vec::new();
        arguments.push(launch.program.as_bytes());
        arguments.extend(words(launch.arguments).map(str::as_bytes));
        let pages = launch.mem.map_or(PAGES, |bytes| bytes.div_ceil(4096) as usize);
        let mut files = alloc::vec::Vec::new();
        let started = self.hand_over(&launch, &mut files).and_then(|()| {
            if let Some((image, index)) = embedded {
                let start = Start { name: Name::new(launch.program), image, index, pages, arguments: Some(&arguments), place, files: &files, libraries: &[] };
                return self.take_on(&start).map_err(run_said);
            }
            let interrupt = self.interrupt;
            let file = self.attended(|_| storage::read_program(launch.program, FILES, interrupt, IMAGE))?;
            // SAFETY: `read_program` left `bytes` bytes mapped there, which
            // nothing writes until the capability is deleted below.
            let image = unsafe { core::slice::from_raw_parts(IMAGE.here() as *const u8, file.bytes) };
            let mut libraries = alloc::vec::Vec::new();
            let started = self.read_libraries(&launch, &mut libraries).and_then(|()| {
                self.launch_file(&launch, image, &files, &libraries, &arguments, pages, place)
            });
            // The program has its own copy.
            for (_, library) in libraries {
                let _ = delete(library.memory);
            }
            let _ = delete(file.memory);
            started
        });
        // The program, if there is one, holds what was handed to it.
        for (_, memory) in files {
            let _ = delete(memory);
        }
        started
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
        // Only where there is a screen and it has been drawn on.
        if let Ok([last, longest, count]) = self.console.pictures()
            && count != 0
        {
            writeln!(self, "console: screen drawn {count} times, last {last} us, longest {longest} us")?;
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
    &[STACK, STATUSES, IMAGE],
    &LIBRARIES,
    user::boot::SPOTS,
    user::files::SPOTS,
    user::net::SPOTS,
    network::SPOTS,
    user::spawn::SPOTS,
    user::stick::SPOTS,
    user::start::SPOTS,
]));
