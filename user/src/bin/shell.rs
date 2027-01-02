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

use alloc::borrow::Cow;
use user::mapping::Spot;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicU8, AtomicUsize, Ordering::Relaxed};

use console::protocol::Then;
use console::policy::Asked;
use console::date::{Network, SERVERS, Settings};
#[cfg(feature = "stick-save")]
use console::shell::Sources;
use console::shell::{AliasCommand, At, Command, DateCommand, Destination, ERROR, EndError, Failure as Refusal, FileCommand, FreeNow, Launch, LibraryCommand, NetCommand, PLAIN, RunError, SHELLS, Shell, System, print_bytes, words};
use nacre_supervise::off::{Report, State, Step};
use user::boot::Boot;
use user::link::shell::{
    CONSOLE, DISK_IN_DOUBT, FILES, LENT_CONSOLE, NETWORK, OFF_ANSWER, OFF_ASK, CLOCK, ENTROPY, WITH_CLOCK, WITH_ENTROPY, WITH_FILES, WITH_NETWORK, WITH_OFF, WITH_STICK, WITH_TLS, WITH_USB,
};
use user::rights::{self, GRANT, SEND, SPEND};
use nacre_linker::{Joined, Library, Unjoined, Wiring, wire};
use user::spawn::{Failure, Give, Program, spawn_linked, spawn_prepared};
use user::start;
use user::stream;
use user::terminal::{Client, Input, LENT};
use user::{
    BUDGET, Error, Fault, NEVER, allocate, clock, create_endpoint, create_notification,
    create_reply, delete, derive, destroy, domain_info, end_faulted_program, fault_handler, map,
    println, receive, reply, revoke, signal, split, thread_create, thread_start, wait_until,
};

#[path = "shell/storage.rs"]
mod storage;
#[path = "shell/library.rs"]
mod library;
#[path = "shell/date.rs"]
mod date;
#[path = "shell/network.rs"]
mod network;
#[path = "shell/nettime.rs"]
mod nettime;
#[path = "shell/stick.rs"]
mod stick;
#[path = "shell/alias.rs"]
mod alias;
#[path = "shell/volumes.rs"]
mod volumes;
#[path = "shell/policy.rs"]
mod policy;
#[path = "shell/remembered.rs"]
mod remembered;
#[path = "shell/translation.rs"]
mod translation;
#[path = "shell/wasm_run.rs"]
mod wasm_run;
#[path = "shell/waiting.rs"]
mod waiting;
#[path = "shell/desktop.rs"]
mod desktop;
#[path = "shell/undo.rs"]
mod undo;
#[path = "shell/space.rs"]
mod space;
#[path = "shell/parts.rs"]
mod parts;
use console::space::{Deed, How};
use volumes::Place;
use user::stick::wiring::SHELL as STICK;

/// What each program the shell runs may have the kernel use for it: 2 MiB.
const PAGES: usize = 512;
/// The pages of the budget the shell was given, as its argument says: every
/// program it starts is paid from it.
static POOL: AtomicUsize = AtomicUsize::new(user::link::shell::PAGES);
fn pool() -> usize {
    POOL.load(Relaxed)
}
/// What follows a refusal for memory, with the numbers of now.
fn free_now() -> FreeNow {
    FreeNow(free_pages() / 256, pool() / 256)
}
/// The most programs running at once.
const RUNNING: usize = 8;
/// The most in a kernel with the USB programs, which leave that many of the
/// kernel's domains (`docs/design-one-kernel.md` 4.3).
const RUNNING_WITH_USB: usize = 2;
/// The most in a desktop with a USB keyboard and mouse, which has no network
/// and no stick (docs/design-ui.md 6.2, kernel B).
const RUNNING_DESK_USB: usize = 5;
/// Said when a window is opened while the screen shows the text.
const WINDOW_UNSEEN: &str = "its window: Ctrl-] shows it, Alt-Tab goes to the next, Ctrl-\\ comes back here";
/// What became of a file of settings that was to be saved.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kept {
    Yes,
    No,
    /// The last step got no answer that says either.
    Unknown,
}
/// Said of it then.
const SAVE_UNKNOWN: &str = "saving got no answer: it may or may not be saved on the pool; it holds until the next start at least";
/// With a desktop, how long the shell waits for the answer of one call to the
/// file service. Above the 135 s the root task allows a `SYNC`, which is
/// several calls of the driver (`docs/storage-waits.md`), so that a slow disk
/// or a stick does not meet it. A restart of the disk's driver can take
/// longer: the command then says that it is not known what became of it.
#[cfg(not(feature = "desk-test"))]
const FILE_PATIENCE_NS: u64 = 150_000_000_000;
/// The test build's, shorter than its file service stalls.
#[cfg(feature = "desk-test")]
const FILE_PATIENCE_NS: u64 = 10_000_000_000;
/// After a call that was given up on, how long the next command waits to hear
/// whether the service answers again.
const FILE_PROBE_NS: u64 = 5_000_000_000;
/// How often the shell looks whether its foreground program has ended: there
/// is no way to wait for that and for the attention key at once.
const LOOK_NS: u64 = 20_000_000;
/// Between two asks for what a ring still holds, while the port is behind.
const DRAIN_NS: u64 = 4_000_000;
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
/// Where an ended program's page of hidden files is read.
const NOTED: Spot = user::spot!(0x2300_0000, nacre_posix::notes::BYTES);
// A handed file is read here too, after its length: a page more.
const IMAGE: Spot = user::spot!(0x4000_0000, storage::PROGRAM_MOST as usize + 4096);
/// Where the WebAssembly runner is while it is loaded (part 3 of `docs/design-wasm-programs.md`): a compiled component is in `IMAGE`, and
/// is handed to the runner as a file.
const RUNNER: Spot = user::spot!(0x4c00_0000, storage::PROGRAM_MOST as usize + 4096);
/// Where the translator is read, to be started (`wasm_run.rs`), and the runner and the translator a stick is asked for.
const TOOL: Spot = user::spot!(0x4f00_0000, storage::PROGRAM_MOST as usize + 4096);
/// The one place the runner is found: a fixed path of the pool, never one that a person types or a file names.
const RUNNER_PATH: &str = "/bin/wasm-run";
/// The name a compiled component is handed to the runner under (`start::kind::FILE`): the first of the files, and not a path, so that
/// the runner takes no file given with `--read` for it (the shell itself knows a component by `Start::component`, not by this name).
const COMPONENT: &str = "component";
/// The least `--mem` the runner has been seen to run a component in (hello world and the benchmark of `wasm-guests/cli`: 8 MiB ran,
/// 7 MiB did not: the runner's 1.4 MiB, a fiber stack of 512 KiB, and about 4.4 MiB of heap). A run with less is refused before it starts.
const COMPONENT_LEAST: usize = 8 << 20;
/// The most of a compiled component the runner maps (`wasm/runner/src/run.rs`, `AT`): one number with the runner's, and as much as a program
/// may be (`storage::PROGRAM_MOST`).
const COMPONENT_MOST: usize = nacre_start::COMPONENT_MOST;
const _: () = assert!(COMPONENT_MOST == storage::PROGRAM_MOST as usize);
/// What a run of a compiled component needs in `--mem`, as a line chosen a little above two measured programs (run with the file where it lies, the
/// floor of the shell lowered to 1 MiB): hexyl, a file of 1.6 MiB, ran in 5M and not in 4M; jaq, 6.5 MiB, ran in 9M and not in 8M (it needed 15M when
/// the runner copied the file). `FIXED + 0.9 * file` is 5.4 and 9.85 MiB for them, rounded up to whole MiB, and at least `COMPONENT_LEAST`. The line
/// rests on two programs, and jaq was measured on `-n "1 + 2"`, which reads nothing: a program with real input needs more heap, and says so itself.
/// The file is the shell's and is not in `--mem`.
const COMPONENT_FIXED: usize = 4 << 20;
/// The runner's own file and its start, read out of the shell's memory, beside the file and `--mem`.
const RUNNER_START: usize = 2 << 20;
/// Where the two pictures are while `stats` times a blending.
const BLENDED: Spot = user::spot!(0x6000_0000, 2 * BLENDED_MOST);
const BLENDED_MOST: usize = 16 << 20;

/// Microseconds that laying one picture of `wide` by `high` pixels on another
/// with transparency takes, both in memory of this program's. The memory is
/// taken for the measurement and given back. `None` if there is none for it.
fn blend_time(wide: usize, high: usize) -> Option<u64> {
    let pixels = wide.checked_mul(high).filter(|&n| n > 0 && n <= BLENDED_MOST / 4)?;
    let pages = (2 * pixels * 4).div_ceil(4096);
    let memory = allocate(pages).ok()?;
    let taken = map(memory, BLENDED.at(pages * 4096)).is_ok().then(|| {
        // SAFETY: the pages just mapped, writable, this program's alone, and not used after `memory` is deleted below.
        let both = unsafe { core::slice::from_raw_parts_mut(BLENDED.here() as *mut u32, 2 * pixels) };
        let (under, over) = both.split_at_mut(pixels);
        under.fill(0x0020_4060);
        over.fill(0x00c0_a080);
        let started = clock();
        console::draw::blend(under, core::hint::black_box(over), 128);
        core::hint::black_box(under);
        clock().saturating_sub(started) / 1000
    });
    let _ = delete(memory);
    taken
}

/// What `--mem` a compiled file of `bytes` needs at least, in whole MiB.
fn component_least(bytes: usize) -> usize {
    (COMPONENT_LEAST.max(COMPONENT_FIXED + bytes / 10 * 9)).div_ceil(1 << 20) << 20
}
/// Where the file of `--input` is while it is read (the object is handed over as it is: the length, 8 bytes, and then the file).
const INPUT_AT: Spot = user::spot!(0x4d00_0000, INPUT_MOST + storage::HEADER + 4096);
/// The most of a file `--input` takes: 4 MiB, as much as the translator reads (a component it makes is at most `nacre_start::OUTPUT_MOST`).
const INPUT_MOST: usize = 4 << 20;
/// The name the file of `--input` is handed over under: a `start::kind::FILE`, told from one a person gave with `--read` by the shell,
/// which refuses a `--read` of that name beside it.
const INPUT_NAME: &str = "input";
const OUTPUT_NAME: &str = "output";
/// Where the output of a run is read when the program has ended (and written, once, when it is made ready).
const OUTPUT_AT: Spot = user::spot!(0x4e00_0000, nacre_start::OUTPUT_HEADER + nacre_start::OUTPUT_MOST + 4096);
/// Where the libraries of a program are while it is loaded, one after another.
const LIBRARY_1: Spot = user::spot!(0x4800_0000, PART);
const LIBRARY_2: Spot = user::spot!(0x4900_0000, PART);
const LIBRARY_3: Spot = user::spot!(0x4a00_0000, PART);
const LIBRARY_4: Spot = user::spot!(0x4b00_0000, PART);
const LIBRARIES: [Spot; console::shell::LIBS] = [LIBRARY_1, LIBRARY_2, LIBRARY_3, LIBRARY_4];
/// What a place for a library holds at most: the first is also where `library` reads a program.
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
    /// The number of its derived grant of folders, taken away when it ends.
    folders: Option<u64>,
    /// Whether those folders are a Pearl stick's: the grant is of the stick's own file service.
    pearl: bool,
    /// And of its grant of the stick's.
    on_stick: Option<u64>,
    /// What is kept to remove the hidden files it may leave.
    notes: Option<Notes>,
    /// A compiled WebAssembly component, run by the runner: its name is the component's, and the runner's own code for a file it
    /// refused is said in words.
    component: bool,
    /// The pages `--mem` asked for, or 0.
    asked: usize,
    /// The console was taken back from it (Ctrl-]) before it ended: what it said after that was not shown.
    away: bool,
    /// It has a window, and no console.
    window: Option<desktop::Made>,
}

/// The page a program that may write notes its hidden files in, and what
/// they are removed with when it has ended (`docs/design-posix.md` 8.1).
#[derive(Clone, Copy)]
struct Notes {
    /// The shell's own capability of the page.
    page: u64,
    /// A copy of the capability of the program's grant of folders.
    grant: u64,
    /// Which folders of the grant may be written, the first lowest.
    writable: u8,
}

impl Notes {
    fn drop_both(self) {
        let _ = delete(self.page);
        let _ = delete(self.grant);
    }
}

/// The output of a run: the shell's own capability of the object (the program has a copy of it), and the file it becomes.
struct Output {
    memory: u64,
    /// The path as resolved, for what is said, and as it is for the pool without the first `/`.
    path: alloc::string::String,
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
    /// A line said of it with its number, before it can write.
    said: Option<&'a str>,
    /// What `--read` hands it: (the path as typed, the object).
    files: &'a [(&'a str, u64)],
    /// What `--lib` names, and the system's that are needed, read and checked.
    libraries: &'a [Joined<'a>],
    /// The path each of `libraries` was read from, as `--lib` had it typed; of
    /// one that the system ships and was not given, its name.
    library_paths: &'a [(Cow<'a, str>, storage::ProgramFile)],
    /// The program itself, if it needs libraries.
    needing: Option<&'a Library<'a>>,
    /// What `--read` and `--write` name of the pool.
    folders: Option<&'a Folders>,
    /// The folders `--read` names of the stick.
    on_stick: Option<&'a OnStick>,
    /// The pages the person asked for with `--mem`, or 0.
    asked: usize,
    /// The program is the WebAssembly runner, started for a compiled component (told by what `launch` did, not by a name).
    component: bool,
    /// The memory object of `--output`, which the program is handed to write (`start::kind::OUTPUT`).
    output: Option<u64>,
    /// Whether it is lent the console and told of it. The translator is not: it parses what a stranger wrote, and its words come back in
    /// its output, which the shell cleans before it says them (`wasm_run.rs`).
    console: bool,
    /// It is given a window (`--window`), and then no console.
    window: bool,
}

/// Whether `--write` works in the laptop's writing build. The owner decided
/// that it does, on 2026-12-30 (docs/design-posix.md 9.1). Nowhere else is
/// this said.
const WRITE_IN_THE_WRITING_BUILD: bool = true;

/// The folders and files of the pool that a program is handed: one derived
/// grant of them all.
struct Folders {
    /// The capability the program opens its session with.
    capability: u64,
    number: u64,
    /// What the program opens each as, and whether `--write` gave it, in the
    /// order of the grant's handles.
    paths: alloc::vec::Vec<(alloc::string::String, bool)>,
    /// Whether they are of a Pearl stick's file service and not of the pool's.
    pearl: bool,
    /// Where each is in the pool, in the same order; none of a stick's.
    there: alloc::vec::Vec<alloc::string::String>,
}

/// The folders of the stick that a program is handed to read: one grant of its
/// reader's (`docs/design-posix.md` 8.2).
struct OnStick {
    /// The endpoint of the stick's reader, badged with the grant's number.
    capability: u64,
    number: u64,
    /// What the program opens each as, in the order of the grant.
    paths: alloc::vec::Vec<alloc::string::String>,
}

/// What is said when the shell cannot pay for a start.
const NO_ROOM: &str = "no room to start it: there is not enough memory (--mem comes out of the memory the shell has for programs), or the shell has used its share of domains and threads (each program it starts has one domain and four threads)";
/// What is said when a component that was given no `--mem` cannot be paid for: the 8 MiB is the shell's choice, not the person's.
const NO_ROOM_COMPONENT: &str = "no room to start it: a WebAssembly program is given 8 MiB (for a large one, 2 MiB more than the least it needs: 4 MiB and nine tenths of its file) when nothing says its memory (no --mem, and none in a policy file), and either this shell does not have that much left (it comes out of the memory the shell has for programs; end a program, or wait for one to end), or the shell has used its share of domains and threads (each program it starts has one domain and four threads)";
/// What is said on a machine with much when a program that was not asked for would be paid from what is kept.
const NOT_ASKED: &str = "no room to start it: the memory this shell has for programs not asked for with --mem is taken; with --mem it may have more (a policy file's memory counts as asked for once you have allowed that file, and it names at most 16M)";

/// The most pages the shell could give at once, found by taking and giving back: no call says what is free.
fn free_pages() -> usize {
    let (mut least, mut most) = (0, pool());
    while least < most {
        let middle = (least + most).div_ceil(2);
        match split(BUDGET, middle) {
            Ok(taken) => {
                let _ = delete(taken);
                least = middle;
            }
            Err(_) => most = middle - 1,
        }
    }
    least
}

/// How many places of this program's table of capabilities hold nothing: found by deriving the budget into every one that will take it, and
/// deleting those again.
fn free_places() -> usize {
    let mut made = [0u64; abi::SLOTS];
    let mut count = 0;
    while count < made.len() {
        let Ok(slot) = derive(BUDGET, abi::rights::ALL, 0) else { break };
        made[count] = slot;
        count += 1;
    }
    for &slot in &made[..count] {
        let _ = delete(slot);
    }
    count
}

/// Whether the shell can still have `heap` pages for itself beside the `pages`
/// of a program: both are taken and given back at once. The program's are split
/// off as a budget and not allocated, which would clear them all, gigabytes of
/// them for a large `--mem`.
fn room_for(heap: usize, pages: usize) -> bool {
    // And what the heap's objects take beside their pages.
    let Ok(ours) = user::allocate(heap + heap / 64 + 4) else { return false };
    // No pages of a program's own: the kernel refuses 0 pages, so only the heap is asked for.
    if pages == 0 {
        return user::delete(ours).is_ok();
    }
    let theirs = split(BUDGET, pages);
    let _ = user::delete(ours);
    theirs.is_ok_and(|theirs| delete(theirs).is_ok())
}

/// What is said when no address is found for a library.
const NO_PLACE: &str = "no free place for a library";

/// The libraries the system ships, those that need others first, each with
/// the SHA-256 of its content where this build was told it
/// (`scripts/posix-sysroot.py`): their files are on a volume, and what is there
/// is taken only if it is what was shipped.
const SHIPPED: [(&str, Option<&str>); 2] =
    [("libm.so.1", option_env!("NACRE_LIBM_SHA256")), ("libc.so.1", option_env!("NACRE_LIBC_SHA256"))];

/// Whether `digest`, a SHA-256, is the one that `hex` says, all of it.
fn is_hex(digest: &[u8; 32], hex: &str) -> bool {
    hex.len() == 2 * digest.len()
        && hex.as_bytes().chunks_exact(2).zip(digest.iter().copied()).all(|(pair, byte)| {
            core::str::from_utf8(pair).is_ok_and(|pair| u8::from_str_radix(pair, 16) == Ok(byte))
        })
}

/// What a running program was handed: the paths, as it opens them, each with
/// whether it may write there too, and the libraries mapped into it.
struct Handed {
    /// The file of `--input` and the file `--output` makes, as resolved.
    input: Option<alloc::string::String>,
    output: Option<alloc::string::String>,
    paths: alloc::vec::Vec<(alloc::string::String, bool)>,
    libraries: alloc::vec::Vec<alloc::string::String>,
    /// It was started with a policy that was allowed it.
    remembered: bool,
}

/// The bytes of addresses a program's image and its libraries take.
type Taken = (u64, u64);

/// Where the `n`th library of a program goes, which needs `span` bytes: at
/// random, on none of `taken`. A shell with no seed puts them where no program
/// that is not moved reaches. `None` if no place was found.
fn somewhere(n: usize, span: u64, taken: &[Taken]) -> Option<u64> {
    let limits = loader::Limits::NACRE;
    // With a page that nothing is mapped at between it and each neighbour.
    let clear = |base: u64| taken.iter().all(|&(from, to)| base + span + loader::PAGE <= from || base >= to + loader::PAGE);
    let fixed = limits.user_base + loader::place::IMAGES.0 + (n as u64 + 1) * 2 * nacre_linker::SPAN_MOST;
    match user::aslr::library(span) {
        None => Some(fixed).filter(|&base| clear(base)),
        // A try meets the program or another library seldom: about one in
        // thirty where both are of 1 GiB, which is the most.
        Some(first) => core::iter::once(first)
            .chain((0..8).filter_map(|_| user::aslr::library(span)))
            .find(|&base| clear(base)),
    }
}

/// [`wire`] where the program and the libraries are to be: the libraries at
/// random, on none of each other and not on the program.
fn wire_at<'a>(
    image: &'a [u8],
    slide: u64,
    needing: Option<&Library<'a>>,
    libraries: &[Joined<'a>],
) -> Result<Wiring<'a>, Unjoined<'a>> {
    let read = if needing.is_some() { loader::parse_needing } else { loader::parse };
    let parsed = read(image, user::spawn::MACHINE, &loader::Limits::NACRE)
        .map_err(|why| Unjoined::Refused(None, nacre_linker::Refusal::Image(why), alloc::vec::Vec::new()))?;
    let (low, high) = parsed.span();
    let mut taken = alloc::vec![(low + slide, high + slide)];
    wire(image, user::spawn::MACHINE, slide, needing, libraries, |n, span| {
        let base = somewhere(n, span, &taken)?;
        taken.push((base, base + span));
        Some(base)
    })
}

struct Jobs {
    console: Client,
    /// What the shell prints (docs/design-console-stream.md).
    out: stream::Out,
    boot: Boot,
    /// Signalled by the console when the attention key is pressed.
    interrupt: u64,
    /// A command of the shell\'s own is being watched for it.
    watched: bool,
    jobs: [Option<Job>; RUNNING],
    /// By job number, what a job was handed of the files.
    handed: alloc::vec::Vec<(u32, Handed)>,
    /// Derived grants that are to be taken away and have not been: asked again
    /// at the next `reap`, since the service keeps only so many.
    stale: alloc::vec::Vec<u64>,
    /// As `stale`, of the stick's reader.
    stale_on_stick: alloc::vec::Vec<u64>,
    /// The grants of ended programs on a Pearl stick's file service.
    stale_on_pearl: alloc::vec::Vec<u64>,
    /// What runs that may write are remembered by (`shell/undo.rs`).
    runs: undo::Runs,
    /// How many of `jobs` are used.
    running_most: usize,
    /// The last number given.
    number: u32,
    /// Where the faults of what the shell runs go.
    faults: u64,
    /// The capability the foreground program's console derives from.
    lent: Option<u64>,
    /// There is a desktop (`WITH_DESK`): the console is told who has the
    /// terminal.
    desktop: bool,
    started: u64,
    ended: u64,
    failed: u64,
    /// Compiled programs whose object was sealed before the runner used it (`seal_component`), and how many times the shell then tried to get the right to
    /// write it back and was refused.
    sealed: u64,
    write_refused: u64,
    /// Whether the last start was refused for what is kept for `--mem`.
    kept_back: bool,
    taken_back: u64,
    /// The capabilities of the window of the program being started, for its
    /// job.
    new_window: Option<desktop::Made>,
    /// The start being made has `--term`.
    term_asked: bool,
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
    /// Aliases, and what else is remembered of volumes' names.
    names: alias::Held,
    /// The default volume where `default` has changed it.
    default: Option<volumes::Chosen>,
    /// What `library remove` was told and has not been told again.
    library_pending: Option<nacre_linker::list::Hash>,
    /// What the owner said of time (`shell/date.rs`).
    time: date::State,
    /// What the owner said of network time (`shell/nettime.rs`).
    net_time: NetTime,
    /// Where `log` has got to.
    log: Option<nacre_klog::Reader>,
    /// What a policy gives the program that `launch` is to start: with it, that
    /// is shown and asked about first.
    showing: Option<policy::Showing>,
    /// The list of allowed policies as a plain start of a program found it, when the program's path was not on it: for the one that says
    /// where the same file is allowed (`remembered.rs`).
    policy_seen: Option<(nacre_linker::policies::Policies, alloc::string::String)>,
    /// A start of a `.wasm` asked its policy question before it translated: whether the memory it has was the policy's, for `launch_file`.
    policy_done: Option<bool>,
    /// The start being made is by an allowed policy: `access` says so.
    from_remembered: bool,
    /// The runner of compiled components as it was when it was last started in this boot: its size and its SHA-256, and how long
    /// the hash took (`user::clock`, nanoseconds). A runner that is not that one when it is started again is said.
    runner: Option<(usize, nacre_linker::list::Hash, u64)>,
    /// The output of each running program that has one: made into its file when it has ended with exit code 0.
    outputs: alloc::vec::Vec<Option<Output>>,
    /// The resolved paths of the `--input` and the `--output` of the run being started, for `access`.
    next_io: (Option<alloc::string::String>, Option<alloc::string::String>),
    /// The same, of the runner read for the start that is being made: `runner` once it has started.
    runner_read: Option<(usize, nacre_linker::list::Hash, u64)>,
}

impl Write for Jobs {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.out.write_str(s)
    }
}

impl Jobs {
    /// The numbers of this computer, for `help` and `stats`.
    fn say_memory(&mut self) -> fmt::Result {
        let (all, free) = (pool() / 256, free_pages() / 256);
        writeln!(self, "memory for programs: {all} MiB, {free} MiB free now; --mem takes up to what is free")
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

/// The file in [`SHELLS`] that keeps what the owner said of time.
const TIME_FILE: &str = "time";
/// And the one for network time: a file of its own, so that an older build still reads `time`.
const NETWORK_FILE: &str = "time-network";

/// The operators asked where the owner has named none: the two of `console::date::SERVERS`, or what this build says
/// (`NACRE_TIME_SERVERS`: two names, or `none`). The tests' builds say `none`, so that nothing of theirs asks a public server.
fn build_servers() -> Option<[&'static str; 2]> {
    // Kept in the image, so that what the build said is there to be read (`scripts/test-build-env.py`): a plain `full` has the first, a test's build the second.
    let said = match option_env!("NACRE_TIME_SERVERS") {
        None => "NACRE-TIME-SERVERS-DEFAULT",
        Some(text) if text.is_empty() => "NACRE-TIME-SERVERS-DEFAULT",
        Some(_) => "NACRE-TIME-SERVERS-SET",
    };
    core::hint::black_box(said);
    match option_env!("NACRE_TIME_SERVERS") {
        None | Some("") => Some(SERVERS),
        Some(text) => {
            let mut words = text.split_ascii_whitespace();
            match (words.next(), words.next(), words.next()) {
                (Some(a), Some(b), None) if console::date::server_name(a) && console::date::server_name(b) => Some([a, b]),
                _ => None,
            }
        }
    }
}

/// What the owner said of network time.
struct NetTime {
    on: bool,
    /// Named by the owner; `None`: the build's.
    servers: Option<[alloc::string::String; 2]>,
    /// The newest time two operators agreed on, in seconds, as saved.
    last: u64,
    /// The file is there and was not understood: nothing is asked until it is written again.
    damaged: bool,
    /// When the file may be written again after a failed write (the clock's nanoseconds); 0: now.
    retry: u64,
}

impl Default for NetTime {
    fn default() -> Self {
        NetTime { on: true, servers: None, last: 0, damaged: false, retry: 0 }
    }
}

impl NetTime {
    fn names(&self) -> [alloc::string::String; 2] {
        match &self.servers {
            Some(names) => names.clone(),
            None => build_servers().map_or_else(Default::default, |names| names.map(alloc::string::String::from)),
        }
    }
}

impl Jobs {
    /// Reads what was saved of time, applies it and says what is doubtful.
    fn start_time(&mut self, argument: u64) -> core::fmt::Result {
        if argument & WITH_CLOCK == 0 {
            return Ok(());
        }
        if self.files_there().is_ok() {
            let path = alloc::format!("{SHELLS}/{TIME_FILE}");
            let read = storage::read_whole(FILES, &path, 256);
            let settings = match &read {
                Ok(Some(text)) => Settings::read(text),
                _ => None,
            };
            if let Some(settings) = settings {
                self.time.settings = settings;
                self.time.saved = true;
            } else if !matches!(read, Ok(None)) {
                self.time.damaged = true;
                writeln!(self, "time: /{path} is damaged or not understood: no zone or hardware setting is in use; give them again")?;
            }
        }
        let mut time = self.time;
        let said = date::start(&mut time, CLOCK, self);
        self.time = time;
        said?;
        self.start_network_time()
    }

    /// Reads what was said of network time and lets the thread ask. Nothing is asked before this.
    fn start_network_time(&mut self) -> core::fmt::Result {
        let image = self.boot.image("time");
        if self.argument & WITH_TLS == 0 || image.is_empty() {
            return Ok(());
        }
        let badge = self.boot.entries().position(|(name, _)| name == "time").unwrap_or(0) as u64;
        if nettime::start(image, self.faults, badge).is_err() {
            return writeln!(self, "time: the network's time is not asked: the program could not be started");
        }
        self.time.network = true;
        // Only a file that is not there means the defaults: one that cannot be read is treated as a damaged one (off, said, and not written over).
        let mut unreadable = false;
        if self.files_there().is_ok() {
            let path = alloc::format!("{SHELLS}/{NETWORK_FILE}");
            let read = storage::read_whole(FILES, &path, 2048);
            match &read {
                Ok(Some(text)) => match Network::read(text) {
                    Some(network) => {
                        let servers = (network.servers != SERVERS).then(|| network.servers.map(alloc::string::String::from));
                        self.net_time = NetTime { on: network.on, servers, last: network.last, damaged: false, retry: 0 };
                    }
                    None => {
                        self.net_time = NetTime { on: false, damaged: true, ..NetTime::default() };
                        writeln!(self, "time: /{path} is damaged or not understood: the network's time is not asked; date network on, and it is written again")?;
                    }
                },
                Ok(None) => {}
                Err(_) => unreadable = true,
            }
        }
        if unreadable {
            self.net_time = NetTime { on: false, damaged: true, ..NetTime::default() };
            writeln!(self, "time: the settings of network time cannot be read: the network's time is not asked; date network on, and they are written again")?;
        }
        self.give_network_time();
        Ok(())
    }

    fn give_network_time(&mut self) {
        nettime::give(nettime::Named { on: self.net_time.on, names: self.net_time.names(), last: self.net_time.last });
    }

    /// Writes the file of network time: what became of it.
    fn write_network_time(&mut self) -> Kept {
        let names = self.net_time.servers.clone();
        let servers = match &names {
            Some(names) => [names[0].as_str(), names[1].as_str()],
            None => SERVERS,
        };
        let text = alloc::format!("{}", Network { on: self.net_time.on, servers, last: self.net_time.last });
        self.keep_settings(NETWORK_FILE, text.as_bytes())
    }

    /// Replaces the file of settings `name` of the shell's folder.
    fn keep_settings(&mut self, name: &str, bytes: &[u8]) -> Kept {
        if self.files_there().is_err() {
            return Kept::No;
        }
        match storage::replace(FILES, SHELLS, name, bytes) {
            Ok(()) => Kept::Yes,
            Err(Refusal::Said(storage::UNCERTAIN)) => Kept::Unknown,
            Err(_) => Kept::No,
        }
    }

    /// Keeps the settings of network time on the pool, or says that they are not kept.
    fn save_network_time(&mut self) -> Result<(), Refusal> {
        let saved = self.write_network_time();
        if saved == Kept::Yes {
            self.net_time.damaged = false;
        }
        let said = match saved {
            Kept::Yes => "saved on the pool",
            Kept::No => "not saved (no file system that can be written): it holds until the next start",
            Kept::Unknown => SAVE_UNKNOWN,
        };
        writeln!(self, "{said}").map_err(|_| Refusal::Print)
    }

    /// `date set` where the network is asked too: root of the rule is `nettime`, which sets the clock and starts the rule again. A time before
    /// the newest the system saved says so, and is set after a yes, which lowers what is saved.
    fn set_with_network(&mut self, typed: u64) -> Result<(), Refusal> {
        let seconds = date::typed_seconds(&self.time, typed)?;
        let floor = nettime::floor_and_agreed(u64::MAX).map_or(0, |(floor, _)| floor);
        let mut lower = false;
        if seconds < floor {
            let interrupts = self.interrupts()?;
            let question = alloc::format!(
                "{} is before {}, the newest time this system knows (the date of this build, or the last time two network servers agreed on). Setting it goes back past that: certificates that have expired since then are accepted again, and what is saved is lowered to it. Type yes to set it: ",
                console::date::Stamp(seconds),
                console::date::Stamp(floor)
            );
            if !self.ask(&question, b"yes\n", interrupts)? {
                return writeln!(self, "not set").map_err(|_| Refusal::Print);
            }
            lower = true;
        }
        let https = self.argument & WITH_TLS != 0;
        let mut setter = |wall: u64, zone: Option<i16>| match nettime::person_set(wall / 1_000_000_000, zone, lower) {
            Ok(()) => Ok(()),
            Err(Some(_)) => Err(Refusal::Said("that time is before the newest the system saved; try again")),
            Err(None) => Err(Refusal::Said("the clock could not be set")),
        };
        let time = self.time;
        date::set(&time, CLOCK, typed, https, self, &mut setter)?;
        if lower {
            self.net_time.last = self.net_time.last.min(seconds);
            self.save_network_time()?;
        }
        Ok(())
    }

    /// Writes what was chosen in the space as it would have been typed, and
    /// what the person is to know of it before the command asks.
    fn say_chosen(&mut self, deed: Deed) -> fmt::Result {
        match deed {
            Deed::Undo(run) => {
                writeln!(self, "undo {run}   (chosen in the space)")?;
                // The name is anyone's to choose, and ends its line.
                if let Some(program) = space::program_of(run) {
                    write!(self, "run {run} was of program ")?;
                    print_bytes(self, program.as_bytes(), false)?;
                    writeln!(self)?;
                }
                writeln!(self, "it is undo and not a trial: what the program sent or copied elsewhere stays")
            }
        }
    }

    /// The newest time two operators agreed on becomes the floor of the next start: saved, without a word, when there is one newer than what
    /// is saved. Called when something is typed.
    fn keep_last(&mut self) {
        if !self.time.network || self.net_time.damaged {
            return;
        }
        if nettime::monotonic() < self.net_time.retry {
            return;
        }
        if let Some((_, Some(agreed))) = nettime::floor_and_agreed(self.net_time.last) {
            let before = self.net_time.last;
            self.net_time.last = agreed;
            if self.write_network_time() != Kept::Yes {
                self.net_time.last = before;
                // A pool that is full or cannot be written is not tried at every key: in a minute.
                self.net_time.retry = nettime::monotonic().saturating_add(60_000_000_000);
            }
        }
    }

    /// Keeps the settings on the pool, or says that they are not kept.
    fn save_time(&mut self) -> Result<(), Refusal> {
        let text = alloc::format!("{}", self.time.settings);
        let kept = self.keep_settings(TIME_FILE, text.as_bytes());
        self.time.saved = kept == Kept::Yes;
        let said = match (kept, core::mem::replace(&mut self.time.damaged, false)) {
            (Kept::Yes, false) => "saved on the pool",
            (Kept::Yes, true) => "saved on the pool, over the damaged file that was there",
            (kept, damaged) => {
                self.time.damaged = damaged;
                if kept == Kept::Unknown {
                    SAVE_UNKNOWN
                } else {
                    "not saved (no file system that can be written): it holds until the next start"
                }
            }
        };
        writeln!(self, "{said}").map_err(|_| Refusal::Print)
    }

    /// The exit code a program ended with, if it exited and said one.
    fn exit_code(job: &Job, place: usize) -> Option<u32> {
        job.status?;
        let info = domain_info(job.domain).ok()?;
        if info.state == abi::domain::state::ENDED && matches!(info.how, abi::domain::how::EXIT | abi::domain::how::LAST_THREAD) {
            // SAFETY: `prepare` mapped the page there, and its budget has not been destroyed: its domain can still be asked.
            unsafe { start::exit_code(STATUSES.here() + place * 4096) }
        } else {
            None
        }
    }

    /// Makes the output of a program that has ended into its file, whole or not at all.
    ///
    /// The length is read once from the object, volatile, into a local, and checked against the capacity the shell kept in its own
    /// memory (`nacre_start::OUTPUT_MOST`), never against what the object says. Each byte is copied from the object into the
    /// shell's own piece once, and what is written is that piece, never the object again. The program's domain has ended, so nothing
    /// of it writes the object any more; if it had passed the capability on, the console (the one thing it could pass it to) would
    /// not write it, and if something did, the file would hold bytes in an order the program chose, which it could have written
    /// itself: no harm to the shell, whose reads are bounded by the length it took once.
    fn write_output(&mut self, output: Output, done: bool, name: &str) {
        let Output { memory, path } = output;
        let said = |shell: &mut Self, what: core::fmt::Arguments<'_>| {
            let _ = writeln!(shell, "{ERROR}{what}{PLAIN}");
        };
        if !done {
            let _ = delete(memory);
            said(self, format_args!("{name}: nothing was written to {path}: it did not end with exit code 0"));
            return;
        }
        if self.off.files_off() {
            let _ = delete(memory);
            said(self, format_args!("{name}: its output is lost: files are off until the next start, and {path} was not written"));
            return;
        }
        let object = nacre_start::OUTPUT_HEADER + nacre_start::OUTPUT_MOST;
        if user::map(memory, OUTPUT_AT.at(object)).is_err() {
            let _ = delete(memory);
            said(self, format_args!("{name}: nothing was written to {path}: its output could not be read (no room to map it)"));
            return;
        }
        // SAFETY: the object is mapped there, at least 8 bytes of it, and this is the one read of the length.
        let length = u64::from_le(unsafe { core::ptr::read_volatile(OUTPUT_AT.here() as *const u64) });
        if length > nacre_start::OUTPUT_MOST as u64 {
            let _ = delete(memory);
            if length == (nacre_start::OUTPUT_HEADER + nacre_start::OUTPUT_MOST) as u64 {
                // The word as the shell left it: no length was put.
                said(self, format_args!("{name}: the program put nothing into its output; nothing was written to {path}"));
            } else {
                said(self, format_args!("{name}: nothing was written to {path}: it gave a length of {length} bytes, and the most is {}", nacre_start::OUTPUT_MOST));
            }
            return;
        }
        let length = length as usize;
        let at = path.trim_start_matches('/');
        // The place was checked before the start; it may have changed since.
        let replaced = match storage::target(FILES, at, 0) {
            Ok(there) => there,
            Err(failure) => {
                let _ = delete(memory);
                said(self, format_args!("{name}: its output ({length} bytes) is lost: {path} cannot be written now: {}", Self::why(&failure)));
                return;
            }
        };
        let result = (|| {
            let mut incoming = storage::Incoming::start(at, FILES)?;
            let mut piece = alloc::vec![0_u8; stick::PIECE];
            let mut offset = 0;
            while offset < length {
                let n = piece.len().min(length - offset);
                // SAFETY: `offset + n <= length <= OUTPUT_MOST`, inside the mapped object, after its 8 bytes; this reads each byte once.
                unsafe {
                    core::ptr::copy_nonoverlapping((OUTPUT_AT.here() + nacre_start::OUTPUT_HEADER + offset) as *const u8, piece.as_mut_ptr(), n);
                }
                if let Err(failure) = incoming.write(&piece[..n]) {
                    incoming.abandon();
                    return Err(failure);
                }
                offset += n;
            }
            incoming.finish()
        })();
        let _ = delete(memory);
        match result {
            Ok(()) => {
                let how = if replaced { "replaced" } else { "made" };
                let _ = writeln!(self, "{name}: wrote {length} bytes to {path} ({how})");
            }
            Err(Refusal::Said(storage::UNCERTAIN)) => said(
                self,
                format_args!("{name}: the last step of writing {path} ({length} bytes) got no answer: the file may or may not be there, and may or may not be whole: look at it with `show`"),
            ),
            Err(failure) => said(self, format_args!("{name}: its output ({length} bytes) is lost: {path} was not written: {}", Self::why(&failure))),
        }
    }

    /// What a failure to write a file is, in words.
    fn why(failure: &Refusal) -> &'static str {
        match failure {
            Refusal::Said(why) => *why,
            Refusal::Kept => "that file is kept (`keep off` it first)",
            _ => "the file could not be written",
        }
    }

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
                Some(start::VERSION_MISMATCH) => writeln!(
                    self,
                    "{number} {name} ended at its start; it may be built for another kernel version"
                ),
                // The runner's own code: it refused the component (a line said why, if the person was looking), or the component ended
                // with that code itself.
                Some(nacre_start::wasm::REFUSED) if job.component => writeln!(
                    self,
                    "{number} {name} was refused or stopped by the WebAssembly runner (exit code {}){}",
                    nacre_start::wasm::REFUSED,
                    if job.away { "" } else { ": the line above says why" }
                ),
                Some(code) => writeln!(self, "{number} {name} exited with code {code}"),
                None => writeln!(self, "{number} {name} ended without an exit code"),
            };
        }
        // Gone already with its budget, if that was destroyed.
        let _ = delete(page);
    }

    /// Removes what an ended program held open under a hidden name and did
    /// not remove itself. Its grant of folders must still be there.
    fn sweep(&mut self, notes: Notes) {
        if !self.off.files_off() && user::map(notes.page, NOTED.part(0, nacre_posix::notes::BYTES)).is_ok() {
            let mut page = alloc::vec![0_u8; nacre_posix::notes::BYTES];
            // SAFETY: the page is mapped there, and the program that could
            // write it has ended.
            unsafe { core::ptr::copy_nonoverlapping(NOTED.here() as *const u8, page.as_mut_ptr(), page.len()) };
            let writable: [bool; user::files::proto::ROOTS] = core::array::from_fn(|n| notes.writable & (1 << n) != 0);
            storage::sweep(notes.grant, &page, &writable);
        }
        // Its mapping goes with it.
        notes.drop_both();
    }

    /// Forgets the programs that have ended.
    fn reap(&mut self) {
        for place in 0..RUNNING {
            if let Some(job) = self.jobs[place]
                && ended(job.domain)
            {
                // Before the page is dropped: the program ended with 0, and the kernel ended its domain before this look, so that
                // nothing of it runs any more but what it passed the object to (see `write_output`).
                let done = Self::exit_code(&job, place) == Some(0);
                self.say_exit(job, place);
                if let Some(output) = self.outputs[place].take() {
                    // A program's output is not thrown away unasked because
                    // an earlier call was given up: the service is asked,
                    // briefly if it has not answered since.
                    user::files::new_command();
                    self.write_output(output, done, job.name.text());
                }
                if let Err(error) = reclaim(job) {
                    println!("shell: WRONG, could not reclaim {}: {error:?}", job.name.text());
                }
                if let Some(notes) = job.notes {
                    self.sweep(notes);
                }
                space::ended(job.number);
                // The window itself goes by what heard of the end.
                if let Some(window) = job.window {
                    drop_window(window);
                }
                let before = self.runs.ended(job.number);
                self.stale_on_stick.extend(job.on_stick);
                // Gone from the jobs before its run is looked at, which takes
                // a while.
                self.jobs[place] = None;
                self.ended += 1;
                if job.pearl {
                    self.stale_on_pearl.extend(job.folders);
                } else if let Some(grant) = job.folders {
                    // Its grant is taken away by what asks it who else wrote.
                    let gone = before.filter(|_| !self.off.files_off()).is_some_and(|before| self.run_ended(job.number, job.name.text(), before, grant));
                    if !gone {
                        self.stale.push(grant);
                    }
                }
            }
        }
        self.ungrant();
    }

    /// Takes away the derived grants that no program has any more.
    fn ungrant(&mut self) {
        if !self.off.files_off() {
            self.stale.retain(|&number| !storage::ungrant(number, FILES));
        }
        // A Pearl stick's service that is gone holds nothing, and one that does not know a number has nothing of it.
        self.stale_on_pearl.retain(|&number| match user::stick::grant() {
            None => false,
            Some(slot) => !storage::ungrant(number, slot),
        });
        // A reader that does not know one, or that is gone, holds nothing.
        // One that does not answer in a moment is not asked about the rest:
        // the next command asks again.
        let mut silent = false;
        self.stale_on_stick.retain(|&number| {
            use user::stick::{Error, Failed, Status};
            if silent {
                return true;
            }
            // With no way to a reader, the one that gave the grant is gone.
            let Some(reader) = user::stick::reader() else {
                return false;
            };
            let answer = user::stick::ungrant(reader, number);
            silent = matches!(answer, Err(Error::Call(Failed::TimedOut)));
            !matches!(answer, Ok(()) | Err(Error::Status(Status::NoGrant | Status::NoStick) | Error::Call(Failed::Gone)))
        });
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
    /// it. **One command, one watch**: within a command already watched
    /// nothing is forgotten, so a Ctrl-C typed in one step is met by the next.
    fn attended<T>(&mut self, work: impl FnOnce(&mut Self) -> T) -> T {
        if self.watched {
            return work(self);
        }
        let _ = self.out.flush();
        self.watched = true;
        let _ = self.console.reset();
        let _ = wait_until(self.interrupt, 0, 0);
        self.watch_keys();
        let done = work(self);
        self.watched = false;
        // The watch goes, and so does a key pressed as the command ended.
        let _ = self.console.reset();
        let _ = wait_until(self.interrupt, 0, 0);
        done
    }

    /// Has Ctrl-C signal `interrupt`. A reset of the console takes this away:
    /// what resets it within a command calls this again.
    fn watch_keys(&mut self) {
        if let Ok(endpoint) = derive(CONSOLE, SEND | GRANT, LENT) {
            if (Client { endpoint }).watch(self.interrupt, 1).is_err() {
                // With a desktop Ctrl-] only changes what the screen shows.
                println!("shell: Ctrl-C will not stop this; {} will", if self.desktop { "Ctrl-\\" } else { "Ctrl-]" });
            }
            let _ = delete(endpoint);
        }
    }

    /// Refuses what is about to be done if Ctrl-C was typed in the command
    /// so far: nothing is changed or started after it.
    fn unstopped(&self) -> Result<(), Refusal> {
        match wait_until(self.interrupt, 0, 0) {
            Ok(_) => Err(Refusal::Said("interrupted")),
            Err(_) => Ok(()),
        }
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

    /// The pages of a picture of the console's part of the screen, which a
    /// window is at most.
    fn picture_pages(&self) -> usize {
        self.console.screen().map_or(0, |(part, _)| (part[3] as usize).div_ceil(4096))
    }

    /// Takes back what was lent, if anything is, and returns the console to
    /// its defaults.
    fn take_back(&mut self, interrupted: bool) {
        let Some(lent) = self.lent.take() else {
            return;
        };
        let _ = revoke(lent);
        let _ = delete(lent);
        // Before anything is said after it, and before its memory goes with
        // its budget: all it wrote is on the console, unless it was
        // interrupted, when what its ring still holds is not wanted.
        let then = if interrupted { Then::Drop } else { Then::Close };
        while self.console.drain(then).is_ok_and(|pending| pending != 0) {
            // The port is behind: a few hundred bytes go in this long.
            let _ = wait_until(self.interrupt, 0, clock() + DRAIN_NS);
        }
        // A read of the program's ends here, and its watch goes.
        if self.console.reset().is_err() || self.console.watch(self.interrupt, 1).is_err() {
            println!("shell: WRONG, could not reset the console");
        }
        if self.desktop {
            let _ = self.console.holder("");
        }
        // The reset is of the modes; colours the program left are ours to end.
        let _ = self.console.write_str(console::shell::PLAIN);
    }

    /// Starts a program: returns the capabilities to its domain, its budget
    /// and, if it has one, its status page.
    fn start(&mut self, start: &Start<'_>, notes: Option<Notes>) -> Result<(u64, u64, Option<u64>), RunError> {
        let _ = self.out.flush();
        let name = start.name.text();
        let lent = derive(CONSOLE, SEND | GRANT, LENT).map_err(|_| RunError::Failed)?;
        // What a shell with more has beyond [`shell::PAGES`] is kept for
        // programs that were asked for: those are paid from it first, and the
        // others share the first `PAGES`, the shell's own use included. So one
        // that was not asked for starts only if what is kept and not yet taken
        // would still be free beside it. The check gives everything back.
        self.kept_back = false;
        if start.asked == 0 && pool() > user::link::shell::PAGES {
            let used: usize = self.jobs.iter().flatten().map(|job| job.asked).sum();
            let kept = (pool() - user::link::shell::PAGES).saturating_sub(used);
            match split(BUDGET, kept + start.pages) {
                Ok(both) => {
                    let _ = delete(both);
                }
                Err(error) => {
                    let _ = delete(lent);
                    // "With --mem it may have more" is true only if this program alone would have fitted: the rest of the
                    // shell's memory is what is kept for programs that were asked for.
                    if let Ok(alone) = split(BUDGET, start.pages) {
                        let _ = delete(alone);
                        self.kept_back = true;
                    }
                    return Err(why(error));
                }
            }
        }
        let budget = match split(BUDGET, start.pages) {
            Ok(budget) => budget,
            Err(error) => {
                let _ = delete(lent);
                return Err(why(error));
            }
        };
        // A text program's console is a window of its own where `--term`
        // asked for one, or where the command was typed in the shell's pane.
        let text = start.console
            && self.argument & user::link::shell::WITH_TERM != 0
            && (self.term_asked || desktop::from_pane());
        // Then the shell's own console is not lent, and its place in the table is free for the start.
        let lent = if text {
            let _ = delete(lent);
            None
        } else {
            Some(lent)
        };
        // Its window is there, at the console and in the picture, before it runs.
        let window = match (start.window, text) {
            (false, false) => None,
            (drawn, _) => {
                let add = if drawn { desktop::add } else { desktop::add_text };
                let Some(window) = add(self.number + 1, name) else {
                    // The number is used up: a removal of it may still be
                    // under way, which must not meet another program's window.
                    self.number += 1;
                    let _ = writeln!(self, "{ERROR}no window for it: eight are open (Enter closes an ended one), or it is not taken{PLAIN}");
                    let _ = destroy(budget);
                    let _ = delete(budget);
                    if let Some(lent) = lent {
                        let _ = delete(lent);
                    }
                    return Err(RunError::Failed);
                };
                Some(window)
            }
        };
        // The console, the budget and the files of the command line, and
        // nothing else.
        let mut capabilities = alloc::vec![Give { from: budget, to: abi::BUDGET_SLOT as u64, rights: SPEND, badge: 0 }];
        if start.console
            && let Some(from) = window.filter(|w| w.text).and_then(|w| w.caps[0]).or(lent)
        {
            capabilities.push(Give { from, to: LENT_CONSOLE, rights: SEND | GRANT, badge: 0 });
        }
        for (i, &(_, memory)) in start.files.iter().enumerate() {
            capabilities.push(Give { from: memory, to: FIRST_FILE + i as u64, rights: rights::READ, badge: 0 });
        }
        let granted = FIRST_FILE + start.files.len() as u64;
        if let Some(folders) = start.folders {
            capabilities.push(Give { from: folders.capability, to: granted, rights: SEND | GRANT, badge: 0 });
        }
        if let Some(stick) = start.on_stick {
            capabilities.push(Give { from: stick.capability, to: granted + 1, rights: SEND | GRANT, badge: 0 });
        }
        if let Some(notes) = notes {
            capabilities.push(Give { from: notes.page, to: granted + 2, rights: rights::READ | rights::WRITE, badge: 0 });
        }
        if let Some(memory) = start.output {
            capabilities.push(Give { from: memory, to: granted + 3, rights: rights::READ | rights::WRITE, badge: 0 });
        }
        // The generator, read only (never `WRITE` or `CONTROL`), for a program that has a start block to say where it is
        // (`start::kind::ENTROPY`): the owner's decision of 2027-01-01 is that every program gets real random numbers. A program started
        // `--bare` has no block to name the slot, and is given nothing it could not find.
        let entropy = console::shell::is_given_the_generator(self.argument & WITH_ENTROPY != 0, start.arguments.is_some(), start.console);
        if entropy {
            capabilities.push(Give { from: ENTROPY, to: granted + 4, rights: rights::READ, badge: 0 });
        }
        // A drawn window's two capabilities.
        let drawn = window.filter(|w| !w.text);
        for (n, from) in drawn.iter().flat_map(|w| w.caps).enumerate() {
            if let Some(from) = from {
                capabilities.push(Give { from, to: granted + 5 + n as u64, rights: SEND | GRANT, badge: 0 });
            }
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
        // A helper with no console leaves the watch as it is: a Ctrl-C typed during its work is for the person's wait.
        if start.console && !text {
            let _ = wait_until(self.interrupt, 0, 0);
            let _ = self.console.reset();
        }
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
        let (image, libraries, needing) = (start.image, start.libraries, start.needing);
        let mut status = None;
        // Of a program that needs libraries, made before anything is for it,
        // since its own words say where they are.
        let wired = core::cell::RefCell::new(None);
        let mut ready = |child| {
            let badge = u64::from(number) << 8 | index as u64;
            if let Err(error) = fault_handler(child, faults, badge) {
                println!("shell: WRONG, could not handle its faults: {error:?}");
            }
            let mut argument = 0;
            if let Some(arguments) = arguments {
                let mut handles = alloc::vec::Vec::new();
                if start.console {
                    handles.push(start::Handle { name: "console", kind: start::kind::CONSOLE, slot: LENT_CONSOLE, rights: (SEND | GRANT) as u32 });
                }
                handles.push(start::Handle { name: "budget", kind: start::kind::BUDGET, slot: abi::BUDGET_SLOT as u64, rights: SPEND as u32 });
                for (i, &(path, _)) in files.iter().enumerate() {
                    let slot = FIRST_FILE + i as u64;
                    handles.push(start::Handle { name: path, kind: start::kind::FILE, slot, rights: rights::READ as u32 });
                }
                for (path, write) in start.folders.iter().flat_map(|f| &f.paths) {
                    let (kind, rights) = match write {
                        true => (start::kind::PATH_WRITE, storage::WRITING),
                        false => (start::kind::PATH, storage::READING),
                    };
                    handles.push(start::Handle { name: path, kind, slot: granted, rights: rights as u32 });
                }
                if notes.is_some() {
                    let both = (rights::READ | rights::WRITE) as u32;
                    handles.push(start::Handle { name: "notes", kind: start::kind::NOTES, slot: granted + 2, rights: both });
                }
                if start.output.is_some() {
                    let both = (rights::READ | rights::WRITE) as u32;
                    handles.push(start::Handle { name: "output", kind: start::kind::OUTPUT, slot: granted + 3, rights: both });
                }
                if entropy {
                    handles.push(start::Handle { name: "entropy", kind: start::kind::ENTROPY, slot: granted + 4, rights: rights::READ as u32 });
                }
                if drawn.is_some() {
                    let calls = (SEND | GRANT) as u32;
                    handles.push(start::Handle { name: "window", kind: start::kind::WINDOW, slot: granted + 5, rights: calls });
                    handles.push(start::Handle { name: "events", kind: start::kind::EVENTS, slot: granted + 6, rights: calls });
                }
                for path in start.on_stick.iter().flat_map(|s| &s.paths) {
                    let kind = start::kind::STICK_PATH;
                    handles.push(start::Handle { name: path, kind, slot: granted + 1, rights: storage::READING as u32 });
                }
                let page = STATUSES.part(place * 4096, 4096);
                let (exports, starts) = if libraries.is_empty() {
                    Default::default()
                } else {
                    let wiring = match wired.borrow_mut().take() {
                        Some(wiring) => wiring,
                        None => match wire_at(image, user::spawn::child_slide(), None, libraries) {
                            Ok(wiring) => wiring,
                            Err(Unjoined::NoPlace) => {
                                let _ = writeln!(console, "{ERROR}{NO_PLACE}{PLAIN}");
                                return Err(Error::Invalid);
                            }
                            // All of this was done once, and said.
                            Err(Unjoined::Refused(..)) => return Err(Error::Invalid),
                        },
                    };
                    for piece in &wiring.pieces {
                        user::spawn::map_segment(
                            child, budget, piece.address, piece.pages, piece.offset, piece.data, &piece.writes,
                            piece.access,
                        )?;
                    }
                    (wiring.exports, wiring.starts)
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
            if start.console {
                let _ = writeln!(console, "started {number}");
                if let Some(line) = start.said {
                    let _ = writeln!(console, "{line}");
                }
                if window.is_some_and(|w| w.unseen) {
                    let _ = writeln!(console, "{WINDOW_UNSEEN}");
                }
            }
            Ok(argument)
        };
        // Set by `link`, which cannot write while `ready` holds the console.
        let no_place = core::cell::Cell::new(false);
        // The console's line names the program before it can read or write.
        let named = start.console && self.desktop && !text;
        if named {
            let _ = self.console.holder(name);
        }
        let only = nettime::starting();
        let started = match needing {
            None => spawn_prepared(&program, budget, stack, &mut ready),
            Some(needing) => {
                let mut link = |slide| {
                    let mut wiring = wire_at(image, slide, Some(needing), libraries).map_err(|why| {
                        no_place.set(matches!(why, Unjoined::NoPlace));
                        Error::Invalid
                    })?;
                    let table = core::mem::take(&mut wiring.program);
                    *wired.borrow_mut() = Some(wiring);
                    Ok(table)
                };
                spawn_linked(&program, budget, stack, &mut link, &mut ready)
            }
        };
        drop(only);
        match started {
            Ok(spawned) => {
                let _ = delete(spawned.thread);
                if start.console && !text {
                    self.lent = lent;
                } else if let Some(lent) = lent {
                    // Nobody was lent it: a slot of the shell's own table is not kept for each helper.
                    let _ = revoke(lent);
                    let _ = delete(lent);
                }
                if let Some(drawn) = drawn {
                    let _ = writeln!(console, "started {number}");
                    if let Some(line) = start.said {
                        let _ = writeln!(console, "{line}");
                    }
                    if drawn.unseen {
                        let _ = writeln!(console, "{WINDOW_UNSEEN}");
                    }
                }
                self.new_window = window;
                Ok((spawned.child, budget, status))
            }
            Err(failure) => {
                if let Some(window) = window {
                    // As above: the removal is another thread's, and later.
                    self.number += 1;
                    desktop::give_up(window);
                    drop_window(window);
                }
                if named {
                    let _ = self.console.holder("");
                }
                if no_place.get() {
                    let _ = writeln!(console, "{ERROR}{NO_PLACE}{PLAIN}");
                }
                // Whatever was made of it goes too.
                let _ = destroy(budget);
                let _ = delete(budget);
                if let Some(status) = status {
                    let _ = delete(status);
                }
                if let Some(lent) = lent {
                    let _ = revoke(lent);
                    let _ = delete(lent);
                }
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

    /// The page for the hidden files of a program that may write, if this
    /// one may. It is the shell's, so that it outlives the program.
    fn notes(&mut self, start: &Start<'_>) -> Result<Option<Notes>, RunError> {
        let Some(folders) = start.folders else { return Ok(None) };
        let writable = folders.paths.iter().enumerate().fold(0_u8, |bits, (n, &(_, write))| bits | u8::from(write) << n);
        if writable == 0 {
            return Ok(None);
        }
        let page = user::allocate(1).map_err(|_| RunError::NoRoom)?;
        let Ok(grant) = derive(folders.capability, SEND | GRANT, 0) else {
            let _ = delete(page);
            return Err(RunError::NoRoom);
        };
        Ok(Some(Notes { page, grant, writable }))
    }

    /// A path as it was typed, as the space shows it: by where it is in the
    /// pool, or as it is if it names another volume, or may be on one.
    fn held(&self, path: &str, how: How) -> space::Held {
        let at = At::typed(path);
        let full = nacre_posix::path::Full::of(at.path.as_bytes()).ok().filter(|_| at.volume.is_none() && self.default.is_none());
        match full.as_ref().and_then(|full| core::str::from_utf8(full.bytes()).ok()) {
            Some(there) => space::Held { path: there.into(), how, here: true },
            None => space::Held { path: path.into(), how, here: false },
        }
    }

    /// Starts `start` and keeps it among the jobs.
    fn take_on(&mut self, start: &Start<'_>) -> Result<u32, RunError> {
        // A round of network time holds a place and memory that this may need: a program a person starts goes first.
        nettime::make_room();
        // Taken whether or not it starts: what was read for one run is not shown of another.
        let (input, output) = core::mem::take(&mut self.next_io);
        let before = self.runs.next.take();
        let notes = self.notes(start).inspect_err(|_| self.failed += 1)?;
        let (domain, budget, status) = self.start(start, notes).inspect_err(|_| {
            self.failed += 1;
            if let Some(notes) = notes {
                notes.drop_both();
            }
        })?;
        self.number += 1;
        self.started += 1;
        if start.folders.is_some_and(|folders| !folders.pearl)
            && let Some(before) = before
        {
            self.runs.going.push((self.number, before));
        }
        let window = self.new_window.take();
        if let Some(window) = window {
            desktop::watch(domain, window);
        }
        // What it was handed, for `access`; those of ended jobs go.
        let jobs = &self.jobs;
        self.handed.retain(|(number, _)| jobs.iter().flatten().any(|job| job.number == *number));
        // The same record as the program's handles are made from: a handed
        // folder says whether it may be written, a file that was read may not.
        let folders = start.folders.iter().flat_map(|f| f.paths.iter().map(|(path, write)| (path.as_str(), *write)));
        // The input is shown with its path, as the output is, and not as a file named `input`.
        let files = start.files.iter().filter(|(path, _)| input.is_none() || *path != INPUT_NAME).map(|(path, _)| (*path, false));
        // A stick's folder is handed over to be read and no more.
        let sticks = start.on_stick.iter().flat_map(|s| &s.paths).map(|path| (path.as_str(), false));
        let handed: alloc::vec::Vec<(alloc::string::String, bool)> =
            folders.chain(files).chain(sticks).map(|(path, write)| (path.into(), write)).collect();
        // Not the soname, which the file's maker chose.
        let libraries: alloc::vec::Vec<alloc::string::String> =
            start.library_paths.iter().map(|(path, _)| path.as_ref().into()).collect();
        let remembered = core::mem::take(&mut self.from_remembered);
        if self.desktop {
            // The same for the space, by where each thing is in the pool.
            let how = |write| if write { How::Change } else { How::Read };
            let mut holds = alloc::vec::Vec::new();
            for folders in start.folders {
                holds.extend(folders.paths.iter().enumerate().map(|(n, (opened, write))| match folders.there.get(n) {
                    Some(path) => space::Held { path: path.clone(), how: how(*write), here: true },
                    None => space::Held { path: opened.clone(), how: how(*write), here: false },
                }));
            }
            let files = start.files.iter().filter(|(path, _)| input.is_none() || *path != INPUT_NAME).map(|(path, _)| *path);
            holds.extend(files.chain(input.as_deref()).map(|path| self.held(path, How::Read)));
            holds.extend(output.as_deref().map(|path| self.held(path, How::Change)));
            // A library that the system ships is named, and not by its path.
            let others = start.on_stick.iter().flat_map(|stick| &stick.paths).chain(&libraries);
            holds.extend(others.map(|path| space::Held { path: path.clone(), how: How::Read, here: false }));
            space::started(self.number, start.name.text(), domain, holds);
        }
        if !handed.is_empty() || !libraries.is_empty() || input.is_some() || output.is_some() || remembered || window.is_some() {
            self.handed.push((self.number, Handed { input, output, paths: handed, libraries, remembered }));
        }
        self.jobs[start.place] = Some(Job {
            number: self.number,
            name: start.name,
            status,
            domain,
            budget,
            folders: start.folders.map(|f| f.number),
            pearl: start.folders.is_some_and(|f| f.pearl),
            on_stick: start.on_stick.map(|s| s.number),
            notes,
            component: start.component,
            asked: start.asked,
            away: false,
            window,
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

    /// Gathers what `--read` and `--write` name: a stick's files are read, one
    /// object each, into `files`; the pool's folders and files become one derived
    /// grant in `folders`. Both with what the program opens them as. The IMAGE
    /// spot is free again when this returns.
    fn hand_over(
        &mut self,
        launch: &Launch<'_>,
        files: &mut alloc::vec::Vec<(alloc::string::String, u64)>,
        folders: &mut Option<Folders>,
        on_stick: &mut Option<OnStick>,
    ) -> Result<(), Refusal> {
        let interrupt = self.interrupt;
        let mut left = storage::HANDED_MOST;
        self.runs.next = None;
        // Said before anything is looked at.
        if launch.writes != 0
            && let Some(why) = console::shell::write_refusal(cfg!(feature = "never-format"), WRITE_IN_THE_WRITING_BUILD)
        {
            return Err(Refusal::Said(why));
        }
        // The pool's: their paths there, and what the program opens them as.
        let (mut there, mut opened_as) = (alloc::vec::Vec::new(), alloc::vec::Vec::new());
        // The stick's folders: the volume as it was named, the path there,
        // and what the program opens it as; and the reader they were seen by.
        let (mut stick_folders, mut reader) = (alloc::vec::Vec::new(), None);
        // A Pearl stick's: the path there, what the program opens it as, the volume's name, and how it was typed.
        let mut pearl_folders: alloc::vec::Vec<(alloc::string::String, alloc::string::String, alloc::string::String, Option<&str>, &str)> = alloc::vec::Vec::new();
        for (n, path) in launch.reads.iter().copied().flatten().enumerate() {
            let write = launch.writes & (1 << n) != 0;
            let at = At::typed(path);
            let place = match at.volume {
                Some(name) => self.place(name, at.path)?,
                None => self.unnamed()?,
            };
            // `.` and `..` as the program's `open` takes them.
            let Ok(full) = nacre_posix::path::Full::of(at.path.as_bytes()) else {
                return Err(Refusal::Said("not a name for a file"));
            };
            let resolved = core::str::from_utf8(full.bytes()).unwrap_or_default();
            // The name or alias as it was typed, in its own letter case.
            let opened = match at.volume {
                Some(name) => {
                    let mut own = alloc::string::String::from(name);
                    if name.contains('-') {
                        own.make_ascii_uppercase();
                    } else {
                        own.make_ascii_lowercase();
                    }
                    alloc::format!("/vol/{own}/{resolved}")
                }
                // As typed: the program reads it from the top.
                None => path.into(),
            };
            if let Some(showing) = &mut self.showing {
                showing.path(&place, resolved, write, &opened);
            }
            match place {
                Place::Pool => {
                    self.files_there()?;
                    if write && resolved.is_empty() {
                        return Err(Refusal::Said("the top folder is not handed over to be written: name a folder in it"));
                    }
                    if write && console::shell::in_shells(resolved, "") {
                        return Err(Refusal::Said(console::shell::SHELLS_NAME));
                    }
                    there.push((alloc::string::String::from(resolved), write));
                    opened_as.push((opened, write));
                }
                // A Pearl stick's folder is handed over to be read, through the stick's own file service: one grant of it (below). Nothing of
                // the stick is written, its top is not handed over, and its `.nacre` is not the program's (the shell's name).
                Place::Pearl { called, .. } => {
                    if write {
                        return Err(Refusal::Said(PEARL_RUN_WRITE));
                    }
                    if self.showing.is_some() {
                        return Err(Refusal::Said("not yet: folders of a Pearl stick have no policy"));
                    }
                    if resolved.is_empty() {
                        return Err(Refusal::Said("a whole stick is not handed over: name a folder on it"));
                    }
                    if console::shell::in_shells(resolved, "") {
                        return Err(Refusal::Said("a stick's .nacre is not handed over to a program"));
                    }
                    pearl_folders.push((alloc::string::String::from(resolved), opened, called, at.volume, at.path));
                }
                Place::Stick { called, .. } if write => return Err(self.stick_not_for_programs(&called)),
                Place::Stick { called, mut session } => {
                    let folder = stick::is_folder(&mut session, at.path);
                    let folder = folder.map_err(|failure| stick::said_on(self, &alloc::format!("{called}:"), failure))?;
                    if folder {
                        if stick::is_root(at.path) {
                            return Err(Refusal::Said("a whole stick is not handed over: name a folder on it"));
                        }
                        if stick_folders.len() == stick::FOLDERS {
                            return Err(Refusal::Said("too many folders of a stick: 4 at most"));
                        }
                        if reader.is_some_and(|number| number != session.number()) {
                            return Err(Refusal::Said("the stick was changed: try again"));
                        }
                        reader = Some(session.number());
                        stick_folders.push((at.volume, at.path, opened));
                        continue;
                    }
                    let file = self.attended(|shell| stick::read_handed(session, at.path, interrupt, IMAGE, left, shell));
                    let file = file.map_err(|failure| stick::said_on(self, &alloc::format!("{called}:"), failure))?;
                    left -= file.bytes as u64;
                    files.push((opened, file.memory));
                }
            }
        }
        // By what each path is there, not by how it was typed: an alias and
        // the volume's own name are one folder.
        let pairs = there.iter().map(|(path, write)| (path.as_bytes(), *write));
        if nacre_posix::path::twice(there.iter().map(|(path, _)| path.as_bytes())) {
            return Err(Refusal::Said("one file or folder is named twice: name it once"));
        }
        if nacre_posix::path::kept_inside(pairs).is_some() {
            return Err(Refusal::Said("what --read names is inside what --write names, where it could not be kept from being changed: leave one out"));
        }
        // A program holds one file service for all its folders (`posix/libc/src/fd.rs`): the pool's and a stick's are not handed to one. Said
        // before anything is granted.
        if !there.is_empty() && !pearl_folders.is_empty() {
            return Err(Refusal::Said("folders of the pool and of a Pearl stick are not handed to one program: it holds one file service"));
        }
        if !there.is_empty() {
            // Those that wait to be taken away may be what has no room.
            self.ungrant();
            let space = match launch.writes {
                0 => 0,
                _ => self.space(launch.space)?,
            };
            if let Some(showing) = &mut self.showing {
                showing.store = (launch.writes != 0).then_some(space);
            }
            let (capability, number) = self.attended(|_| storage::grant(&there, space, FILES))?;
            // After the grant, which notes others from now, and before the start.
            if launch.writes != 0 {
                self.runs.next = self.attended(|_| undo::before(&there));
                if self.runs.next.is_none() {
                    println!("shell: what this run changes will not be remembered");
                }
            }
            let there = there.into_iter().map(|(path, _)| path).collect();
            *folders = Some(Folders { capability, number, paths: opened_as, pearl: false, there });
        }
        if let Some((_, _, called, volume, path)) = pearl_folders.first() {
            if pearl_folders.iter().any(|(_, _, other, _, _)| other != called) {
                return Err(Refusal::Said("folders of two sticks are not handed to one program"));
            }
            let paths: alloc::vec::Vec<(alloc::string::String, bool)> = pearl_folders.iter().map(|(path, _, _, _, _)| (path.clone(), false)).collect();
            if nacre_posix::path::twice(paths.iter().map(|(path, _)| path.as_bytes())) {
                return Err(Refusal::Said("one file or folder is named twice: name it once"));
            }
            // The place is made again, so that its capability is newer than any other look at the volumes: the same stick.
            let place = match volume {
                Some(name) => self.place(name, path)?,
                None => self.unnamed()?,
            };
            let Place::Pearl { called: now, grant } = place else {
                return Err(Refusal::Said("the stick was changed: try again"));
            };
            if &now != called {
                return Err(Refusal::Said("the stick was changed: try again"));
            }
            self.ungrant();
            let slot = grant.slot();
            let (capability, number) = self.attended(|_| storage::grant(&paths, 0, slot).map_err(storage::stick_failure))?;
            let opened_as = pearl_folders.into_iter().map(|(_, opened, _, _, _)| (opened, false)).collect();
            *folders = Some(Folders { capability, number, paths: opened_as, pearl: true, there: alloc::vec::Vec::new() });
        }
        if let Some(&(volume, path, _)) = stick_folders.first() {
            // The session of the last look was replaced by the reading of any
            // file after it: a new one, which must be of the same reader.
            let place = match volume {
                Some(name) => self.place(name, path)?,
                None => self.unnamed()?,
            };
            let Place::Stick { called, session } = place else {
                return Err(Refusal::Said("the stick was changed: try again"));
            };
            if reader != Some(session.number()) {
                return Err(Refusal::Said("the stick was changed: try again"));
            }
            self.ungrant();
            let paths = stick_folders.iter().map(|&(_, path, _)| path).collect::<alloc::vec::Vec<_>>();
            if nacre_posix::path::twice(paths.iter().map(|path| path.as_bytes())) {
                return Err(Refusal::Said("one file or folder is named twice: name it once"));
            }
            // Named here: a grant whose answer does not come is taken back.
            let number = user::clock();
            if let Err(failure) = stick::grant(session, &paths, number) {
                self.stale_on_stick.push(number);
                return Err(stick::said_on(self, &alloc::format!("{called}:"), failure).into());
            }
            let Some(Ok(capability)) = user::stick::reader().map(|reader| derive(reader, SEND | GRANT, number)) else {
                self.stale_on_stick.push(number);
                self.ungrant();
                return Err(Refusal::Said("no room to hand the folders over"));
            };
            let paths = stick_folders.into_iter().map(|(_, _, opened)| opened).collect();
            *on_stick = Some(OnStick { capability, number, paths });
        }
        Ok(())
    }

    /// What a program may store this run: what `--space` asked or the
    /// default, as far as it fits in what is free.
    fn space(&mut self, asked: Option<u64>) -> Result<u64, Refusal> {
        use console::shell::{SPACE, Space, space_for};
        let free = self.attended(|_| storage::free_blocks(FILES))?;
        let mebibytes = free / 256;
        let said = match space_for(asked, free) {
            Space::Give(space) => return Ok(space),
            Space::Lowered(space) => {
                writeln!(self, "{mebibytes} MiB are free: the program may store {space} MiB this run, not {SPACE}").map_err(|_| Refusal::Print)?;
                return Ok(space);
            }
            Space::Refused(0) => writeln!(self, "{ERROR}{mebibytes} MiB are free: too little to let a program write{PLAIN}"),
            Space::Refused(fits) => {
                writeln!(self, "{ERROR}{mebibytes} MiB are free, and twice what a program may store must be: --space {fits}M or less fits{PLAIN}")
            }
        };
        self.failed += 1;
        Err(match said {
            Ok(()) => Refusal::Reported,
            Err(_) => Refusal::Print,
        })
    }

    /// Reads what `--lib` names into its part of `LIBRARIES`, where each
    /// stays mapped until its capability is deleted.
    fn read_libraries<'a>(
        &mut self,
        launch: &Launch<'a>,
        libraries: &mut alloc::vec::Vec<(Cow<'a, str>, storage::ProgramFile)>,
    ) -> Result<(), Refusal> {
        let mut left = storage::LIBRARY_MOST;
        for (n, path) in launch.libs.iter().copied().flatten().enumerate() {
            let file = self
                .read_one(path, n, left, &storage::LIBRARY)?
                .map_err(|(prefix, failure)| stick::said_on(self, &prefix, failure))?;
            left -= file.bytes as u64;
            libraries.push((path.into(), file));
        }
        Ok(())
    }

    /// Reads the library at `path`, of at most `most` bytes, as the `n`th.
    /// What went wrong with the file is answered and not said: with it, what
    /// its volume is said as, empty for the pool that has no name typed.
    #[allow(clippy::type_complexity)]
    fn read_one(
        &mut self,
        path: &str,
        n: usize,
        most: u64,
        words: &'static storage::Words,
    ) -> Result<Result<storage::ProgramFile, (alloc::string::String, console::shell::Failure)>, Refusal> {
        // Where the file is, as `--read` finds it.
        let at = At::typed(path);
        let place = match at.volume {
            Some(name) => self.place(name, at.path)?,
            None => self.unnamed()?,
        };
        if let Some(showing) = &mut self.showing {
            showing.library(n, &place, at.path);
        }
        self.read_in(place, path, n, most, words)
    }

    /// [`Self::read_one`], where `place` is where `path` is.
    #[allow(clippy::type_complexity)]
    fn read_in(
        &mut self,
        place: Place,
        path: &str,
        n: usize,
        most: u64,
        words: &'static storage::Words,
    ) -> Result<Result<storage::ProgramFile, (alloc::string::String, console::shell::Failure)>, Refusal> {
        let interrupt = self.interrupt;
        let at = At::typed(path);
        Ok(match place {
            Place::Pool => {
                self.files_there()?;
                let pool = if at.volume.is_some() { at.path } else { path };
                self.attended(|_| storage::read_library(pool, FILES, interrupt, LIBRARIES[n], most, words))
                    .map_err(|failure| (alloc::string::String::new(), failure))
            }
            Place::Pearl { .. } => return Err(Refusal::Said(PEARL_NOT_FOR_PROGRAMS)),
            Place::Stick { called, session } => self
                .attended(|shell| stick::read_library(session, at.path, interrupt, LIBRARIES[n], most, words, shell))
                .map_err(|failure| (alloc::format!("{called}:"), failure)),
        })
    }

    /// Reads, from `lib/` of the program's volume, each library of the
    /// system's that the program, or a library it was given, needs and was not
    /// given.
    fn read_shipped<'a>(
        &mut self,
        launch: &Launch<'a>,
        image: &[u8],
        libraries: &mut alloc::vec::Vec<(Cow<'a, str>, storage::ProgramFile)>,
    ) -> Result<(), Refusal> {
        let machine = user::spawn::MACHINE;
        // Before the files are parsed and held together, here and for the
        // start: a shell that runs out of heap ends. `read_listed` has parsed
        // them one at a time, under room of its own.
        if !room_for(nacre_linker::PARSE_ROOM.div_ceil(4096), 1) {
            return Err(Refusal::Said(NO_ROOM));
        }
        for (name, hash) in SHIPPED {
            // What is wrong with a file is said when all are checked.
            let needs = |found: Result<Library<'_>, _>| {
                found.is_ok_and(|file| file.needs().contains(&name.as_bytes()))
            };
            let mut needed = needs(Library::program(image, machine));
            let mut given = false;
            for (n, (path, file)) in libraries.iter().enumerate() {
                // SAFETY: `read_library` left `bytes` bytes mapped there,
                // which nothing writes while this looks at them.
                let bytes = unsafe { core::slice::from_raw_parts(LIBRARIES[n].here() as *const u8, file.bytes) };
                needed |= needs(Library::needing(bytes, machine).or_else(|_| Library::shipped(bytes, machine)));
                given |= nacre_posix::path::last(path.as_bytes()) == name.as_bytes();
            }
            if !needed || given {
                continue;
            }
            if hash.is_none() {
                return Err(self.cannot(format_args!("{name} is needed, and this system ships none")));
            }
            let n = libraries.len();
            if n == LIBRARIES.len() {
                return Err(self.cannot(format_args!("too many libraries")));
            }
            let taken: u64 = libraries.iter().map(|(_, file)| file.bytes as u64).sum();
            let path = match At::typed(launch.program).volume {
                Some(volume) => alloc::format!("{volume}:/lib/{name}"),
                None => alloc::format!("/lib/{name}"),
            };
            let file = match self.read_one(&path, n, storage::LIBRARY_MOST - taken, &storage::SHIPPED_LIBRARY)? {
                Ok(file) => file,
                Err((_, console::shell::Failure::Said(why))) if why == storage::NOT_THERE => {
                    return Err(self.cannot(format_args!("{name} is needed: it belongs at {path}")));
                }
                Err((_, console::shell::Failure::Said(why))) => return Err(self.cannot(format_args!("{path}: {why}"))),
                Err((prefix, failure)) => return Err(stick::said_on(self, &prefix, failure).into()),
            };
            let ours = hash.is_some_and(|hash| is_hex(&library::digest(n, &file), hash));
            // Kept with the others, to be deleted whatever follows.
            libraries.push((name.into(), file));
            if !ours {
                return Err(self.cannot(format_args!(
                    "{path} is not from the version of Nacre that is running: copy this version's {name} there"
                )));
            }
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
    /// made for the program. `needing` is the program if it needs libraries.
    fn check_libraries<'a>(
        &mut self,
        read: &'a [(Cow<'_, str>, storage::ProgramFile)],
        image: &'a [u8],
        needing: Option<&Library<'a>>,
        program: &str,
        pages: usize,
    ) -> Result<alloc::vec::Vec<Joined<'a>>, Refusal> {
        let mut joined: alloc::vec::Vec<Joined<'a>> = alloc::vec::Vec::new();
        if read.is_empty() && needing.is_none() {
            return Ok(joined);
        }
        // What the start block holds of their names, and leaves room for.
        let mut listed = 0;
        for (n, (path, file)) in read.iter().enumerate() {
            // SAFETY: `read_library` left `bytes` bytes mapped there, which
            // nothing writes until the capability is deleted, after the
            // program has started.
            let bytes: &'a [u8] =
                unsafe { core::slice::from_raw_parts(LIBRARIES[n].here() as *const u8, file.bytes) };
            let by_path = nacre_posix::path::last(At::typed(path).path.as_bytes());
            let ours = SHIPPED.iter().any(|(_, hash)| hash.is_some_and(|hash| is_hex(&library::digest(n, file), hash)));
            let library = match ours {
                true => Library::shipped(bytes, user::spawn::MACHINE),
                false => Library::needing(bytes, user::spawn::MACHINE),
            };
            let library = library.map_err(|why| self.not_joined(by_path, why, program))?;
            // The name a soname says, which is the file's, and so anyone's.
            let name = library.name().unwrap_or(by_path);
            // A name of the system's is its own libraries' alone.
            if !ours && SHIPPED.iter().any(|(shipped, _)| [name, by_path].contains(&shipped.as_bytes())) {
                return Err(self.cannot(format_args!("a library has the name of one the system ships, and is not it")));
            }
            if joined.iter().any(|j| j.name == name) {
                return Err(self.cannot(format_args!("two of the libraries have one name")));
            }
            joined.push(Joined { name, library, shipped: ours });
        }
        // Before the names are collected: a shell that runs out of heap ends.
        // With the program's own pages, which are split off before the second
        // wiring.
        let need = match nacre_linker::room(image, user::spawn::MACHINE, needing, &joined) {
            Ok(bytes) => bytes,
            Err(why) => return Err(self.not_wired(&why, &joined, program)),
        };
        if !room_for(need.div_ceil(4096), pages) {
            return Err(Refusal::Said(NO_ROOM));
        }
        if needing.is_none() {
            let lent = nacre_linker::exports(image, user::spawn::MACHINE, 0)
                .map_err(|why| self.not_joined(program.as_bytes(), why, program))?;
            if lent.is_empty() {
                return Err(self.cannot(format_args!("{program} takes no libraries: it was not linked to lend them its names")));
            }
        }
        // At no address in particular: what would refuse them at any.
        let mut at = 0;
        let wiring = wire(image, user::spawn::MACHINE, 0, needing, &joined, |_, span| {
            at += 2 * nacre_linker::SPAN_MOST;
            Some(at).filter(|_| span <= nacre_linker::SPAN_MOST)
        });
        match wiring {
            Ok(wiring) => {
                listed += wiring.exports.iter().flatten().map(|(name, _)| name.len() + 17).sum::<usize>();
                listed += wiring.starts.len() * 8;
            }
            Err(why) => return Err(self.not_wired(&why, &joined, program)),
        }
        if listed > nacre_start::MOST / 2 {
            return Err(self.cannot(format_args!("the libraries have too many names, or start functions")));
        }
        Ok(joined)
    }

    /// Prints why the program and its libraries are not joined.
    fn not_wired(&mut self, why: &Unjoined<'_>, joined: &[Joined<'_>], program: &str) -> Refusal {
        self.failed += 1;
        let said = write!(self, "{ERROR}")
            .and_then(|()| why.say(self, joined, program))
            .and_then(|()| writeln!(self, "{PLAIN}"));
        match said {
            Ok(()) => Refusal::Reported,
            Err(_) => Refusal::Print,
        }
    }

    /// Prints why the program is not started with what it was to have.
    fn cannot(&mut self, why: core::fmt::Arguments<'_>) -> Refusal {
        self.failed += 1;
        match writeln!(self, "{ERROR}{why}{PLAIN}") {
            Ok(()) => Refusal::Reported,
            Err(_) => Refusal::Print,
        }
    }

    /// `--input` and `--output`: reads the input whole, and checks the place of the output and makes its object. Everything is said
    /// before the program starts. Both come out of the shell's own memory, up to 4 MiB each, until the program has ended and its output
    /// has been read (`--mem` is another memory): on a shell of 16 MiB, with a program's file of up to 8 MiB held beside them, they may
    /// not both fit, and that is said.
    fn read_io(
        &mut self,
        launch: &Launch<'_>,
        program: Option<&str>,
        files: &[(alloc::string::String, u64)],
        input: &mut Option<storage::ProgramFile>,
        output: &mut Option<Output>,
    ) -> Result<(), Refusal> {
        if launch.input.is_none() && launch.output.is_none() {
            return Ok(());
        }
        // Both are files of the pool: a path with no volume's name is the pool's unless `default` says another.
        if self.default.is_some() {
            return Err(self.cannot(format_args!(
                "--input and --output are files of the pool, and `default` puts paths with no name on another volume: type `default` first"
            )));
        }
        self.files_there()?;
        // A --read or --write handed over under the name of one of these beside it is refused, whatever its kind: a program finds its
        // input and its output by kind and name, and two of one name is a thing to get wrong.
        let taken = [(launch.input.is_some(), INPUT_NAME, "--input"), (launch.output.is_some(), OUTPUT_NAME, "--output")];
        for (used, name, option) in taken {
            let by_name = files.iter().map(|(opened, _)| opened.as_str()).chain(launch.reads.iter().copied().flatten());
            if used && by_name.into_iter().any(|opened| opened == name) {
                return Err(self.cannot(format_args!("{option} hands over a handle named {name}, and a --read or --write of that name is handed over too: name it another way")));
            }
        }
        let interrupt = self.interrupt;
        let no_room = if launch.input.is_some() && launch.output.is_some() {
            "no room for the input and the output: they come out of the shell's own memory (4 MiB each at most, beside the program's file), and not of --mem"
        } else if launch.input.is_some() {
            "no room for the input: it comes out of the shell's own memory (4 MiB at most, beside the program's file), and not of --mem"
        } else {
            "no room for the output: it comes out of the shell's own memory (4 MiB, beside the program's file), and not of --mem"
        };
        if let Some(typed) = launch.input {
            let mut at = alloc::string::String::new();
            console::policy::resolve(typed, &mut at).map_err(Refusal::Said)?;
            let file = match storage::read_input(at.trim_start_matches('/'), FILES, interrupt, INPUT_AT, INPUT_MOST as u64) {
                Ok(file) => file,
                Err(Refusal::Said("no room to read it")) => return Err(self.cannot(format_args!("{no_room}{}", free_now()))),
                Err(Refusal::Said(why)) => return Err(self.cannot(format_args!("--input {typed}: {why}"))),
                Err(other) => return Err(other),
            };
            self.next_io.0 = Some(at);
            *input = Some(file);
        }
        let Some(typed) = launch.output else { return Ok(()) };
        let mut at = alloc::string::String::new();
        console::policy::resolve(typed, &mut at).map_err(Refusal::Said)?;
        // What this run is made of may not be replaced by it: the program, its libraries, and the runner. (What `--write` may reach is
        // the person's word, as it is today.)
        let mut own = alloc::vec![("the WebAssembly runner", alloc::string::String::from(RUNNER_PATH))];
        if let Some(program) = program {
            let mut path = alloc::string::String::new();
            if console::policy::resolve(program, &mut path).is_ok() {
                own.push(("the program itself", path));
            }
        }
        for lib in launch.libs.iter().flatten() {
            let mut path = alloc::string::String::new();
            if console::policy::resolve(lib, &mut path).is_ok() {
                own.push(("one of its libraries", path));
            }
        }
        for (what, file) in &own {
            if console::policy::reaches(&at, file) {
                return Err(self.cannot(format_args!("--output {typed} would replace {what}: refused")));
            }
        }
        // Where it goes, and room by estimate: the capacity, and a megabyte over.
        let blocks = ((nacre_start::OUTPUT_HEADER + nacre_start::OUTPUT_MOST).div_ceil(4096) + 256) as u64;
        match storage::target(FILES, at.trim_start_matches('/'), blocks) {
            Ok(_) => {}
            Err(Refusal::Kept) => return Err(self.cannot(format_args!("--output {typed}: that file is kept (`keep off` it first)"))),
            Err(Refusal::Said(why)) => return Err(self.cannot(format_args!("--output {typed}: {why}"))),
            Err(other) => return Err(other),
        }
        let bytes = nacre_start::OUTPUT_HEADER + nacre_start::OUTPUT_MOST;
        let Ok(memory) = user::allocate(bytes.div_ceil(4096)) else {
            return Err(self.cannot(format_args!("{no_room}{}", free_now())));
        };
        if user::map(memory, OUTPUT_AT.at(bytes)).is_err() {
            let _ = delete(memory);
            return Err(self.cannot(format_args!("{no_room}{}", free_now())));
        }
        // SAFETY: the object is mapped writable there, and nothing else touches it before the program has it. The size of the whole
        // object is what the program reads first: its room is that less 8, and the word is above any length it may give, so that a
        // program that gave none is told from one that did. The shell does not read it back.
        unsafe { (OUTPUT_AT.here() as *mut u64).write(((nacre_start::OUTPUT_HEADER + nacre_start::OUTPUT_MOST) as u64).to_le()) };
        // The shell's own capability, which keeps the object when this one is deleted, and with it the mapping.
        let kept = derive(memory, rights::READ | rights::WRITE, 0);
        let _ = delete(memory);
        let Ok(kept) = kept else {
            return Err(self.cannot(format_args!("{no_room}{}", free_now())));
        };
        self.next_io.1 = Some(at.clone());
        *output = Some(Output { memory: kept, path: at });
        Ok(())
    }

    /// Whether the runner takes this compiled file, and says, in words, what to do if it does not.
    fn component_fits(&mut self, launch: &Launch<'_>, made: &nacre_start::wasm::Compiled<'_>) -> Result<(), Refusal> {
        if launch.libs[0].is_some() {
            return Err(self.cannot(format_args!("a compiled WebAssembly program has no shared libraries: leave out --lib")));
        }
        match made.fits() {
            Ok(()) => Ok(()),
            Err(why) => Err(self.cannot(format_args!("{why}"))),
        }
    }

    /// Reads the runner of compiled components, from the one place it is (`RUNNER_PATH`), whole, once: what is hashed is what is
    /// started. A runner that is not the one that was started before in this boot is said, once; that is all the check is (a runner
    /// replaced before the boot is not found, and a program given `--write` over `/bin` can replace it as it can any program there).
    fn read_runner(&mut self) -> Result<storage::ProgramFile, Refusal> {
        self.files_there()?;
        let interrupt = self.interrupt;
        let file = match storage::read_program(RUNNER_PATH, FILES, interrupt, RUNNER) {
            Ok(file) => file,
            Err(Refusal::Said(why)) if why == storage::NOT_THERE => {
                return Err(self.cannot(format_args!(
                    "a compiled WebAssembly program is run by {RUNNER_PATH}, which is not on this machine: put it in the pool's /bin"
                )));
            }
            // Any other reason (interrupted, no room, an unreadable file) is said as it is.
            Err(other) => return Err(other),
        };
        // SAFETY: `read_program` left `bytes` bytes mapped there after the length, which nothing writes until the capability is deleted.
        let bytes = unsafe { core::slice::from_raw_parts((RUNNER.here() + storage::HEADER) as *const u8, file.bytes) };
        let before = user::clock();
        let hash = nacre_linker::list::hash(bytes);
        let took = user::clock().saturating_sub(before);
        if let Some((size, earlier, _)) = self.runner
            && (size != bytes.len() || earlier != hash)
        {
            let _ = writeln!(
                self,
                "{ERROR}{RUNNER_PATH} is not the runner that was started before in this boot (SHA-256 now {}){PLAIN}",
                nacre_linker::list::hex(&hash)
            );
        }
        // Remembered when the component has started (`launch`): a start that was not made, a "no" to the question of a policy among
        // them, has not used up the warning.
        self.runner_read = Some((bytes.len(), hash, took));
        Ok(file)
    }

    /// `launch` of a file that has been read.
    #[allow(clippy::too_many_arguments)]
    fn launch_file(
        &mut self,
        launch: &Launch<'_>,
        image: &[u8],
        files: &[(&str, u64)],
        read: &[(Cow<'_, str>, storage::ProgramFile)],
        arguments: &[&[u8]],
        pages: usize,
        place: usize,
        said: Option<&str>,
        folders: Option<&Folders>,
        on_stick: Option<&OnStick>,
        component: bool,
        output: Option<u64>,
    ) -> Result<u32, Refusal> {
        // The file is anyone's: the loader's checks, before anything is made
        // for it, and said here in words.
        let name = At::typed(launch.program).path.rsplit('/').next().unwrap_or("?");
        let mut needing = None;
        let mut parsed = loader::parse(image, user::spawn::MACHINE, &loader::Limits::NACRE);
        // One that needs libraries is the loader's to check but for what they
        // are joined by, which is the linker's.
        if let Err(error) = parsed {
            match Library::program(image, user::spawn::MACHINE) {
                Ok(found) if !found.needs().is_empty() => {
                    needing = Some(found);
                    parsed = loader::parse_needing(image, user::spawn::MACHINE, &loader::Limits::NACRE);
                }
                Err(why) if error == loader::ElfError::Needs => {
                    return Err(self.not_joined(name.as_bytes(), why, name));
                }
                _ => {}
            }
        }
        match parsed {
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
        let libraries = self.check_libraries(read, image, needing.as_ref(), name, pages)?;
        // Their pages come out of the program's budget too.
        let theirs: u64 = libraries.iter().map(|l| l.library.pages()).sum();
        if theirs >= pages as u64 {
            return Err(self.cannot(format_args!("too little memory for this program and its libraries (--mem)")));
        }
        // Its memory is a policy file's word: it counts as asked for only once the person has confirmed the file (`confirmed`, below).
        // A `.wasm` asked its policy question before it translated: then `policy_done` says a policy was there, and it passed `wanted`.
        let asked_before = self.policy_done.take();
        let by_policy = asked_before.unwrap_or_else(|| self.showing.is_some());
        let mut confirmed = asked_before == Some(true);
        // Everything is read and checked, and what is handed over is there.
        if let Some(showing) = self.showing.take() {
            self.from_remembered = showing.remembered.is_some();
            // `wanted` ends without an error only for a yes to the screen that showed this memory, or for an entry of `policy allow` whose
            // pins all still match: that is the confirmation.
            self.wanted(showing, read, pages)?;
            confirmed = true;
        }
        let start = Start {
            name: Name::new(name),
            image,
            index: abi::boot::MAX_IMAGES + place,
            pages,
            arguments: Some(arguments),
            place,
            said,
            files,
            libraries: &libraries,
            library_paths: read,
            needing: needing.as_ref(),
            folders,
            on_stick,
            // A component that was given no memory has its default counted (8 MiB, more for a large file) as if it had been asked for, under a policy too: the person
            // says yes to the question that shows the number. The memory a permission file names counts the same, once the person has
            // confirmed that file in this start (`counts_as_asked`); `pages` is the amount that was shown.
            asked: if console::shell::counts_as_asked(component, launch.mem.is_some(), by_policy, confirmed) { pages } else { 0 },
            component,
            output,
            console: !launch.window,
            window: launch.window,
        };
        self.kept_back = false;
        self.take_on(&start).map_err(|error| match error {
            RunError::NoRoom if self.kept_back => Refusal::Said(NOT_ASKED),
            RunError::NoRoom if component && launch.mem.is_none() => Refusal::Said(NO_ROOM_COMPONENT),
            RunError::NoRoom => Refusal::Said(NO_ROOM),
            other => run_said(other),
        })
    }
}

/// Takes back the capabilities of a window.
fn drop_window(window: desktop::Made) {
    for slot in window.caps.into_iter().flatten() {
        let _ = revoke(slot);
        let _ = delete(slot);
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

/// What `rename` from one volume to another is told.
const ACROSS: &str = "rename is within one volume: copy it, look at the copy, then remove the old one";
/// What is refused of a stick's Pearl partition for now: libraries are not handed to programs, and (but in the `pearl-writes` build) nothing is written to it.
const PEARL_NOT_FOR_PROGRAMS: &str = "not yet: a Pearl stick's libraries are not handed to programs; copy them to the pool with copy";
const PEARL_READ_ONLY: &str = "not yet: a Pearl stick cannot be written to";
/// What a program's write folder and a download to a Pearl stick say: in the build that writes a stick through the shell, not that it cannot be written.
const PEARL_RUN_WRITE: &str = if PEARL_WRITES { "not yet: a program is not given a Pearl stick to write: write to the pool and copy it" } else { PEARL_READ_ONLY };
const PEARL_FETCH: &str = if PEARL_WRITES { "not yet: a download is not written to a Pearl stick: fetch to the pool and copy it" } else { PEARL_READ_ONLY };
/// Whether this kernel writes a Pearl stick at all (`pearl-writes`).
const PEARL_WRITES: bool = cfg!(feature = "pearl-writes");

impl Jobs {
    fn sources(&self) -> volumes::Sources {
        volumes::Sources {
            files: self.files.then_some(FILES),
            off: self.off.files_off(),
            stick: self.stick.then_some(STICK),
            argument: self.argument,
        }
    }

    /// The volume called `typed` (`volumes::place`).
    fn place(&mut self, typed: &str, path: &str) -> Result<Place, Refusal> {
        let (sources, interrupt) = (self.sources(), self.interrupt);
        self.with_names(|shell, names| volumes::place(sources, names, typed, path, false, interrupt, shell))
    }

    /// The same for a command that only reads: the label alone of the one volume that has it is enough (`docs/design-volumes.md` 4.6), and the
    /// answer says the whole name. Never for one that changes something or starts a program, and nothing that is kept holds what was typed.
    fn place_reading(&mut self, typed: &str, path: &str) -> Result<Place, Refusal> {
        let (sources, interrupt) = (self.sources(), self.interrupt);
        self.with_names(|shell, names| volumes::place(sources, names, typed, path, true, interrupt, shell))
    }

    /// `run`, attended, with what is remembered of names beside the shell.
    fn with_names<T>(&mut self, run: impl FnOnce(&mut Self, &mut alias::Held) -> T) -> T {
        let mut names = core::mem::take(&mut self.names);
        let done = self.attended(|shell| run(shell, &mut names));
        self.names = names;
        done
    }

    /// Reads the aliases, so that what is said of the pool uses its alias.
    fn read_names(&mut self) -> Result<(), Refusal> {
        let sources = self.sources();
        self.with_names(|shell, names| names.load(sources, shell))
    }

    /// Refuses, while the default volume is another than the usual one, what
    /// changes files and names no volume. The pool otherwise.
    fn usual(&mut self) -> Result<Place, Refusal> {
        let Some(chosen) = &self.default else {
            return Ok(Place::Pool);
        };
        let called = chosen.called.clone();
        match writeln!(self, "{ERROR}{called} is the default: to change files, name the volume{PLAIN}") {
            Ok(()) => Err(Refusal::Reported),
            Err(_) => Err(Refusal::Print),
        }
    }

    /// The volume of a path with no name, for what only reads.
    fn unnamed(&mut self) -> Result<Place, Refusal> {
        let Some(chosen) = self.default.take() else {
            return Ok(Place::Pool);
        };
        let sources = self.sources();
        let session = self.attended(|shell| volumes::still(sources, &chosen, shell));
        let called = chosen.called.clone();
        self.default = Some(chosen);
        Ok(Place::Stick { called, session: session? })
    }

    fn stick_read_only(&mut self, called: &str) -> Refusal {
        #[cfg(not(feature = "stick-save"))]
        let why = "is read-only: Nacre does not write FAT";
        #[cfg(feature = "stick-save")]
        let why = "takes new files alone, and only with copy";
        match writeln!(self, "{ERROR}{called} {why}{PLAIN}") {
            Ok(()) => Refusal::Reported,
            Err(_) => Refusal::Print,
        }
    }

    /// No program is handed a stick to write, in any kernel.
    fn stick_not_for_programs(&mut self, called: &str) -> Refusal {
        #[cfg(not(feature = "stick-save"))]
        return self.stick_read_only(called);
        #[cfg(feature = "stick-save")]
        match writeln!(self, "{ERROR}{called} is read-only for programs{PLAIN}") {
            Ok(()) => Refusal::Reported,
            Err(_) => Refusal::Print,
        }
    }

    /// `copy` to the stick called `called`, which `volume` names: new files in
    /// its top folder, from the pool (`docs/design-stick-write.md` 2).
    #[cfg(feature = "stick-save")]
    fn save_to_stick(&mut self, froms: &[At<'_>], volume: &str, to: Destination<'_>, called: alloc::string::String, session: user::stick::Session) -> Result<(), Refusal> {
        const FROM_STICK: Refusal = Refusal::Said("a file of a stick is not copied to a stick: copy it to Nacre first");
        if self.names.refuse_once() {
            return Err(Refusal::Said("nothing was copied: type it again if this is the stick you mean"));
        }
        if froms.len() > 1 && !to.into {
            return Err(Refusal::Said("several files keep their names: copy <file> <file> NAME:"));
        }
        if froms.len() > user::stick::MAX_SAVES {
            return Err(Refusal::Said("at most 16 files are copied to a stick at once"));
        }
        let mut files: alloc::vec::Vec<(&str, alloc::string::String)> = alloc::vec::Vec::new();
        for from in froms {
            let (folder, name) = to.place(from.path);
            if !folder.is_empty() {
                return Err(Refusal::Said("a file is saved to the top folder of a stick alone: copy <file> NAME:<FILE.TXT>"));
            }
            let Some(name) = user::stick::save_name(name) else {
                if froms.len() > 1 {
                    self.write_str(ERROR)?;
                    print_bytes(self, from.path.as_bytes(), false)?;
                    writeln!(self, ": copy it by itself, under another name{PLAIN}")?;
                }
                return Err(Refusal::Said(
                    "a new file on a stick is called by at most 8 letters and digits, a dot and 3 more: copy <file> NAME:<FILE.TXT>",
                ));
            };
            if let Some((other, _)) = files.iter().find(|(_, had)| *had == name) {
                self.write_str(ERROR)?;
                print_bytes(self, other.as_bytes(), false)?;
                self.write_str(" and ")?;
                print_bytes(self, from.path.as_bytes(), false)?;
                writeln!(self, " would both be {name} on the stick: copy one by itself, under another name{PLAIN}")?;
                return Err(Refusal::Reported);
            }
            files.push((from.path, name));
        }
        // The default volume, where it is not the pool, is a stick.
        if self.default.is_some() && froms.iter().any(|from| from.volume.is_none()) {
            return Err(FROM_STICK);
        }
        let mut session = session;
        let mut asked = None;
        for from in froms.iter().filter(|from| from.volume.is_some()) {
            // To ask what this is called takes the stick's session: another is
            // opened then, on the same stick as it was put in.
            let Some(name) = from.volume.filter(|_| from.volume != asked) else {
                continue;
            };
            asked = from.volume;
            let number = session.number();
            drop(session);
            let Place::Pool = self.place(name, from.path)? else {
                return Err(FROM_STICK);
            };
            session = match self.place(volume, to.path)? {
                Place::Stick { session, .. } if session.number() == number => session,
                _ => return Err(Refusal::Said("the stick was changed: try again")),
            };
        }
        self.files_there()?;
        self.read_names()?;
        self.unstopped()?;
        let (sources, interrupt) = (self.sources(), self.interrupt);
        let was = volumes::known_by(&session);
        self.attended(|shell| {
            let (done, switched) = stick::save(session, &called, &files, FILES, interrupt, shell);
            if switched {
                volumes::back(sources, &mut shell.names, shell.default.as_mut(), was, interrupt);
            }
            done
        })
    }
}

/// What a name stands for, to tell whether two names stand for the same.
#[derive(PartialEq, Eq)]
enum Stand {
    Pool,
    /// A FAT stick, by its session's number, which another stick does not have.
    Stick(u64),
    /// A Pearl stick, by what it is called.
    Pearl(alloc::string::String),
}

impl Stand {
    fn of(place: &Place) -> Stand {
        match place {
            Place::Pool => Stand::Pool,
            Place::Stick { session, .. } => Stand::Stick(session.number()),
            Place::Pearl { called, .. } => Stand::Pearl(called.clone()),
        }
    }
}

/// The commands that may change something, each under one watch.
impl Jobs {
    /// The check before a change to a Pearl stick: one older than this start has seen it is not written (`volumes::before_write`).
    #[cfg(feature = "pearl-writes")]
    fn before_pearl_write(&mut self, slot: u64) -> Result<(), Refusal> {
        let mut names = core::mem::take(&mut self.names);
        let done = volumes::before_write(&mut names, slot, self);
        self.names = names;
        done
    }

    #[cfg(not(feature = "pearl-writes"))]
    fn before_pearl_write(&mut self, _slot: u64) -> Result<(), Refusal> {
        Ok(())
    }

    /// What this start sees of the stick after a change: the newest state it has.
    #[cfg(feature = "pearl-writes")]
    fn after_pearl_write(&mut self, slot: u64) {
        volumes::watch_stick(&mut self.names, slot);
    }

    #[cfg(not(feature = "pearl-writes"))]
    fn after_pearl_write(&mut self, _slot: u64) {}

    /// What the name of a volume stands for; none is the default's.
    fn stands(&mut self, volume: Option<&str>) -> Result<Stand, Refusal> {
        let place = match volume {
            Some(name) => self.place(name, "")?,
            None => self.usual()?,
        };
        Ok(Stand::of(&place))
    }

    fn file_watched(&mut self, command: FileCommand<'_>) -> Result<(), Refusal> {
        let (at, to) = match command {
            FileCommand::Rename(from, _, to) => (from, to.volume),
            FileCommand::List(at)
            | FileCommand::Show(at)
            | FileCommand::Write(at, _)
            | FileCommand::Remove(at, _)
            | FileCommand::Folder(at)
            | FileCommand::ShowVersion(at, _)
            | FileCommand::Versions(at)
            | FileCommand::Restore(at, _)
            | FileCommand::Info(at)
            | FileCommand::Keep(at, _) => (at, None),
        };
        let changes = command.changes();
        // What the second name of a rename stands for, asked first: the session that is kept is then `at`'s. A name with no volume is the
        // default's, as it is for the first.
        let second = match command {
            FileCommand::Rename(..) => Some(self.stands(to)?),
            _ => None,
        };
        let place = match at.volume {
            Some(name) if changes => self.place(name, at.path)?,
            Some(name) => self.place_reading(name, at.path)?,
            None if changes => self.usual()?,
            None => self.unnamed()?,
        };
        // A rename is within one volume, whichever two names it is given: what they stand for is compared, not their spelling or their kinds.
        if let Some(second) = second
            && second != Stand::of(&place)
        {
            return Err(Refusal::Said(ACROSS));
        }
        let interrupt = self.interrupt;
        match place {
            // Only the build of the Pearl stick's writes changes a Pearl stick (`docs/design-pearl-sticks.md` 7.1); the others refuse, as they did.
            Place::Pearl { .. } if !PEARL_WRITES && (changes || to.is_some()) => return Err(Refusal::Said(PEARL_READ_ONLY)),
            Place::Pearl { grant, .. } => {
                self.read_names()?;
                let slot = grant.slot();
                if PEARL_WRITES && changes {
                    self.before_pearl_write(slot)?;
                }
                let done = storage::run_on_stick(command, slot, interrupt, self);
                if PEARL_WRITES && changes {
                    self.after_pearl_write(slot);
                }
                done
            }
            Place::Pool => {
                self.files_there()?;
                self.read_names()?;
                self.unstopped()?;
                storage::run(command, FILES, interrupt, self)
            }
            Place::Stick { called, session } => {
                let done = match command {
                    FileCommand::List(at) => self.attended(|shell| stick::list(session, &called, at.path, interrupt, shell)),
                    FileCommand::Show(at) => self.attended(|shell| stick::show(session, at.path, interrupt, shell)),
                    FileCommand::ShowVersion(..) | FileCommand::Versions(_) | FileCommand::Info(_) => {
                        Err(Refusal::Said("a stick keeps no versions"))
                    }
                    _ => Err(self.stick_read_only(&called)),
                };
                done.map_err(|failure| stick::said_on(self, &alloc::format!("{called}:"), failure))
            }
        }
    }

    fn copy_watched(&mut self, from: At<'_>, to: Destination<'_>) -> Result<(), Refusal> {
        let mut to_pearl: Option<volumes::PearlGrant> = None;
        match to.volume {
            Some(name) => {
                match self.place(name, to.path)? {
                    // Written through the stick's own service; read from the pool.
                    Place::Pearl { grant, .. } if PEARL_WRITES => to_pearl = Some(grant),
                    Place::Pearl { .. } => return Err(Refusal::Said(PEARL_READ_ONLY)),
                    _ => {}
                }
                #[cfg(not(feature = "stick-save"))]
                if let Place::Stick { called, .. } = self.place(name, to.path)? {
                    return Err(self.stick_read_only(&called));
                }
                #[cfg(feature = "stick-save")]
                if let Place::Stick { called, session } = self.place(name, to.path)? {
                    return self.save_to_stick(&[from], name, to, called, session);
                }
            }
            // What changes files needs a name while the default is another.
            None => {
                self.usual()?;
            }
        }
        let place = match from.volume {
            Some(name) => self.place(name, from.path)?,
            None => self.unnamed()?,
        };
        self.files_there()?;
        self.read_names()?;
        self.unstopped()?;
        let stick_dest = to_pearl.as_ref().map(volumes::PearlGrant::slot);
        let interrupt = self.interrupt;
        match place {
            // Read through the stick's own file service, written through the pool's: two grants, and nothing is written to the stick.
            Place::Pearl { .. } if to_pearl.is_some() => Err(Refusal::Said("a file goes to a Pearl stick from the pool: copy it to the pool first")),
            Place::Pearl { grant, .. } => {
                let stick = grant.slot();
                self.attended(|shell| storage::copy(from.path, to, stick, FILES, false, interrupt, shell))
            }
            Place::Pool if stick_dest.is_some() => {
                let stick = stick_dest.unwrap_or(FILES);
                self.before_pearl_write(stick)?;
                let done = self.attended(|shell| storage::copy(from.path, to, FILES, stick, true, interrupt, shell));
                self.after_pearl_write(stick);
                done
            }
            Place::Pool => self.attended(|shell| storage::copy(from.path, to, FILES, FILES, false, interrupt, shell)),
            Place::Stick { .. } if to_pearl.is_some() => Err(Refusal::Said("a file goes to a Pearl stick from the pool: copy it to the pool first")),
            Place::Stick { called, session } => {
                self.attended(|shell| stick::copy(session, &called, from, to, FILES, interrupt, shell))
            }
        }
    }

    /// `copy` with several files.
    #[cfg(feature = "stick-save")]
    fn copy_all_watched(&mut self, from: Sources<'_>, to: Destination<'_>) -> Result<(), Refusal> {
        if let Some(name) = to.volume
            && let Place::Stick { called, session } = self.place(name, to.path)?
        {
            let froms: alloc::vec::Vec<At<'_>> = from.each().collect();
            return self.save_to_stick(&froms, name, to, called, session);
        }
        Err(Refusal::Said("several files at once go to a USB stick alone: copy <file> <file> NAME:"))
    }

    fn net_watched(&mut self, command: NetCommand<'_>) -> Result<(), Refusal> {
        if !self.network {
            return Err(Refusal::Said("there is no network"));
        }
        if let NetCommand::Fetch(_, to) = command {
            if to.volume.is_none() {
                self.usual()?;
            }
            if let Some(name) = to.volume
                && let Place::Pearl { .. } = self.place(name, to.path)?
            {
                return Err(Refusal::Said(PEARL_FETCH));
            }
            if let Some(name) = to.volume
                && let Place::Stick { called, .. } = self.place(name, to.path)?
            {
                return Err(self.stick_read_only(&called));
            }
            if self.off.files_off() {
                return Err(Refusal::Said(FILES_OFF));
            }
            if self.files {
                self.read_names()?;
            }
            self.unstopped()?;
        }
        let (files, interrupt) = (self.files.then_some(FILES), self.interrupt);
        // `fetch https://` needs the image, the generator and the clock; not every kernel has them.
        let image = self.boot.image("tls");
        let index = self.boot.entries().position(|(n, _)| n == "tls").unwrap_or(0);
        let tls = (self.argument & WITH_TLS != 0 && !image.is_empty()).then_some(network::Tls { image, faults: self.faults, badge: index as u64 });
        if tls.is_some() && nettime::there() {
            // A round of `time` gives the place up.
            nettime::make_room();
        }
        self.attended(|shell| network::run(command, NETWORK, files, interrupt, tls, shell))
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
        let more = reader.page(view, rows - 2, columns, &mut self.out).map_err(|_| console::shell::Failure::Print)?;
        self.log = more.then_some(reader);
        Ok(more)
    }

    // Said again, for whoever has scrolled it away.
    fn after_help(&mut self) -> fmt::Result {
        if self.off.files_off() {
            return writeln!(self, "{FILES_OFF}");
        }
        let argument = self.argument;
        say_files(self, argument)?;
        self.say_memory()
    }

    fn off(&mut self) -> Result<(), Refusal> {
        // A Pearl stick that is served is put away first, so that its line comes before the pool's and "safe to power off" is the last.
        if let Some(endpoint) = self.sources().stick {
            let interrupt = self.interrupt;
            volumes::eject_served(endpoint, interrupt, self).map_err(|_| Refusal::Said("interrupted while the stick was put away: the files were NOT finished; type off again"))?;
        }
        if self.argument & WITH_OFF == 0 {
            writeln!(self, "there are no files to finish")?;
            if self.argument & DISK_IN_DOUBT != 0 {
                return Err(Refusal::Said("the disk did NOT confirm that it is ready for the power to go"));
            }
            writeln!(self, "safe to power off")?;
            return Ok(());
        }
        // What has ended is written first; then every program that would still put an output in a file is named, for it will not be.
        self.reap();
        let waiting: alloc::vec::Vec<(u32, alloc::string::String)> = (0..RUNNING)
            .filter(|&place| self.outputs[place].is_some())
            .filter_map(|place| self.jobs[place].map(|job| (job.number, alloc::string::String::from(job.name.text()))))
            .collect();
        if !waiting.is_empty() && !self.off.files_off() {
            for (number, name) in &waiting {
                writeln!(self, "{number} {name} is still running, with an output waiting for a file: it cannot be written once the files are finished, so it is lost (let the program end first; `end {number}` loses it too)")?;
            }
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
        self.next_io = (None, None);
        self.from_remembered = false;
        self.term_asked = false;
        self.reap();
        let Some((image, index)) = self.embedded(name) else {
            return Err(RunError::NoSuchProgram);
        };
        let Some(place) = self.free_place() else {
            self.failed += 1;
            return Err(RunError::NoRoom);
        };
        self.take_on(&Start { name: Name::new(name), image, index, pages: PAGES, arguments: None, place, said: None, files: &[], libraries: &[], library_paths: &[], needing: None, folders: None, on_stick: None, asked: 0, component: false, output: None, console: true, window: false })
    }

    fn free_mib(&mut self) -> Option<(usize, usize)> {
        Some((free_pages() / 256, pool() / 256))
    }

    fn launch(&mut self, launch: Launch<'_>) -> Result<u32, Refusal> {
        self.policy_seen = None;
        self.from_remembered = false;
        // A program that is a file has what the owner allowed it, if anything (`remembered.rs`); a start that says its own policy, or is
        // being asked about, goes on as it is.
        if launch.is_file() && self.showing.is_none() {
            if let Some(started) = self.remembered_start(&launch)? {
                return started;
            }
        }
        // What an earlier run read for its `--input` and `--output` and did not start with is of no other: every start begins with none
        // (`take_on`, which takes it, is reached from here and from `run` alone).
        self.next_io = (None, None);
        if launch.term && self.argument & user::link::shell::WITH_TERM == 0 {
            return Err(Refusal::Said("--term: there is no program for text windows here"));
        }
        self.term_asked = launch.term;
        self.reap();
        let embedded = if launch.is_file() {
            None
        } else {
            Some(self.embedded(launch.program).ok_or(Refusal::Said("no such program"))?)
        };
        // What asks about a policy is on the way of a file.
        if embedded.is_some() && self.showing.is_some() {
            return Err(Refusal::Said("--policy takes a program that is a file"));
        }
        let Some(place) = self.free_place() else {
            let most = self.running_most;
            return Err(self.cannot(format_args!(
                "no room to start it: {most} programs run already, the most this shell has places for (end one, or wait for one to end)"
            )));
        };
        // The path as typed, then the words after it.
        let mut arguments = alloc::vec::Vec::new();
        arguments.push(launch.program.as_bytes());
        arguments.extend(words(launch.arguments).map(str::as_bytes));
        let mut pages = launch.mem.map_or(PAGES, |bytes| bytes.div_ceil(4096) as usize);
        let mut asked = launch.mem.filter(|_| self.showing.is_none()).map_or(0, |_| pages);
        if launch.window {
            if !self.desktop {
                return Err(Refusal::Said("--window: there is no screen program here"));
            }
            // Where the person named no memory, a window's picture has its
            // own beside the usual: as large as the screen's, which the
            // window of a program that is alone is nearly.
            if launch.mem.is_none() {
                pages += self.picture_pages();
                asked = pages;
            }
        }
        let mut files = alloc::vec::Vec::new();
        let mut folders = None;
        let mut on_stick = None;
        let mut libraries = alloc::vec::Vec::new();
        let is_file = embedded.is_none();
        if !is_file && launch.libs[0].is_some() {
            return Err(Refusal::Said("only a program from a file takes libraries"));
        }
        if launch.window && launch.output.is_some() {
            return Err(Refusal::Said("--output is not with --window: such a program is not waited for"));
        }
        // Said where the program is not from the usual volume.
        let mut elsewhere = None;
        // Whether the program is a file of a Pearl stick: a plain component is not started from one yet (its translation would be kept).
        let mut from_pearl = false;
        // The program's file, once it is read.
        let mut program = None;
        // The WebAssembly runner, read as a program is, if the file is a compiled component.
        let mut runner: Option<storage::ProgramFile> = None;
        // A plain WebAssembly component, which is translated after the person's yes (`wasm_run.rs`).
        let mut plain: Option<wasm_run::Plain> = None;
        let mut plain_run = false;
        // Whether a compiled file is a component (or a core module), once it is looked at.
        let mut compiled_component = true;
        // A compiled program's object after `seal_component` took the right to write it from the shell: the read only capability that is
        // deleted in its place (the capability that wrote it is gone at the first step, whatever follows, and is not deleted again).
        let sealed = core::cell::Cell::new(false);
        let sealed_read = core::cell::Cell::new(None::<u64>);
        // `--input`, read, and `--output`, made: the shell's capability of it and the file's path.
        let mut input: Option<storage::ProgramFile> = None;
        let mut output: Option<Output> = None;
        let mut in_pool: Option<alloc::string::String> = None;
        let reading = |shell: &mut Self| {
            shell.hand_over(&launch, &mut files, &mut folders, &mut on_stick)?;
            shell.read_libraries(&launch, &mut libraries)?;
            let file = match is_file {
                true => {
                    // Where the file is: its volume and its path there.
                    let at = At::typed(launch.program);
                    let from = match at.volume {
                        Some(name) => shell.place(name, at.path)?,
                        None => shell.unnamed()?,
                    };
                    if let Some(showing) = &mut shell.showing {
                        showing.program(&from, at.path);
                    }
                    let interrupt = shell.interrupt;
                    let file = match from {
                        // Read once, whole, through the stick's own file service; what is started is what was read. Nothing of the stick is
                        // written, and nothing of a stick's `.nacre` is a program (it is an ordinary folder there, and the shell's name).
                        Place::Pearl { called, grant } => {
                            if shell.showing.is_some() {
                                return Err(Refusal::Said("not yet: a program on a Pearl stick has no policy"));
                            }
                            if console::shell::in_shells(at.path.trim_matches('/'), "") {
                                return Err(Refusal::Said("a program is not started from a stick's .nacre: copy it to the pool"));
                            }
                            let file = storage::read_program(at.path, grant.slot(), interrupt, IMAGE).map_err(storage::stick_failure);
                            let file = file.map_err(|failure| stick::said_on(shell, &alloc::format!("{called}:"), failure))?;
                            from_pearl = true;
                            elsewhere = Some((called, at.path));
                            file
                        }
                        Place::Stick { called, session } => {
                            let file = stick::read_program(session, at.path, interrupt, IMAGE, shell);
                            let file = file.map_err(|failure| stick::said_on(shell, &alloc::format!("{called}:"), failure))?;
                            elsewhere = Some((called, at.path));
                            file
                        }
                        Place::Pool => {
                            shell.files_there()?;
                            in_pool = Some(alloc::string::String::from(at.path));
                            storage::read_program(at.path, FILES, interrupt, IMAGE)?
                        }
                    };
                    Some(file)
                }
                false => None,
            };
            // Kept where it is deleted whatever follows.
            program = file;
            if let Some(file) = &program {
                // SAFETY: the program's file was just read there, `bytes`
                // bytes of it after the length that goes before them, which
                // nothing writes until it has started.
                let image = unsafe { core::slice::from_raw_parts((IMAGE.here() + storage::HEADER) as *const u8, file.bytes) };
                // Of the same bytes: whether it is the file that was allowed a policy, or where the same file is.
                shell.hashed(image)?;
                // What it is is told by its bytes, once: the same that are handed over or started.
                match nacre_start::wasm::classify(image) {
                    nacre_start::wasm::File::Compiled(made) => {
                        if launch.input.is_some() || launch.output.is_some() {
                            return Err(shell.cannot(format_args!(
                                "--input and --output are for programs that are native code: a WebAssembly program is given its files with --read and --write"
                            )));
                        }
                        shell.component_fits(&launch, &made)?;
                        compiled_component = made.component;
                        // Nothing said of the memory (no `--mem`, and no `memory` in a policy): a component has the least that runs one,
                        // and that counts as if it had been typed (`launch_file`). What was said, less than that, is refused below.
                        // The least `--mem` for this file (`component_least`); the file itself is the shell's and not in it.
                        let least = component_least(file.bytes);
                        let total = pool() * 4096;
                        if launch.mem.is_none() {
                            // Said nothing: 2 MiB over what the line gives (`component_least` before its floor), and not less than 8 MiB (hexyl keeps its 8 MiB; jaq, 6.5 MiB, gets 12 MiB, with 2
                            // over the 10 that `component_least` gives and 3 over the 9 it needed when measured), but not more than the shell has left
                            // after the file and the runner's own file and start (`RUNNER_START`; programs already running are not counted, so with some
                            // running the default may be refused as "no room" where a smaller typed `--mem` would fit), and never less than the least.
                            let wanted = (COMPONENT_LEAST.max(COMPONENT_FIXED + file.bytes / 10 * 9 + (2 << 20))).div_ceil(1 << 20) << 20;
                            let room = (total.saturating_sub(file.bytes + RUNNER_START) >> 20) << 20;
                            pages = wanted.min(room).max(least) / 4096;
                        }
                        if pages < least / 4096 {
                            // A policy file has its own words for the memory: `--mem` is refused beside `--policy`.
                            let how = if shell.showing.is_some() {
                                alloc::format!("put memory = \"{}MiB\" or more under [limits] in the policy", least >> 20)
                            } else {
                                alloc::format!("give it --mem {}M or more", least >> 20)
                            };
                            return Err(shell.cannot(format_args!(
                                "a compiled WebAssembly program needs more memory than this run has ({} KiB): {how} (the runner, its stacks and its heap do not fit in less; a larger program needs more)",
                                pages * 4
                            )));
                        }
                        // A guard: the read of the file refuses first, at the same number (`storage::PROGRAM_MOST`).
                        if file.bytes > COMPONENT_MOST {
                            return Err(shell.cannot(format_args!(
                                "this compiled WebAssembly program is {} bytes; the runner takes at most {COMPONENT_MOST} ({} MiB)",
                                file.bytes,
                                COMPONENT_MOST >> 20
                            )));
                        }
                        // The shell holds the file, and the runner runs it where it lies (no second copy): the file, the runner's own file and start
                        // (`RUNNER_START`) and the least `--mem` are all read out of what the shell has in all (`pool`). A program that
                        // cannot be held even when nothing else runs is not waited for.
                        let holds = file.bytes + RUNNER_START + least;
                        if holds > total {
                            return Err(shell.cannot(format_args!(
                                "this computer has too little memory to run this WebAssembly program: its {} bytes are held by the shell, with {} KiB more for the runner's own file and its start and at least {} KiB of --mem for the program, \
                                 at least {} KiB in all, and the shell has {} MiB (a computer with 512 MiB of memory free when it starts gives the shell 64 MiB or more)",
                                file.bytes,
                                RUNNER_START >> 10,
                                least >> 10,
                                holds >> 10,
                                total >> 20
                            )));
                        }
                        runner = Some(shell.read_runner()?);
                        if let Some(showing) = &mut shell.showing {
                            showing.runner = true;
                        }
                    }
                    // A component (WASI 0.3) or a core module (WASI 0.1): both are translated, kept and started by the runner, told by their bytes.
                    nacre_start::wasm::File::Plain { component } => {
                        if from_pearl {
                            return Err(Refusal::Said("not yet: a WebAssembly program is not started from a Pearl stick: copy it to the pool"));
                        }
                        // Every refusal that needs no work, and the runner, before anything is translated or kept.
                        plain_run = true;
                        plain = Some(shell.plain_first(&launch, image, file.memory, &mut pages, component)?);
                        runner = Some(shell.read_wasm_tool(RUNNER, true)?);
                        // A policy pins what is really started: the `.wasm` by its own hash (above), and the runner and translator of this Nacre by the
                        // one value of both (`wasm_run::pin`). The runner was just read and is the image's (`read_wasm_tool`); the translator is the
                        // image's hash, and is read again when it is started. Nothing is translated before the policy's question (`wanted`).
                        if let Some(showing) = &mut shell.showing {
                            showing.runner = true;
                            showing.pin = wasm_run::pin();
                            showing.tools = wasm_run::tool_paths();
                        }
                    }
                    nacre_start::wasm::File::Native | nacre_start::wasm::File::Other => {
                        // Those of the owner's list first: they may need the system's.
                        let from = elsewhere.as_ref().map(|(called, _)| called.as_str());
                        shell.read_listed(&launch, from, image, pages, &mut libraries)?;
                        shell.read_shipped(&launch, image, &mut libraries)?;
                    }
                }
            }
            shell.read_io(&launch, in_pool.as_deref(), &files, &mut input, &mut output)?;
            shell.unstopped()
        };
        // A program that is in the kernel, with no file to read, needs no
        // watch.
        let read = match is_file || launch.reads[0].is_some() {
            true => self.attended(reading),
            false => Ok(()),
        };
        let mut held = files.iter().map(|(name, memory)| (name.as_str(), *memory)).collect::<alloc::vec::Vec<_>>();
        if let Some(file) = &input {
            held.push((INPUT_NAME, file.memory));
        }
        let made = output.as_ref().map(|o| o.memory);
        if read.is_err() {
            self.next_io = (None, None);
        }
        let started = read.and_then(|()| {
            if launch.window && runner.is_some() {
                return Err(Refusal::Said("--window: a WebAssembly program has no windows"));
            }
            // Said before the program can write: what it opens a volume's
            // file as.
            let handed = folders.iter().flat_map(|f: &Folders| f.paths.iter().map(|(path, write)| (path.as_str(), *write)));
            let of_stick = on_stick.iter().flat_map(|s: &OnStick| s.paths.iter().map(|path| (path.as_str(), false)));
            for (opened, write) in held.iter().map(|(name, _)| (*name, false)).chain(handed).chain(of_stick) {
                // With a policy it is in what is shown.
                if opened.starts_with("/vol/") && self.showing.is_none() {
                    let option = if write { "--write" } else { "--read" };
                    writeln!(self, "{option}: it opens that as {opened}").map_err(|_| Refusal::Print)?;
                }
            }
            if let Some((image, index)) = embedded {
                let start = Start { name: Name::new(launch.program), image, index, pages, arguments: Some(&arguments), place, said: None, files: &held, libraries: &[], library_paths: &[], needing: None, folders: folders.as_ref(), on_stick: on_stick.as_ref(), asked, component: false, output: None, console: !launch.window, window: launch.window };
                self.kept_back = false;
                return self.take_on(&start).map_err(|error| match error {
                    RunError::NoRoom if self.kept_back => Refusal::Said(NOT_ASKED),
                    other => run_said(other),
                });
            }
            let Some(file) = &program else {
                return Err(Refusal::Said("no such program"));
            };
            // SAFETY: `read_program` left `bytes` bytes mapped there after the
            // length, which nothing writes until the capability is deleted below.
            let image = unsafe { core::slice::from_raw_parts((IMAGE.here() + storage::HEADER) as *const u8, file.bytes) };
            let said = elsewhere.map(|(called, path): (alloc::string::String, &str)| {
                let name = path.rsplit('/').next().unwrap_or("?");
                alloc::format!("started {name} from {called}")
            });
            // A plain component: the person's yes first (the policy's question), then the kept translation or a new one, and what was
            // checked is what the runner is given.
            if let (Some(plain), Some(runner)) = (&plain, &runner) {
                let by_policy = self.showing.is_some();
                let mut remembered = false;
                if let Some(showing) = self.showing.take() {
                    remembered = showing.remembered.is_some();
                    self.wanted(showing, &[], pages)?;
                }
                // Watched as a command is: Ctrl-C stops the translation (the watch of the reading ended with it).
                let (translated, length, _fresh) = self.attended(|shell| shell.translation_of(plain, place))?;
                // The runner runs it where it lies: nobody may be able to write it from here on (`seal_component`); this shell gives up its own right, and
                // the translator has ended.
                let translated = self.seal_component(translated, OUTPUT_AT, length, plain.component, None)?;
                self.from_remembered = remembered;
                // SAFETY: as for the program's file, at `RUNNER`.
                let image = unsafe { core::slice::from_raw_parts((RUNNER.here() + storage::HEADER) as *const u8, runner.bytes) };
                let mut with = alloc::vec![(COMPONENT, translated)];
                with.extend_from_slice(&held);
                self.policy_done = Some(by_policy);
                let done = self.launch_file(&launch, image, &with, &[], &arguments, pages, place, said.as_deref(), folders.as_ref(), on_stick.as_ref(), true, None);
                self.policy_done = None;
                let _ = delete(translated);
                return done;
            }
            // A compiled component is a file handed to the runner, the first of the files: the runner is what starts, with the arguments
            // as typed (the first is the component's path), the folders, the console and the budget of this run, and nothing else.
            if let Some(runner) = &runner {
                // SAFETY: as for the program's file, at `RUNNER`.
                let image = unsafe { core::slice::from_raw_parts((RUNNER.here() + storage::HEADER) as *const u8, runner.bytes) };
                // The runner runs the file where it lies (`deserialize_raw`): from here on nobody can write it, this shell included. What is
                // looked at again afterwards, through a mapping that cannot be written, is the file that was allowed (the digest, if one was taken).
                let digest = self.showing.as_ref().and_then(|showing| showing.program_hash);
                sealed.set(true);
                let read = self.seal_component(file.memory, IMAGE, file.bytes, compiled_component, digest)?;
                sealed_read.set(Some(read));
                let mut with = alloc::vec![(COMPONENT, read)];
                with.extend_from_slice(&held);
                return self.launch_file(&launch, image, &with, &[], &arguments, pages, place, said.as_deref(), folders.as_ref(), on_stick.as_ref(), true, None);
            }
            self.launch_file(&launch, image, &held, &libraries, &arguments, pages, place, said.as_deref(), folders.as_ref(), on_stick.as_ref(), false, made)
        });
        // The program, if there is one, has its own copy of its file and of
        // the libraries, and holds what was handed to it. What was read goes
        // back whether or not it was started: a library left mapped would
        // leave no room for the next one.
        if let Some(file) = program {
            // A sealed program's object has no capability of the shell's that writes it: its read only one is deleted instead.
            if !sealed.get() {
                let _ = delete(file.memory);
            } else if let Some(read) = sealed_read.take() {
                let _ = delete(read);
            }
        }
        if let Some(file) = input {
            let _ = delete(file.memory);
        }
        if let Some(output) = output {
            // Kept for the end of the program, if it started; the file is made then.
            if started.is_ok() {
                self.outputs[place] = Some(output);
            } else {
                let _ = delete(output.memory);
            }
        }
        if let Some(file) = runner {
            let _ = delete(file.memory);
            // The runner of a .wasm is the image's own, not /bin/wasm-run: what is said of that one is not changed by it.
            if started.is_ok() && !plain_run {
                self.runner = self.runner_read;
            }
        }
        self.runner_read = None;
        for (_, library) in libraries {
            let _ = delete(library.memory);
        }
        for (_, memory) in files {
            let _ = delete(memory);
        }
        if let Some(stick) = on_stick {
            let _ = delete(stick.capability);
            if started.is_err() {
                self.stale_on_stick.push(stick.number);
                self.ungrant();
            }
        }
        if let Some(folders) = folders {
            // The program has its own capability. One that was not started
            // leaves no grant.
            let _ = delete(folders.capability);
            if started.is_err() {
                // The number is of the service that made the grant: a stick's is not the pool's, which may have a live grant of it.
                if folders.pearl {
                    self.stale_on_pearl.push(folders.number);
                } else {
                    self.stale.push(folders.number);
                }
                self.ungrant();
            }
        }
        started
    }

    fn policy(&mut self, asked: Asked<'_>) -> Result<u32, Refusal> {
        self.run_policy(asked)
    }

    fn remembered(&mut self, command: console::shell::RememberedCommand<'_>) -> Result<(), Refusal> {
        self.attended(|shell| shell.remembered_watched(command))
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
        // A program with a window runs beside the shell: it was lent no
        // console and there is nothing to wait for.
        if job.window.is_some() {
            return Ok(());
        }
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
        self.take_back(interrupted);
        if interrupted {
            self.taken_back += 1;
            for job in self.jobs.iter_mut().flatten().filter(|job| job.number == number) {
                job.away = true;
            }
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
        let _ = self.out.flush();
        // It ends, however it would not, and everything it took comes back.
        destroy(job.budget).map_err(|_| EndError::Failed)?;
        self.reap();
        Ok(())
    }

    fn has_files(&self) -> bool {
        self.files
    }

    fn file(&mut self, command: FileCommand<'_>) -> Result<(), Refusal> {
        // A program that ended has its output written before a command looks at the files.
        self.reap();
        self.attended(|shell| shell.file_watched(command))
    }

    fn changes(&mut self, run: Option<u32>) -> Result<(), Refusal> {
        self.files_there()?;
        self.changes_of(run)
    }

    fn undo(&mut self, run: Option<u32>) -> Result<(), Refusal> {
        self.files_there()?;
        self.undo_of(run)
    }

    fn access(&mut self) -> Result<(), Refusal> {
        // One that ended by itself is not running.
        self.reap();
        let mut any = false;
        for n in 0..self.handed.len() {
            let number = self.handed[n].0;
            let Some(job) = self.jobs.iter().flatten().find(|job| job.number == number).copied() else { continue };
            let handed = core::mem::replace(&mut self.handed[n].1, Handed { input: None, output: None, paths: Default::default(), libraries: Default::default(), remembered: false });
            let said = (|| {
                writeln!(self, "{number} {}", job.name.text())?;
                if handed.remembered {
                    writeln!(self, "  from a remembered policy (policy list)")?;
                }
                if let Some(window) = job.window {
                    let how = if window.text { ", as its console" } else { "" };
                    writeln!(self, "  window  one{how}; it sees keys only while its window has the focus")?;
                }
                if let Some(path) = &handed.input {
                    write!(self, "  input (read)  ")?;
                    print_bytes(self, path.as_bytes(), false)?;
                    writeln!(self)?;
                }
                if let Some(path) = &handed.output {
                    write!(self, "  output (written when it ends with code 0)  ")?;
                    print_bytes(self, path.as_bytes(), false)?;
                    writeln!(self)?;
                }
                let paths = handed.paths.iter().map(|(path, write)| (path, if *write { "read and write" } else { "read" }));
                for (path, how) in paths.chain(handed.libraries.iter().map(|path| (path, "library"))) {
                    write!(self, "  {how}  ")?;
                    print_bytes(self, path.as_bytes(), false)?;
                    writeln!(self)?;
                }
                Ok::<_, core::fmt::Error>(())
            })();
            self.handed[n].1 = handed;
            said.map_err(|_| Refusal::Print)?;
            any = true;
        }
        if !any {
            writeln!(self, "no running program was given any file").map_err(|_| Refusal::Print)?;
        }
        Ok(())
    }

    fn has_desktop(&self) -> bool {
        self.desktop
    }

    fn has_stick(&self) -> bool {
        self.stick
    }

    #[cfg(feature = "stick-save")]
    fn stick_help(&self) -> &'static str {
        if !self.stick {
            return "";
        }
        "copy <file> NAME:<FILE.TXT>  save a file to the USB stick NAME, as a new one
                     in its top folder, up to 4 MiB; nothing there is replaced
copy <file> <file> NAME:     the same with up to 16, which keep their names
                     the stick needs a mark: on another computer, make an empty
                     file NACRE.RPT in its top folder
"
    }

    fn copy(&mut self, from: At<'_>, to: Destination<'_>) -> Result<(), Refusal> {
        self.reap();
        self.attended(|shell| shell.copy_watched(from, to))
    }

    #[cfg(feature = "stick-save")]
    fn copy_all(&mut self, from: Sources<'_>, to: Destination<'_>) -> Result<(), Refusal> {
        self.reap();
        self.attended(|shell| shell.copy_all_watched(from, to))
    }

    fn choose(&mut self, volume: Option<&str>) -> Result<(), Refusal> {
        let chosen = match volume {
            Some(typed) => {
                let (sources, interrupt) = (self.sources(), self.interrupt);
                self.with_names(|shell, names| volumes::choose(sources, names, typed, interrupt, shell))?
            }
            None => None,
        };
        let said = match &chosen {
            Some(chosen) => writeln!(self, "paths with no name are on {} until the next start", chosen.called),
            None => writeln!(self, "paths with no name are on the pool"),
        };
        self.default = chosen;
        said.map_err(|_| Refusal::Print)
    }

    fn chosen(&self) -> Option<&str> {
        self.default.as_ref().map(|chosen| chosen.called.as_str())
    }

    fn alias(&mut self, command: AliasCommand<'_>) -> Result<(), Refusal> {
        let (sources, interrupt) = (self.sources(), self.interrupt);
        self.with_names(|shell, names| alias::run(command, sources, names, interrupt, shell))
    }

    fn library(&mut self, command: LibraryCommand<'_>) -> Result<(), Refusal> {
        self.attended(|shell| shell.library_watched(command))
    }

    fn translation(&mut self, command: console::shell::TranslationCommand<'_>) -> Result<(), Refusal> {
        self.attended(|shell| shell.translation_watched(command))
    }

    fn parts(&mut self) -> Result<(), Refusal> {
        let sources = self.sources();
        parts::run(sources, self)
    }

    fn volumes(&mut self) -> Result<(), Refusal> {
        let sources = self.sources();
        let interrupt = self.interrupt;
        let default = self.default.take();
        let done = self.with_names(|shell, names| volumes::run(sources, names, default.as_ref(), interrupt, shell));
        self.default = default;
        done
    }

    fn eject(&mut self, name: &str) -> Result<(), Refusal> {
        let sources = self.sources();
        let interrupt = self.interrupt;
        self.with_names(|shell, names| volumes::eject(sources, names, name, interrupt, shell))
    }

    fn has_clock(&self) -> bool {
        self.argument & WITH_CLOCK != 0
    }

    fn has_network_time(&self) -> bool {
        nettime::there()
    }

    fn date(&mut self, command: DateCommand<'_>) -> Result<(), Refusal> {
        if self.argument & WITH_CLOCK == 0 {
            return Err(Refusal::Said("there is no clock to set"));
        }
        self.keep_last();
        match command {
            DateCommand::Auto | DateCommand::Network(_) | DateCommand::Server(_) if !nettime::there() => {
                return Err(Refusal::Said("this system has no network time: it has no network, or no program to ask it with"));
            }
            DateCommand::Auto if !nettime::snapshot().is_some_and(|s| s.given && s.on && s.names.iter().all(|n| !n.is_empty())) => {
                return Err(Refusal::Said("nobody is asked: network time is off or no time servers are named (date network on, date server A B)"));
            }
            DateCommand::Auto => {
                nettime::auto();
                return writeln!(self, "the network's time is asked for now, and replaces one that was typed; date says how it went").map_err(|_| Refusal::Print);
            }
            DateCommand::Network(None) => {
                let on = self.net_time.on;
                return writeln!(self, "the network is{} asked for the time (date network {})", if on { "" } else { " not" }, if on { "off" } else { "on" })
                    .map_err(|_| Refusal::Print);
            }
            DateCommand::Network(Some(on)) => {
                self.net_time.on = on;
                self.give_network_time();
                writeln!(self, "network time is {}", if on { "on: the two operators are asked now" } else { "off" }).map_err(|_| Refusal::Print)?;
                return self.save_network_time();
            }
            DateCommand::Server(None) => {
                let names = self.net_time.names();
                let (a, b) = (&names[0], &names[1]);
                let said = if a.is_empty() {
                    writeln!(self, "no time servers are named; date server A B")
                } else if self.net_time.servers.is_some() {
                    writeln!(self, "time servers: {a}, {b} (named by you; date server default)")
                } else {
                    writeln!(self, "time servers: {a}, {b} (the system's; date server A B names others)")
                };
                return said.map_err(|_| Refusal::Print);
            }
            DateCommand::Server(Some(names)) => {
                self.net_time.servers = names.map(|names| names.map(alloc::string::String::from));
                self.give_network_time();
                let named = self.net_time.names();
                let said = if named[0].is_empty() {
                    writeln!(self, "no time servers are named; date server A B")
                } else {
                    writeln!(self, "time servers: {}, {}{}", named[0], named[1], if self.net_time.on { "" } else { " (network time is off: date network on)" })
                };
                said.map_err(|_| Refusal::Print)?;
                return self.save_network_time();
            }
            DateCommand::Set(typed) if nettime::there() => return self.set_with_network(typed),
            _ => {}
        }
        let https = self.argument & WITH_TLS != 0;
        let mut time = self.time;
        let shown = matches!(command, DateCommand::Show);
        let save = date::run(command, &mut time, CLOCK, https, self);
        self.time = time;
        let save = save?;
        if shown && let Some(snapshot) = nettime::snapshot() {
            nettime::describe(&snapshot, self.time.settings.zone, self).map_err(|_| Refusal::Print)?;
        }
        if save {
            self.save_time()?;
        }
        Ok(())
    }

    fn has_network(&self) -> bool {
        self.network
    }

    fn net(&mut self, command: NetCommand<'_>) -> Result<(), Refusal> {
        self.attended(|shell| shell.net_watched(command))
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
        self.say_memory()?;
        let (sealed, refused) = (self.sealed, self.write_refused);
        writeln!(self, "compiled programs sealed: {sealed}, writes refused: {refused}")?;
        // What is left of this program's own table of capabilities: what each helper the shell starts must give back (`translate`, `wasm_run.rs`).
        writeln!(self, "capability places free: {}", free_places())?;
        if let Some((bytes, hash, nanoseconds)) = self.runner {
            writeln!(
                self,
                "wasm runner: {RUNNER_PATH}, {bytes} bytes, SHA-256 {}, hashed in {} ms",
                nacre_linker::list::hex(&hash),
                nanoseconds / 1_000_000
            )?;
        }
        match self.console.stats() {
            Ok([bytes_in, bytes_out, dropped, resets]) => {
                writeln!(self, "console: {bytes_in} bytes in, {bytes_out} out")?;
                writeln!(self, "console: {dropped} dropped, {resets} resets")?;
            }
            Err(_) => writeln!(self, "console: no counters")?,
        }
        // How the text of this and every program arrived.
        let _ = self.out.flush();
        if let Ok([messages, bytes, wakes]) = self.console.text() {
            writeln!(self, "console: {bytes} bytes of text in {messages} messages, {wakes} wake-ups")?;
        }
        if let Ok([batches, bytes, taken, refused]) = self.console.streams() {
            writeln!(self, "console: {bytes} bytes in {batches} batches from rings: {taken} taken on, {refused} refused")?;
        }
        // Only where there is a screen and it has been drawn on.
        if let Ok([last, longest, count, key]) = self.console.pictures()
            && count != 0
        {
            writeln!(self, "console: screen drawn {count} times, last {last} us, longest {longest} us")?;
            if key != 0 {
                writeln!(self, "console: the space's last key was on the screen after {key} us")?;
            }
        }
        // What one start of a machine says of how fast its screen is written.
        if let Ok(([width, height, stride, bytes], [blank, copy, picture, space])) = self.console.screen()
            && bytes != 0
        {
            if let Some([us, drawn, blended]) = space::drawn() {
                writeln!(self, "console: the space drawn in {us} us, {drawn} pixels, {blended} blended; copied whole in {space} us")?;
            }
            if let Ok([us, copied]) = self.console.space_frame()
                && copied != 0
            {
                writeln!(self, "console: the space's last frame copied in {us} us, {copied} pixels")?;
            }
            if let Some([draws, reads]) = space::stacks_free() {
                writeln!(self, "console: the space's stacks: {draws} bytes of the drawing one never used, {reads} of the reading one")?;
            }
            if picture != 0 {
                writeln!(self, "console: screen program's picture copied whole in {picture} us")?;
            }
            // Bytes in `copy` microseconds, as MiB a second.
            let rate = bytes.saturating_mul(1_000_000) / copy.max(1) / (1 << 20);
            writeln!(
                self,
                "console: screen {width}x{height} (stride {stride}, {bytes} bytes): blank {blank} us, copy {copy} us, {rate} MiB/s"
            )?;
            // A window of two side by side above the pane, laid half-transparent on another (docs/design-ui.md 3.2).
            let (wide, high) = (width as usize / 2, height as usize * 2 / 3);
            if self.desktop && let Some(us) = blend_time(wide, high) {
                writeln!(self, "console: blending {wide}x{high} pixels with transparency, memory to memory: {us} us")?;
            }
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
    for (with, slot) in [(WITH_FILES, FILES), (WITH_OFF, OFF_ASK), (WITH_OFF, OFF_ANSWER), (WITH_NETWORK, NETWORK), (WITH_STICK, STICK), #[cfg(feature = "stick-save")] (WITH_STICK, user::stick::wiring::SHELL_SAVE), (WITH_ENTROPY, ENTROPY), (WITH_CLOCK, CLOCK), (user::link::shell::WITH_DESK, user::link::shell::DESK), (user::link::shell::WITH_TERM, user::link::shell::TERM)] {
        if argument & with != 0 {
            user::slots::reserve(slot);
        }
    }
    // With a desktop a file call that is never answered must not keep the
    // prompt away (docs/design-ui.md 1.3).
    if argument & user::link::shell::WITH_DESK != 0 {
        user::files::set_patience(FILE_PATIENCE_NS, FILE_PROBE_NS);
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
    if argument & user::link::shell::WITH_DESK != 0 && desktop::start().is_err() {
        println!("shell: no program gets a window");
    }
    if argument & user::link::shell::WITH_DESK != 0 && space::start().is_err() {
        println!("shell: no space is shown");
    }
    if waiting::start().is_err() {
        println!("shell: a long wait for a stick will not be said");
    }
    Ok(Jobs {
        names: alias::Held::default(),
        default: None,
        console,
        out: stream::Out::new(console),
        boot,
        interrupt,
        watched: false,
        jobs: [None; RUNNING],
        handed: alloc::vec::Vec::new(),
        stale: alloc::vec::Vec::new(),
        stale_on_stick: alloc::vec::Vec::new(),
        stale_on_pearl: alloc::vec::Vec::new(),
        runs: Default::default(),
        running_most: match argument {
            a if a & WITH_USB == 0 => RUNNING,
            a if a & user::link::shell::WITH_DESK != 0 => RUNNING_DESK_USB,
            _ => RUNNING_WITH_USB,
        },
        number: 0,
        faults,
        lent: None,
        new_window: None,
        term_asked: false,
        started: 0,
        ended: 0,
        failed: 0,
        sealed: 0,
        write_refused: 0,
        kept_back: false,
        taken_back: 0,
        argument,
        files: argument & WITH_FILES != 0,
        desktop: argument & user::link::shell::WITH_DESK != 0,
        off: State::On,
        network: argument & WITH_NETWORK != 0,
        stick: argument & WITH_STICK != 0,
        log: None,
        runner: None,
        runner_read: None,
        outputs: (0..RUNNING).map(|_| None).collect(),
        next_io: (None, None),
        showing: None,
        policy_seen: None,
        policy_done: None,
        from_remembered: false,
        library_pending: None,
        time: date::State::default(),
        net_time: NetTime::default(),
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
    POOL.store(argument >> user::link::shell::POOL_SHIFT, Relaxed);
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
        .and_then(|()| jobs.start_time(argument as u64))
        .and_then(|()| shell.start(&mut jobs));
    loop {
        if said.is_err() {
            println!("shell: WRONG, lost the console");
            return;
        }
        space::prompt(shell.is_at_prompt());
        let read = console.read();
        let chosen = space::prompted(match &read {
            Ok(Input::Data(data)) => Some(data.as_bytes()),
            _ => None,
        });
        said = match read {
            Ok(Input::Data(data)) => {
                // A command may ask the file service, whatever the one
                // before it heard (`user::files::set_patience`).
                user::files::new_command();
                jobs.keep_last();
                match chosen {
                    Some(deed) => jobs.say_chosen(deed).and_then(|()| match deed {
                        Deed::Undo(run) => shell.carry_out(Command::Undo(Some(run)), &mut jobs),
                    }),
                    None => shell.input(data.as_bytes(), &mut jobs),
                }
            }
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
    &[STACK, STATUSES, IMAGE, RUNNER, TOOL, INPUT_AT, OUTPUT_AT, NOTED, BLENDED],
    &[LIBRARY_1, LIBRARY_2, LIBRARY_3, LIBRARY_4],
    waiting::SPOTS,
    desktop::SPOTS,
    space::SPOTS,
    user::gui::SPOTS,
    user::boot::SPOTS,
    user::files::SPOTS,
    user::net::SPOTS,
    network::SPOTS,
    nettime::SPOTS,
    user::spawn::SPOTS,
    user::stick::SPOTS,
    user::stream::SPOTS,
    user::start::SPOTS,
]));
