//! Portable kernel code: no assembly, no `unsafe`, no CPU-specific conditions.
#![forbid(unsafe_code)]

use core::fmt::Write;
use core::sync::atomic::Ordering::{Acquire, Release};
use core::sync::atomic::{AtomicBool, AtomicUsize};

use crate::arch;
use nacre_core::cap::{ObjectId, Rights, rights};
use nacre_core::object::Handle;
use nacre_core::metrics::{LOCK_KINDS, LockTotals, Metrics, lock_kind_name};
use nacre_core::sync::HeldStack;

use crate::frames;
use crate::irq;
use crate::machine::Object;
use crate::mm::PAGE;
use crate::percore;
use crate::process::{self, Scheduler};
use crate::window;

/// Programs from the `user` crate, built by `build.rs` for this architecture.
/// The kernel starts only `ROOT`, which gets the others as memory objects, by
/// name, and starts them.
#[cfg(all(feature = "nvme-zero", any(feature = "nvme-write", feature = "full-nvme-write", feature = "block", feature = "nvme-report")))]
compile_error!("the NVMe zeroing stick is a kernel of its own: not with nvme-write, block or nvme-report");

#[cfg(all(feature = "restart-test", any(not(target_arch = "x86_64"), feature = "shell", feature = "scale", feature = "storage-bench", feature = "nvme-report", feature = "nvme-zero", feature = "net", feature = "net-service")))]
compile_error!("restart-test is the x86-64 block kernel with the options image: not with shell, scale, storage-bench, nvme-report, nvme-zero or net");
// A kernel that can write a real drive never carries the kills: `restart-test`
// meets `nvme-write` only as `nvme-restart-test`, whose build refuses a window
// that is not the test drive's.
#[cfg(all(feature = "restart-test", any(feature = "nvme-write", feature = "full-nvme-write"), not(feature = "nvme-restart-test")))]
compile_error!("restart-test is not for a kernel that writes an NVMe drive: only as nvme-restart-test, on the test drive");
#[cfg(all(feature = "net-restart-test", any(not(target_arch = "x86_64"), feature = "shell", feature = "scale", feature = "block", feature = "restart-test", feature = "net-tcp")))]
compile_error!("net-restart-test is the x86-64 net-dhcp kernel with the options image: not with shell, scale, block, restart-test or net-tcp");
#[cfg(all(feature = "usb", any(not(target_arch = "x86_64"), feature = "shell", feature = "scale", feature = "block", feature = "net", feature = "net-service", feature = "nvme-report", feature = "nvme-zero")))]
compile_error!("usb is an x86-64 kernel of its own: not with shell, scale, block, net, nvme-report or nvme-zero");
#[cfg(all(feature = "full", any(not(target_arch = "x86_64"), feature = "usb", feature = "usb-write", feature = "nvme-write", feature = "nvme-zero", feature = "restart-test", feature = "net-restart-test", feature = "usb-restart-test", feature = "igb", feature = "block", feature = "scale", feature = "nvme-report", feature = "net", feature = "net-service")))]
compile_error!("full is the x86-64 kernel that is used: not with usb, usb-write, nvme-write, nvme-zero, nvme-report, a restart test, block, scale or net; it carries igb already");
#[cfg(all(feature = "full-desk", any(feature = "full-nvme-write", feature = "full-save", feature = "full-pearl", feature = "full-crash", feature = "full-tls-test")))]
compile_error!("full-desk is a kernel of its own: no writer of a drive or a stick, no network and no USB");
// `full-save` can write a stick: no other writer, no test's trust or fault but
// the one test build of its own.
#[cfg(all(feature = "full-save", any(feature = "full-nvme-write", feature = "full-crash", feature = "full-tls-test", feature = "usb-save", feature = "usb-write-test", feature = "usb-report-test", feature = "fault-test", feature = "stack-test", feature = "memory-test", feature = "pan-test", feature = "ap-panic-test", feature = "ap-stack-test")))]
compile_error!("full-save saves files to a stick: not with a build that writes a drive, another that writes a stick, or a test kernel");
// The everyday kernel holds the two writers, and nothing that a test needs.
#[cfg(all(feature = "full-everyday", any(feature = "full-nvme-crash", feature = "full-nvme-mute-test", feature = "full-pearl-crash", feature = "full-desk", feature = "slots-report", feature = "log-wrap-test", feature = "fixed-layout", feature = "qemu-port-bars-test")))]
compile_error!("full-everyday writes a drive and Pearl sticks: never with a test kernel's feature");
// `full-pearl` can write inside a Pearl pool: no other writer (but in `full-everyday`, where both are meant), no test's trust or fault.
#[cfg(all(feature = "full-pearl", any(feature = "full-save", all(feature = "full-nvme-write", not(feature = "full-everyday")), feature = "full-crash", feature = "full-tls-test", feature = "usb-save", feature = "usb-write", feature = "usb-write-test", feature = "usb-report-test", feature = "fault-test", feature = "stack-test", feature = "memory-test", feature = "pan-test", feature = "ap-panic-test", feature = "ap-stack-test")))]
compile_error!("full-pearl writes inside a Pearl pool: not with a build that writes a drive or saves to a stick, or a test kernel");
#[cfg(all(feature = "usb-report", any(feature = "usb-write", feature = "usb-restart-test")))]
compile_error!("usb-report only reads: not with usb-write, nor with usb-restart-test");
#[cfg(all(feature = "usb-write", any(not(target_arch = "x86_64"), feature = "shell", feature = "scale", feature = "block", feature = "nvme-report", feature = "nvme-zero", feature = "net", feature = "net-service")))]
compile_error!("usb-write is x86-64 only, with usb or alone: not with shell, scale, block, nvme-report, nvme-zero or net");
#[cfg(all(feature = "usb-write-test", feature = "usb-report-test"))]
compile_error!("usb-write-test and usb-report-test are two test kernels: build one");
#[cfg(all(feature = "usb-save", any(feature = "usb-write-test", feature = "usb-report-test")))]
compile_error!("usb-save is not a test kernel: no test's writer is in it");
#[cfg(all(feature = "usb-save", any(feature = "fault-test", feature = "stack-test", feature = "memory-test", feature = "pan-test", feature = "ap-panic-test", feature = "ap-stack-test")))]
compile_error!("usb-save writes to a stick: never a kernel that faults on purpose");

// `nvme-save` reads a real drive and writes a real stick: no shell, no test
// hook, no program that can write a drive, and nothing that faults on purpose.
// What `usb-save` and `usb` refuse, it refuses through them.
#[cfg(all(feature = "nvme-save", any(feature = "nvme-write", feature = "full-nvme-write", feature = "nvme-zero", feature = "full", feature = "full-crash", feature = "nvme-report", feature = "nvme-restart-test", feature = "restart-test", feature = "usb-restart-test", feature = "usb-write-test", feature = "usb-report-test", feature = "storage-bench", feature = "bench", feature = "hw-report", feature = "shell")))]
compile_error!("nvme-save is the read-only NVMe report to a stick: no shell, no test kernel, no writing NVMe driver, no other report");

#[cfg(all(feature = "rt-report", any(feature = "nvme-save", feature = "nvme-write", feature = "full-nvme-write", feature = "nvme-zero", feature = "full", feature = "nvme-report", feature = "restart-test", feature = "usb-restart-test", feature = "usb-write-test", feature = "usb-report-test", feature = "storage-bench", feature = "bench", feature = "hw-report", feature = "shell")))]
compile_error!("rt-report is the real-time measurement saved to a stick: no disk driver, no shell, no test kernel, no other report");

#[cfg(all(feature = "usb-write", feature = "usb-restart-test"))]
compile_error!("the USB restart test kills and hangs its programs: never in the write build");
#[cfg(all(feature = "full-crash", any(feature = "nvme-write", feature = "full-nvme-write", feature = "nvme-zero")))]
compile_error!("full-crash is a test kernel: never with nvme-write or nvme-zero");
#[cfg(all(feature = "full-tls-test", any(feature = "nvme-write", feature = "full-nvme-write", feature = "nvme-zero", feature = "usb-write", feature = "usb-save")))]
compile_error!("full-tls-test trusts a test authority: never with nvme-write, nvme-zero, usb-write or usb-save (a build that writes a drive or a stick)");
#[cfg(all(feature = "igb", any(not(target_arch = "x86_64"), not(feature = "net-service"))))]
compile_error!("igb is x86-64 only, in place of vnet beside the network service: with net-service (or net-dhcp, net-tcp, net-restart-test)");
#[cfg(all(feature = "igb", any(feature = "scale", feature = "block", feature = "restart-test", feature = "nvme-report", feature = "nvme-zero")))]
compile_error!("igb is for the network kernels: not with scale, block, restart-test, nvme-report or nvme-zero");
#[cfg(all(feature = "storage-bench", any(feature = "shell", feature = "scale", feature = "nvme-report", feature = "nvme-zero", feature = "net", feature = "net-service")))]
compile_error!("the storage bench is a kernel of its own: only with block and nvme-write");

// `full-nvme-write` is `full` whose NVMe driver can write inside its build's
// window: what `nvme-write` may not be beside, it may not be either (`full`
// itself refuses the rest), and it never faults on purpose.
#[cfg(all(feature = "full-nvme-write", any(feature = "nvme-write", feature = "nvme-zero", feature = "nvme-report", feature = "restart-test", feature = "full-crash", feature = "scale", feature = "block")))]
compile_error!("full-nvme-write is not combined with nvme-write, nvme-zero, nvme-report, a restart test, a crash kernel, scale or block");
#[cfg(all(feature = "full-nvme-write", any(feature = "fault-test", feature = "stack-test", feature = "memory-test", feature = "pan-test", feature = "ap-panic-test", feature = "ap-stack-test", feature = "bench")))]
compile_error!("full-nvme-write writes a drive: never a kernel that faults on purpose");

mod programs {
    macro_rules! program {
        ($name:literal) => {
            &*include_bytes!(concat!(env!("OUT_DIR"), "/", $name))
        };
    }
    pub const ROOT: &[u8] = program!("root");
    /// The driver under the network service: `igb` in a kernel built for it
    /// (docs/design-laptop-network.md), else `vnet`.
    #[cfg(all(any(feature = "net-service", feature = "full"), not(feature = "igb"), not(feature = "full-desk")))]
    const DRIVER: (&str, &[u8]) = ("vnet", program!("vnet"));
    #[cfg(all(any(feature = "net-service", feature = "full"), feature = "igb"))]
    const DRIVER: (&str, &[u8]) = ("igb", program!("igb"));
    /// The one program of a kernel built to measure (docs/locking.md): the
    /// root task runs it alone.
    #[cfg(all(feature = "scale", not(feature = "bench")))]
    pub const IMAGES: [(&str, &[u8]); 1] = [("scale", program!("scale"))];
    /// The second entry is no program: it tells the root task to have `scale`
    /// measure.
    #[cfg(feature = "bench")]
    pub const IMAGES: [(&str, &[u8]); 2] = [("scale", program!("scale")), ("bench", b"1")];
    /// The virtio-blk and NVMe drivers and the storage manager (docs/storage.md). The
    /// test kernel's seventeen images stay as they are.
    #[cfg(all(feature = "block", not(feature = "storage-bench"), not(any(feature = "shell", feature = "scale", feature = "nvme-report", feature = "nvme-zero", feature = "net", feature = "net-service"))))]
    pub const IMAGES: [(&str, &[u8]); 6] = [
        ("block", program!("block")),
        ("nvme", program!("nvme")),
        ("store", program!("store")),
        ("esp", program!("esp")),
        ("files", program!("files")),
        ("bound", program!("bound")),
    ];
    /// The same, and a marker entry that makes the client on the data
    /// partition the storage bench (docs/storage-bench.md).
    #[cfg(all(feature = "storage-bench", not(any(feature = "shell", feature = "scale", feature = "nvme-report", feature = "nvme-zero", feature = "net", feature = "net-service"))))]
    pub const IMAGES: [(&str, &[u8]); 7] = [
        ("block", program!("block")),
        ("nvme", program!("nvme")),
        ("store", program!("store")),
        ("esp", program!("esp")),
        ("files", program!("files")),
        ("bound", program!("bound")),
        ("sbench", b"1"),
    ];
    /// The NVMe report stick: the driver, which reads and reports only, and a
    /// marker entry that tells the root task to run it and nothing else.
    #[cfg(all(feature = "nvme-report", not(any(feature = "shell", feature = "scale", feature = "net", feature = "net-service"))))]
    pub const IMAGES: [(&str, &[u8]); 2] = [("nvme", program!("nvme")), ("report", b"1")];
    /// The NVMe zeroing stick: the driver, the console it asks a person at
    /// before it writes, and a marker entry that tells the root task to run it
    /// in its zero mode and nothing else.
    #[cfg(all(feature = "nvme-zero", not(any(feature = "shell", feature = "scale", feature = "nvme-report", feature = "net", feature = "net-service"))))]
    pub const IMAGES: [(&str, &[u8]); 3] = [("nvme", program!("nvme")), ("console", program!("console")), ("zero", b"1")];
    /// The message-interrupt test: one small program that takes an interrupt
    /// from a card by MSI-X (the default) and by MSI (`abi::message::MSI`).
    #[cfg(all(feature = "message-test", not(any(feature = "shell", feature = "scale", feature = "net", feature = "net-service"))))]
    pub const IMAGES: [(&str, &[u8]); 1] = [("msitest", program!("msitest"))];
    /// The virtio-net driver alone (docs/design-network.md stage N2): the
    /// root task claims the function and hands it over (decision 5).
    #[cfg(all(feature = "net", not(any(feature = "shell", feature = "scale", feature = "net-service"))))]
    pub const IMAGES: [(&str, &[u8]); 1] = [("vnet", program!("vnet"))];
    /// The driver, the network service on it and the service's test client
    /// (docs/design-network.md stage N3).
    #[cfg(all(feature = "net-service", not(feature = "net-dhcp"), not(feature = "net-tcp"), not(any(feature = "shell", feature = "scale"))))]
    pub const IMAGES: [(&str, &[u8]); 3] =
        [DRIVER, ("net", program!("net")), ("netcheck", program!("netcheck"))];
    /// The same, and a marker entry that makes the service ask DHCP for its
    /// address (docs/design-network.md stage N4).
    #[cfg(all(feature = "net-dhcp", not(any(feature = "shell", feature = "scale"))))]
    pub const IMAGES: [(&str, &[u8]); 4] =
        [DRIVER, ("net", program!("net")), ("netcheck", program!("netcheck")), ("dhcp", b"1")];
    /// The same with a marker entry that makes the test client run the TCP
    /// checks (docs/design-network.md stage N5).
    #[cfg(all(feature = "net-tcp", not(feature = "net-dhcp"), not(any(feature = "shell", feature = "scale"))))]
    pub const IMAGES: [(&str, &[u8]); 4] =
        [DRIVER, ("net", program!("net")), ("netcheck", program!("netcheck")), ("tcp", b"1")];
    /// The write build's test of `usbfat` on a virtio-blk disk
    /// (docs/design-usb.md stage U8), with the root task's program again as a
    /// sender.
    #[cfg(all(feature = "usb-write", not(any(feature = "usb", feature = "shell", feature = "scale", feature = "block", feature = "nvme-report", feature = "nvme-zero", feature = "net", feature = "net-service"))))]
    pub const IMAGES: [(&str, &[u8]); 3] =
        [("block", program!("block")), ("usbfat", program!("usbfat")), ("sender", program!("root"))];
    /// The USB controller's driver (docs/design-usb.md stages U4 and U5) and
    /// the class driver for sticks: the root task claims the controller, lists
    /// its devices and reads a stick on the port it names. Alone, and in the
    /// kernel whose root task writes the stick itself (`usb-write-test`).
    #[cfg(all(feature = "usb", any(not(feature = "usb-write"), feature = "usb-write-test"), not(any(feature = "shell", feature = "scale", feature = "block", feature = "net", feature = "net-service", feature = "nvme-report", feature = "nvme-zero"))))]
    pub const IMAGES: [(&str, &[u8]); 2] = [("xhci", program!("xhci")), ("usbdisk", program!("usbdisk"))];
    /// With `usb-write` (stage U8): `usbfat` beside each `usbdisk`, which
    /// writes reports to a stick.
    #[cfg(all(feature = "usb", feature = "usb-write", not(any(feature = "usb-write-test", feature = "usb-report-test", feature = "ring-report")), not(any(feature = "shell", feature = "scale", feature = "block", feature = "net", feature = "net-service", feature = "nvme-report", feature = "nvme-zero"))))]
    pub const IMAGES: [(&str, &[u8]); 3] =
        [("xhci", program!("xhci")), ("usbdisk", program!("usbdisk")), ("usbfat", program!("usbfat"))];
    /// The kernel `nvme-save` (10.8): the look's programs, the NVMe driver,
    /// which reads and reports only, and the report stick's marker.
    #[cfg(all(feature = "nvme-save", not(any(feature = "shell", feature = "scale", feature = "block", feature = "net", feature = "net-service", feature = "nvme-report", feature = "nvme-zero"))))]
    pub const IMAGES: [(&str, &[u8]); 5] = [
        ("xhci", program!("xhci")),
        ("usbdisk", program!("usbdisk")),
        ("usbfat", program!("usbfat")),
        ("nvme", program!("nvme")),
        ("report", b"1"),
    ];
    /// The kernel `rt-report`: the look's programs and the measuring one,
    /// whose presence tells the root task to run it first.
    #[cfg(all(feature = "rt-report", not(any(feature = "shell", feature = "scale", feature = "block", feature = "net", feature = "net-service", feature = "nvme-report", feature = "nvme-zero"))))]
    pub const IMAGES: [(&str, &[u8]); 4] = [
        ("xhci", program!("xhci")),
        ("usbdisk", program!("usbdisk")),
        ("usbfat", program!("usbfat")),
        ("rtlat", program!("rtlat")),
    ];
    /// The same, with the root task's program again as a sender of reports.
    #[cfg(all(feature = "usb-report-test", not(any(feature = "shell", feature = "scale", feature = "block", feature = "net", feature = "net-service", feature = "nvme-report", feature = "nvme-zero"))))]
    pub const IMAGES: [(&str, &[u8]); 4] = [
        ("xhci", program!("xhci")),
        ("usbdisk", program!("usbdisk")),
        ("usbfat", program!("usbfat")),
        ("sender", program!("root")),
    ];
    /// The tests' programs.
    #[cfg(not(any(feature = "shell", feature = "scale", feature = "block", feature = "nvme-report", feature = "nvme-zero", feature = "net", feature = "net-service", feature = "usb", feature = "usb-write", feature = "message-test")))]
    pub const IMAGES: [(&str, &[u8]); 17] = [
        ("producer", program!("producer")),
        ("consumer", program!("consumer")),
        ("spinner", program!("spinner")),
        ("intruder", program!("intruder")),
        ("heap", program!("heap")),
        ("fuzzer", program!("fuzzer")),
        ("clock", program!("clock")),
        ("echo", program!("echo")),
        ("client", program!("client")),
        ("threads", program!("threads")),
        ("lodger", program!("lodger")),
        ("serial", program!("serial")),
        ("lazy", program!("lazy")),
        ("stubborn", program!("stubborn")),
        ("random", program!("random")),
        ("large", program!("large")),
        // The file service, its test and the client the test ends, by
        // their argument (docs/filesystem-service.md).
        ("files", program!("files")),
    ];
    /// The kernel `full` (docs/design-one-kernel.md): the console, the shell
    /// and a program for it to run, the disk its commands on files work on,
    /// both network drivers, both disk drivers, and the USB keyboard's, stick's
    /// and network adapter's.
    #[cfg(all(feature = "full", not(feature = "full-desk")))]
    pub const IMAGES: [(&str, &[u8]); 18 + cfg!(feature = "full-save") as usize] = [
        ("console", program!("console")),
        ("shell", program!("shell")),
        ("demo", program!("demo")),
        // The TLS client, started by the shell for one `fetch https://` (docs/design-tls.md 4); `run tls` runs its
        // known-answer self-test.
        ("tls", program!("tls")),
        // Network time, one round at a time, started by the shell (`docs/design-time.md` 5).
        ("time", program!("time")),
        ("block", program!("block")),
        // Or this one: root keeps the one whose disk is there.
        ("nvme", program!("nvme")),
        ("store", program!("store")),
        ("files", program!("files")),
        // Root keeps the one whose card is there.
        DRIVER,
        ("igb", program!("igb")),
        ("net", program!("net")),
        // The root task's program again: the network's supervisor and USB's.
        ("netroot", program!("root")),
        ("xhci", program!("xhci")),
        ("usbkbd", program!("usbkbd")),
        ("usbdisk", program!("usbdisk")),
        ("usbread", program!("usbread")),
        // Writes one file to a stick, in `usbread`'s place.
        #[cfg(feature = "full-save")]
        ("usbput", program!("usbput")),
        // The driver of a USB network adapter, in place of the card's.
        ("usbnet", program!("usbnet")),
    ];
    /// The first desktop (docs/design-ui.md 6.2, kernel A): the console, the
    /// shell, the screen program, the disk and the files. No network and no
    /// USB.
    #[cfg(all(feature = "full-desk", not(feature = "full-desk-usb")))]
    pub const IMAGES: [(&str, &[u8]); 10] = [
        ("console", program!("console")),
        ("shell", program!("shell")),
        ("desk", program!("desk")),
        ("term", program!("term")),
        ("demo", program!("demo")),
        // A program with a window, to see the desktop with.
        ("panes", program!("panes")),
        ("block", program!("block")),
        // Or this one: root keeps the one whose disk is there.
        ("nvme", program!("nvme")),
        ("store", program!("store")),
        ("files", program!("files")),
    ];
    /// The same with a USB keyboard and mouse (docs/design-ui.md 6.2, kernel
    /// B; stage 5): the controller's driver, the two devices' and the root
    /// task's program again, which supervises them. No network and no stick.
    #[cfg(feature = "full-desk-usb")]
    pub const IMAGES: [(&str, &[u8]); 14] = [
        ("console", program!("console")),
        ("shell", program!("shell")),
        ("desk", program!("desk")),
        ("term", program!("term")),
        ("demo", program!("demo")),
        ("panes", program!("panes")),
        ("block", program!("block")),
        ("nvme", program!("nvme")),
        ("store", program!("store")),
        ("files", program!("files")),
        ("netroot", program!("root")),
        ("xhci", program!("xhci")),
        ("usbkbd", program!("usbkbd")),
        ("usbmouse", program!("usbmouse")),
    ];
    /// The console, the shell and what it can run (docs/terminal.md). The
    /// root task starts the shell when there is one.
    #[cfg(all(feature = "shell", not(feature = "full")))]
    pub const IMAGES: [(&str, &[u8]); 10] = [
        ("console", program!("console")),
        ("shell", program!("shell")),
        ("demo", program!("demo")),
        // What it was started with, said back: `run startcheck a b`
        // (docs/design-posix.md stage 1).
        ("startcheck", program!("startcheck")),
        // `run tls`: the known answers of the TLS client's cryptography, on this machine.
        ("tls", program!("tls")),
        ("hog", program!("hog")),
        ("clock", program!("clock")),
        ("heap", program!("heap")),
        ("spinner", program!("spinner")),
        ("crash", program!("crash")),
    ];
}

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
    #[cfg(target_arch = "x86_64")]
    let _ = writeln!(arch::Console, "x87 pointers: {}", arch::x87_pointers());
    // Once only, and only after our own page tables are in use.
    frames::init();
    let free = frames::free_count() * PAGE >> 20;
    let _ = writeln!(arch::Console, "{free} MiB free");
    arch::start_timer();
    let cores = arch::start_cores();
    // What there is one of per core. The others wait for `STARTED` before
    // they use any of it.
    window::init(cores);
    irq::init(cores);
    // The PCI functions and the IOMMU (docs/iommu.md): every device under a
    // unit the kernel drives is blocked from here until it is handed out.
    #[cfg(target_arch = "x86_64")]
    arch::start_dma();
    process::init(&SCHEDULER, cores);
    crate::services::init(&SCHEDULER, cores);
    let held = percore::slice(cores, |_| HeldStack::new());
    let _ = writeln!(arch::Console, "{cores} cores running");
    // The window needs this core's number, so no sooner.
    direct_map_check();
    // Debug builds now check the lock order on every core (`sync.rs`). Every
    // core knows its number from here, and none holds a ranked lock yet.
    nacre_core::sync::set_core_id(arch::core_id, held);
    // Each core takes frames from a part of memory of its own.
    frames::set_cursors(cores);

    #[cfg(all(feature = "bench", target_arch = "x86_64"))]
    arch::laptop::before(cores);
    let before = frames::free_count();
    let kernel_before = frames::KERNEL.free_count();
    start_root(&SCHEDULER);
    STARTED.store(true, Release);
    process::run_core(&SCHEDULER, 0);
    while FINISHED.load(Acquire) < cores - 1 {
        core::hint::spin_loop();
    }
    // Saves the report and shows it, and restarts when asked to.
    #[cfg(all(feature = "bench", target_arch = "x86_64"))]
    arch::laptop::finish();
    // The NVMe report: saved for the next boot, or shown and not written.
    #[cfg(all(any(feature = "nvme-report", feature = "usb-report"), target_arch = "x86_64"))]
    arch::nvmereport::finish();
    let metrics = SCHEDULER.metrics();
    if metrics.budgets_destroyed() != 0 {
        use nacre_core::metrics::Reclaimed::*;
        let objects: u64 = [Domain, Thread, Endpoint, Notification, Reply, Memory, Device]
            .iter()
            .map(|&kind| metrics.reclaimed(kind))
            .sum();
        let _ = writeln!(
            arch::Console,
            "teardown: {} budgets and {objects} objects destroyed in {} steps",
            metrics.budgets_destroyed(),
            metrics.teardown_steps()
        );
    }
    if metrics.revocations() != 0 {
        let _ = writeln!(
            arch::Console,
            "revocation: {} calls, {} capabilities deleted, {} times preempted",
            metrics.revocations(),
            metrics.capabilities_revoked(),
            metrics.revocation_preemptions()
        );
    }
    let (overruns, misses, replenishments) = metrics.budget_totals();
    if overruns + misses + replenishments != 0 {
        let _ = writeln!(
            arch::Console,
            "budgets: {overruns} overruns, {misses} periods missed, {replenishments} threads put back"
        );
    }
    let (refused, console) = metrics.admission_totals();
    if refused + console != 0 {
        let _ = writeln!(
            arch::Console,
            "admission: {refused} refused, {console} console writes on cores that had promised time"
        );
    }
    if metrics.deletion_preemptions() != 0 {
        let _ = writeln!(
            arch::Console,
            "deletion: {} times a DELETE was preempted between its steps",
            metrics.deletion_preemptions()
        );
    }
    #[cfg(target_arch = "x86_64")]
    arch::dma_report(SCHEDULER.dma_counts());
    report_lock(metrics);
    crate::services::report(&SCHEDULER);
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
    // The storage bench's report: saved for the next boot, which writes it to
    // the stick; after the checks above, so that they still run.
    #[cfg(all(feature = "storage-bench", target_arch = "x86_64"))]
    arch::benchreport::finish();
    let _ = writeln!(
        arch::Console,
        "all programs done, kernel still running, {free} MiB free"
    );
    // Restarts, or shows the report, if there is one saved.
    #[cfg(all(feature = "storage-bench", target_arch = "x86_64"))]
    arch::benchreport::after();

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

/// Says what the global lock cost, for each kind of hold: how many, how many
/// waited, and the wait and hold times, of which the percentiles are the upper
/// ends of the histograms' buckets, powers of two.
fn report_lock(metrics: &Metrics) {
    let line = |what: &str, name: &str, totals: &LockTotals| {
        let _ = writeln!(
            arch::Console,
            "{what}{name}: {} holds, {} waited; wait total {} us, p99 <{} ns; \
             hold total {} us, p50 <{} ns, p99 <{} ns",
            totals.acquisitions,
            totals.contended,
            totals.wait_ns / 1000,
            LockTotals::percentile(&totals.wait, 99),
            totals.hold_ns / 1000,
            LockTotals::percentile(&totals.hold, 50),
            LockTotals::percentile(&totals.hold, 99),
        );
    };
    for kind in 0..LOCK_KINDS {
        let totals = metrics.global_lock_totals(kind);
        if totals.acquisitions != 0 {
            line("global lock, ", lock_kind_name(kind), &totals);
        }
        let totals = metrics.shared_lock_totals(kind);
        if totals.acquisitions != 0 {
            line("global lock shared, ", lock_kind_name(kind), &totals);
        }
    }
    let totals = metrics.budget_lock_totals();
    if totals.acquisitions != 0 {
        line("budget locks", "", &totals);
    }
    use nacre_core::metrics::RegionFallback::*;
    for why in [Ending, Refused, LastThread, Closed, NoReceiver] {
        let faults = metrics.region_fallbacks(why);
        if faults != 0 {
            let _ = writeln!(
                arch::Console,
                "region faults sent the exclusive way, {why:?}: {faults}"
            );
        }
    }
}

/// Entered by every other core once the architecture code has set it up.
pub fn secondary(core: usize) -> ! {
    while !STARTED.load(Acquire) {
        core::hint::spin_loop();
    }
    #[cfg(all(feature = "ap-panic-test", target_arch = "x86_64"))]
    if core == 1 || core == 2 {
        // The next whole fifth of a second, so that both panic at once, long
        // enough after the start for core 0 to be among the programs.
        let at = (arch::now_ns() / 200_000_000 + 1) * 200_000_000;
        while arch::now_ns() < at {
            core::hint::spin_loop();
        }
        panic!("ap-panic-test: cores 1 and 2 panic at once, on purpose");
    }
    process::run_core(&SCHEDULER, core);
    FINISHED.fetch_add(1, Release);
    arch::halt()
}

/// Starts the root task, the only program the kernel starts
/// (docs/domains.md, "Root task"): it holds the boot information, every
/// embedded image as a read-only memory object, the device control
/// (docs/devices.md), and a budget of all the memory that is free.
fn start_root(scheduler: &Scheduler) {
    use abi::boot::{
        CLOCK_SLOT, CONTROL_SLOT, ENTROPY_SLOT, ENTRY_WORDS, PRINT_SLOT, HEADER_WORDS, IMAGE_SLOTS, INFO_SLOT,
        MAGIC, MAX_IMAGES, SCREEN_WORD, SEED_SLOT,
    };
    use nacre_core::object::Service;
    // With the shell, the root task also gets the device tree, if the machine
    // has one, as if it were an image: it finds the serial port in it.
    #[cfg(any(feature = "shell", feature = "restart-test", feature = "net-restart-test", feature = "usb"))]
    const COUNT: usize = programs::IMAGES.len() + 1;
    #[cfg(not(any(feature = "shell", feature = "restart-test", feature = "net-restart-test", feature = "usb")))]
    const COUNT: usize = programs::IMAGES.len();
    // A PC has no device tree: the boot options' text is the one more image.
    #[cfg(feature = "full")]
    let images = {
        let mut images: [(&str, &[u8]); COUNT] = [("options", arch::root_options()); COUNT];
        images[..COUNT - 1].copy_from_slice(&programs::IMAGES);
        images
    };
    #[cfg(all(feature = "shell", not(feature = "full")))]
    let images = {
        let tree = arch::device_tree();
        let mut images: [(&str, &[u8]); COUNT] = [("devicetree", tree); COUNT];
        images[..COUNT - 1].copy_from_slice(&programs::IMAGES);
        images
    };
    // The boot options file's text as one more image, last: the root task of a
    // test kernel reads its `kill-seed` there, a USB kernel's its `usb=off`. No
    // file, no entry.
    #[cfg(all(any(feature = "restart-test", feature = "net-restart-test", feature = "usb"), not(feature = "shell")))]
    let images = {
        let mut images: [(&str, &[u8]); COUNT] = [("options", arch::boot_options()); COUNT];
        images[..COUNT - 1].copy_from_slice(&programs::IMAGES);
        images
    };
    #[cfg(not(any(feature = "shell", feature = "restart-test", feature = "net-restart-test", feature = "usb")))]
    let images = programs::IMAGES;
    // A machine without a tree has one entry fewer.
    let count = images.iter().filter(|(_, image)| !image.is_empty()).count();
    // A kernel with the shell lists one more entry, `log`: the kernel's own
    // lines, in pages the kernel goes on writing (`klog`). Its slot is after
    // the listed images': that of an image with nothing in it, which is last,
    // if there is one.
    const LOG: usize = cfg!(any(feature = "shell", feature = "ring-report")) as usize;
    #[cfg(any(feature = "shell", feature = "ring-report"))]
    let log_slot = IMAGE_SLOTS + count;
    const _: () = assert!(COUNT + LOG <= MAX_IMAGES);
    // The images' places end below the budget's, whatever the list holds.
    const _: () = assert!(IMAGE_SLOTS + MAX_IMAGES < abi::BUDGET_SLOT);
    // ... and below the slot programs keep their print capability in.
    const _: () = assert!(IMAGE_SLOTS + MAX_IMAGES <= abi::PRINT_SLOT);
    const _: () = assert!(INFO_SLOT == 0 && CONTROL_SLOT == 1 && IMAGE_SLOTS == 6);
    const _: () = assert!(ENTROPY_SLOT == 2 && CLOCK_SLOT == 3 && SEED_SLOT == 4 && PRINT_SLOT == 5);

    let mut info = [0u64; HEADER_WORDS + (COUNT + LOG) * ENTRY_WORDS];
    info[..SCREEN_WORD].copy_from_slice(&[MAGIC, kmain as *const () as u64, (count + LOG) as u64]);
    if let Some(screen) = arch::screen_for_programs() {
        info[SCREEN_WORD..HEADER_WORDS].copy_from_slice(&screen);
    }
    // The information is in slot 0, the device control in slot 1, the random
    // number generator, the wall clock and the boot seed in slots 2 to 4
    // (docs/entropy-and-time.md), the print service in slot 5, and the images
    // it lists in the slots from 6 upwards.
    for (i, (name, image)) in images.iter().take(count).enumerate() {
        let [low, high] = abi::pack_name(name);
        let entry = HEADER_WORDS + i * ENTRY_WORDS;
        info[entry..entry + ENTRY_WORDS].copy_from_slice(&[
            low,
            high,
            image.len() as u64,
            (IMAGE_SLOTS + i) as u64,
        ]);
    }
    #[cfg(any(feature = "shell", feature = "ring-report"))]
    let log = {
        let (at, pages) = crate::klog::pages();
        let [low, high] = abi::pack_name("log");
        let entry = HEADER_WORDS + count * ENTRY_WORDS;
        info[entry..entry + ENTRY_WORDS].copy_from_slice(&[low, high, (pages * crate::mm::PAGE) as u64, log_slot as u64]);
        (arch::kernel_physical(at), pages)
    };
    let mut bytes = [0; (HEADER_WORDS + (COUNT + LOG) * ENTRY_WORDS) * 8];
    for (to, word) in bytes.chunks_exact_mut(8).zip(info) {
        to.copy_from_slice(&word.to_le_bytes());
    }
    // The boot code's own references, given back once the program has counted
    // what it was given.
    let handles: [Handle; COUNT + LOG + IMAGE_SLOTS] = core::array::from_fn(|slot| {
        #[cfg(any(feature = "shell", feature = "ring-report"))]
        if slot == log_slot {
            let object = Object::memory_over(log.0, log.1).expect("out of memory for the log");
            return scheduler.create(object);
        }
        if slot == CONTROL_SLOT {
            // The authority to ask for devices: there is one.
            return scheduler.create(Object::DeviceControl);
        }
        if slot == ENTROPY_SLOT {
            return scheduler.create(Object::Service(Service::Entropy));
        }
        if slot == CLOCK_SLOT {
            return scheduler.create(Object::Service(Service::WallClock));
        }
        if slot == PRINT_SLOT {
            return scheduler.create(Object::Service(Service::Print));
        }
        if slot == SEED_SLOT {
            // The seed's only other copy is wiped once the page holds it.
            return crate::services::boot_seed(scheduler, |seed| {
                scheduler.create(Object::memory_holding(seed).expect("out of memory for the boot seed"))
            });
        }
        let bytes: &[u8] = match slot {
            INFO_SLOT => &bytes,
            // An entry with nothing in it is not listed; its slot holds
            // a page of zeroes, so that there is no hole.
            _ => images.get(slot - IMAGE_SLOTS).map(|i| i.1).filter(|b| !b.is_empty()).unwrap_or(&[0]),
        };
        let object = Object::memory_holding(bytes).expect("out of memory for the boot images");
        scheduler.create(object)
    });
    let capabilities: [(ObjectId, Rights, u64); COUNT + LOG + IMAGE_SLOTS] = core::array::from_fn(|slot| {
        let rights = match slot {
            CONTROL_SLOT => rights::CONTROL,
            ENTROPY_SLOT => rights::READ | rights::WRITE | rights::CONTROL,
            CLOCK_SLOT => rights::READ | rights::WRITE,
            PRINT_SLOT => rights::WRITE,
            _ => rights::READ,
        };
        (handles[slot].id(), rights, 0)
    });
    // After the boot objects, which took their frames from the pool.
    // A program that is split a budget has a domain and four threads, and no DMA
    // space, until the root task sets more (`abi::call::LIMITS`). The test
    // kernels without the shell keep what they had: a copy of the parent's.
    #[cfg(feature = "shell")]
    scheduler.set_default_share(Some(abi::limits::DEFAULT as u32));
    let budget = scheduler.create(nacre_core::scheduler::root_budget(frames::free_count()));
    // A USB kernel's root task has no slot to spare for the page of an options
    // file that is not there: the empty entry is last, and is not given. A
    // kernel with the shell gives what it lists, the log among it.
    let given = if cfg!(any(feature = "usb", feature = "shell")) { IMAGE_SLOTS + count + LOG } else { capabilities.len() };
    if let Err(error) = scheduler.spawn("root", programs::ROOT, 0, &capabilities[..given], budget.id()) {
        let _ = writeln!(arch::Console, "[kernel] could not start root: {error}");
    }
    for (_slot, handle) in handles.into_iter().enumerate() {
        // The log's reference stays for ever: its pages are the kernel's, and
        // the kernel goes on writing them whoever has given theirs back.
        #[cfg(any(feature = "shell", feature = "ring-report"))]
        if _slot == log_slot {
            core::mem::forget(handle);
            continue;
        }
        scheduler.release(handle);
    }
    scheduler.release(budget);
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
    growth_check();
    // The other end of memory, wherever that is, can be used too.
    let top = frames::ALLOCATOR.allocate_highest::<crate::machine::Hw>();
    let top = top.expect("no sandbox memory");
    assert!(
        crate::window::probe(top.address()),
        "the highest frame does not hold what is written to it"
    );
    let _ = writeln!(
        arch::Console,
        "highest sandbox frame {:#x} written and read back",
        top.address()
    );
    frames::ALLOCATOR.free(top);
}

/// Kernel memory grows from sandbox memory (`docs/limits.md` section 3): a
/// frame taken that way is mapped at its linear address, the kernel writes and
/// reads it, and when it is freed it is unmapped and back in the sandbox
/// allocator's count.
fn growth_check() {
    type H = crate::machine::Hw;
    let before = frames::ALLOCATOR.free_count();
    let frame = frames::KERNEL.allocate_grown::<H>().expect("no sandbox memory");
    let address = frame.address();
    assert_eq!(frames::ALLOCATOR.free_count(), before - 1, "the frame is the sandbox's");
    assert!(!frames::KERNEL.contains(address), "it is not of the floor");
    assert!(crate::linear::is_mapped(address), "a grown frame is not mapped");
    assert!(crate::linear::exercise(address), "a grown frame is not zeroed, or does not hold what is written");
    let unmaps = arch::paging::kernel_unmaps();
    nacre_core::frames::release::<H>(frame);
    assert_eq!(frames::ALLOCATOR.free_count(), before, "it is the sandbox's again");
    assert!(!crate::linear::is_mapped(address), "a freed frame stays mapped");
    // Where the invalidation does not reach the other cores (x86-64), the
    // unmap is counted, and a core that has not seen it forgets everything,
    // once: as every core does when it next comes into or leaves the kernel.
    let counted = arch::paging::kernel_unmaps() - unmaps;
    let mut seen = unmaps;
    let flushed = arch::paging::forget_kernel_unmaps(&mut seen);
    let lazy = cfg!(target_arch = "x86_64");
    assert_eq!((counted, flushed), (u64::from(lazy), lazy), "the unmap is not told to other cores");
    assert!(!arch::paging::forget_kernel_unmaps(&mut seen), "caught up, and flushed again");
    let how = if lazy { "counted, and forgotten by a core that catches up" } else { "forgotten on every core at once" };
    let _ = writeln!(
        arch::Console,
        "kernel memory grows: sandbox frame {address:#x} mapped for the kernel, used, unmapped and given back; its translation {how}"
    );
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
