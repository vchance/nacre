//! Portable kernel code: no assembly, no `unsafe`, no CPU-specific conditions.
#![forbid(unsafe_code)]

use core::fmt::Write;
use core::sync::atomic::Ordering::{Acquire, Release};
use core::sync::atomic::{AtomicBool, AtomicUsize};

use crate::arch;
use nacre_core::cap::{ObjectId, Rights, rights};

use crate::frames;
use crate::machine::Object;
use crate::mm::PAGE;
use crate::process::{self, Scheduler};

/// Programs from the `user` crate, built by `build.rs` for this architecture.
mod programs {
    pub const PRODUCER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/producer"));
    pub const CONSUMER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/consumer"));
    pub const SPINNER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/spinner"));
    pub const INTRUDER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/intruder"));
    pub const HEAP: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/heap"));
    pub const FUZZER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/fuzzer"));
    pub const CLOCK: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/clock"));
    pub const ECHO: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/echo"));
    pub const CLIENT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/client"));
    pub const THREADS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/threads"));
    pub const SERIAL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/serial"));
}

/// How many clients of `echo` are started, which `echo` waits for: three
/// `client`s and the `threads` program, whose threads all call it.
const CLIENTS: usize = 4;

/// Pages each program may have the kernel use for it: 4 MiB.
const BUDGET: usize = 1024;

static SCHEDULER: Scheduler = Scheduler::new();
/// Set once the scheduler holds the programs, so the other cores may start.
static STARTED: AtomicBool = AtomicBool::new(false);
/// Cores other than core 0 that have run out of work.
static FINISHED: AtomicUsize = AtomicUsize::new(0);

/// Entered once, on core 0, after the architecture code has set up a stack.
pub fn kmain() -> ! {
    // A failed console write has nowhere to be reported.
    let _ = writeln!(arch::Console, "hello from nacre ({})", arch::NAME);
    let protections = arch::protect_memory();
    let _ = writeln!(arch::Console, "page tables on: {protections}");
    let _ = writeln!(arch::Console, "meltdown: {}", arch::meltdown());
    // Once only, and only after our own page tables are in use.
    frames::add_pool();
    arch::free_memory(frames::add);
    let free = frames::free_count() * PAGE >> 20;
    let _ = writeln!(arch::Console, "{free} MiB free");
    arch::start_timer();
    let cores = arch::start_cores();
    let _ = writeln!(arch::Console, "{cores} cores running");
    // The window needs this core's number, so no sooner.
    direct_map_check();
    // Debug builds now check the lock order on every core (`sync.rs`). Every
    // core knows its number from here, and none holds a ranked lock yet.
    nacre_core::sync::set_core_id(arch::core_id);

    let before = frames::free_count();
    let kernel_before = frames::KERNEL.free_count();
    SCHEDULER.set_cores(cores);
    load_programs(&SCHEDULER);
    STARTED.store(true, Release);
    process::run_core(&SCHEDULER, 0);
    while FINISHED.load(Acquire) < cores - 1 {
        core::hint::spin_loop();
    }
    SCHEDULER.clear();
    process::report_idle(&mut arch::Console);
    assert_eq!(frames::free_count(), before, "a program's memory leaked");
    assert_eq!(
        frames::KERNEL.free_count(),
        kernel_before,
        "the kernel pool leaked"
    );
    let (pool_start, pool_end) = frames::pool();
    let _ = writeln!(
        arch::Console,
        "kernel pool: at most {} of {} frames in use",
        (pool_end - pool_start) / PAGE - frames::KERNEL.low_water().min(kernel_before),
        (pool_end - pool_start) / PAGE
    );
    let _ = writeln!(
        arch::Console,
        "all programs done, kernel still running, {free} MiB free"
    );

    #[cfg(feature = "memory-test")]
    test_memory();
    #[cfg(feature = "stack-test")]
    overflow(0);
    #[cfg(feature = "pan-test")]
    arch::test_pan();
    #[cfg(feature = "fault-test")]
    arch::test_faults();
    arch::halt()
}

/// Entered by every other core once the architecture code has set it up.
pub fn secondary(core: usize) -> ! {
    while !STARTED.load(Acquire) {
        core::hint::spin_loop();
    }
    process::run_core(&SCHEDULER, core);
    FINISHED.fetch_add(1, Release);
    arch::halt()
}

fn load_programs(scheduler: &Scheduler) {
    let channel = scheduler.create(Object::endpoint());
    let ring = scheduler.create(Object::memory(1, None).expect("out of memory"));
    let ready = scheduler.create(Object::notification());
    let space = scheduler.create(Object::notification());
    let service = scheduler.create(Object::endpoint());
    // The authority to ask for devices (docs/devices.md): one, held for now by
    // the serial test program; the root task will hold it.
    let devices = scheduler.create(Object::DeviceControl);
    // Slot order must match the constants in the programs. The consumer gets
    // only a way to receive; the producer hands it the rest.
    /// Client n's badge is this plus n; `client` checks the server saw it.
    const CLIENT_BADGE: u64 = 0xc11e_0000;
    let programs: [(&'static str, &[u8], usize, &[(ObjectId, Rights, u64)]); 14] = [
        ("spinner", programs::SPINNER, 0, &[]),
        (
            "producer",
            programs::PRODUCER,
            0,
            &[
                (channel, rights::SEND | rights::GRANT, 0),
                (ring, rights::ALL, 0),
                (ready, rights::ALL, 0),
                (space, rights::ALL, 0),
            ],
        ),
        (
            "consumer",
            programs::CONSUMER,
            0,
            &[(channel, rights::RECEIVE, 0)],
        ),
        // Hand it the address of kernel code to try to read.
        (
            "intruder",
            programs::INTRUDER,
            kmain as *const () as usize,
            &[],
        ),
        ("heap", programs::HEAP, 0, &[]),
        // Its argument seeds its random numbers.
        ("fuzzer", programs::FUZZER, 0x5eed, &[]),
        ("fuzzer", programs::FUZZER, 0xc0ffee, &[]),
        ("clock", programs::CLOCK, 0, &[]),
        // The server's argument is how many clients there are; each client's
        // is its number. Each client's capability carries a badge the kernel
        // chose, which the server sees and the client cannot change.
        (
            "echo",
            programs::ECHO,
            CLIENTS,
            &[(service, rights::RECEIVE, 0)],
        ),
        ("client", programs::CLIENT, 1, &[(service, rights::SEND, CLIENT_BADGE + 1)]),
        ("client", programs::CLIENT, 2, &[(service, rights::SEND, CLIENT_BADGE + 2)]),
        ("client", programs::CLIENT, 3, &[(service, rights::SEND, CLIENT_BADGE + 3)]),
        // Several threads of one domain, all calling the server through the
        // one capability, which is badged as client 4.
        ("threads", programs::THREADS, 0, &[(service, rights::SEND, CLIENT_BADGE + 4)]),
        // Its argument says where the first serial port is.
        ("serial", programs::SERIAL, arch::test_serial(), &[(devices, rights::CONTROL, 0)]),
    ];
    for (name, image, argument, capabilities) in programs {
        let budget = scheduler.create(Object::budget(BUDGET));
        if let Err(error) = scheduler.spawn(name, image, argument, capabilities, budget) {
            let _ = writeln!(arch::Console, "[kernel] could not start {name}: {error}");
        }
    }
}

/// The kernel's half maps no sandbox memory (`docs/no-direct-map.md`): a frame
/// from the sandbox allocator has no mapping at its linear address, a kernel
/// pool frame has, and a window slot is empty while nobody uses it.
fn direct_map_check() {
    use nacre_core::arch::Arch;
    let sandbox = frames::ALLOCATOR.allocate::<crate::machine::Hw>();
    let sandbox = sandbox.expect("no sandbox memory");
    let kernel = frames::KERNEL.allocate::<crate::machine::Hw>();
    let kernel = kernel.expect("no kernel pool");
    let mapped = |physical| arch::paging::kernel_entry(crate::machine::Hw::linear(physical));
    assert!(mapped(sandbox.address()).is_none(), "the kernel maps a sandbox frame");
    assert!(mapped(kernel.address()).is_some(), "the kernel pool is not mapped");
    let (start, end) = frames::pool();
    let _ = writeln!(
        arch::Console,
        "no direct map: sandbox frame {:#x} unmapped in the kernel half; kernel pool {} MiB at {start:#x}",
        sandbox.address(),
        (end - start) >> 20,
    );
    frames::ALLOCATOR.free(sandbox);
    frames::KERNEL.free(kernel);
}

/// Takes every frame, which writes to all free memory, then gives one back and
/// expects to get it again.
#[cfg(feature = "memory-test")]
fn test_memory() {
    let total = frames::free_count();
    let mut taken = 0;
    let mut last = None;
    while let Some(frame) = frames::allocate() {
        taken += 1;
        last = Some(frame);
    }
    assert_eq!(taken, total);
    let last = last.expect("no free memory");
    let address = last.address();
    frames::free(last);
    assert_eq!(frames::allocate().map(|f| f.address()), Some(address));
    let _ = writeln!(arch::Console, "memory test passed: {taken} frames");
}

/// Recurses until the stack runs into its guard page.
#[cfg(feature = "stack-test")]
#[allow(unconditional_recursion)]
fn overflow(depth: u64) -> u64 {
    let frame = core::hint::black_box([depth; 64]);
    overflow(depth + 1) + frame[0]
}
