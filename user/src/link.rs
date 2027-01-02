//! The ring between the producer and the consumer, on the `ring` crate: one
//! shared page holding the header, the two rings and the buffer pool, and the
//! two notifications as its doorbells.
//!
//! The kernel gives the two programs one page today, so the pool is carved out
//! of its end. The library takes the pool as a region of its own, so a later
//! step can pass a separate memory object without changing the programs.

pub use nacre_rt::link::*;

use ring::{Pool, Region};

use crate::{Error, RING, signal, wait};

/// Descriptors the producer can have submitted but the consumer not yet taken.
pub const SUBMIT: u32 = 4;
/// At least the number of buffers, so the consumer never waits to post.
pub const COMPLETE: u32 = 8;
/// Buffers in the pool, each `BUFFER` bytes; a descriptor's tag is its number.
pub const BUFFERS: u32 = 8;
pub const BUFFER: usize = 64;
/// Largest message, in bytes.
pub const MESSAGE: usize = BUFFER;

/// Opcodes of the descriptors the two programs exchange.
pub const OP_MESSAGE: u32 = 1;
/// No more messages follow.
pub const OP_END: u32 = 2;

/// What the NVMe driver of the clearing stick is lent beside the device control:
/// the console it asks at, and the generator, read only
/// (`docs/design-nvme.md` section 15).
pub const CLEAR_CONSOLE: u64 = 6;
pub const CLEAR_ENTROPY: u64 = 7;

const PAGE: usize = 4096;
/// Where the pool starts: after the header and the two rings, which take
/// 7 + 4 + 8 lines of 64 bytes.
const POOL_AT: usize = (7 + SUBMIT as usize + COMPLETE as usize) * 64;

/// One side's doorbells.
pub struct Doorbell {
    /// What the peer signals when it has something for us.
    pub wait: u64,
    /// What we signal when we have something for the peer.
    pub signal: u64,
}

impl ring::Bell for Doorbell {
    type Error = Error;

    fn wait(&mut self) -> Result<(), Error> {
        wait(self.wait).map(drop)
    }

    fn signal(&mut self) -> Result<(), Error> {
        signal(self.signal)
    }
}

/// The whole page: header, rings and pool.
///
/// # Safety
/// `RING` must be a mapped, writable page shared only with the peer, and stay
/// mapped for as long as the region or anything made from it is used.
pub unsafe fn page() -> Region {
    // SAFETY: promised by the caller.
    unsafe { Region::new(RING.here() as *mut u8, PAGE).expect("ring page") }
}

/// The end of the page, past the rings, as the buffer pool.
///
/// # Safety
/// As `page`.
pub unsafe fn pool() -> Pool {
    // SAFETY: promised by the caller.
    let region = unsafe { Region::new((RING.here() + POOL_AT) as *mut u8, PAGE - POOL_AT).expect("pool") };
    Pool::new(region)
}

/// What `echo` and `client` say to each other.
pub mod echo {
    /// A request, with four words; answered with `ECHO_REPLY`.
    pub const ECHO: u32 = 1;
    pub const ECHO_REPLY: u32 = 2;
    /// A client has finished.
    pub const DONE: u32 = 3;
    pub const DONE_REPLY: u32 = 4;
    /// The answer to a label nobody sends.
    pub const BAD: u32 = 5;
    /// What the second word of a request is xored with in the answer.
    pub const MAGIC: u64 = 0x5555_aaaa_5555_aaaa;
}

/// What `root` and `lodger` share.
pub mod lodger {
    /// The slots of the lodger's table: the endpoint it is lent, and the one
    /// it keeps.
    pub const LOAN: u64 = 0;
    pub const REPORT: u64 = 1;
    /// A call through the lent endpoint, answered with the same label.
    pub const HELLO: u32 = 1;
    /// Through the kept one: the lent one is gone.
    pub const TAKEN: u32 = 2;
}

/// What `root` and `lazy` share: the two addresses `lazy` writes to.
pub mod stubborn {
    /// The slot of the endpoint it says it is ready through, and the label.
    pub const REPORT: u64 = 0;
    pub const READY: u32 = 1;
}

/// What `root` and `large` share.
pub mod large {
    /// The slot of the endpoint it says it is ready through, and the label.
    pub const REPORT: u64 = 0;
    pub const READY: u32 = 1;
}

/// Where `lazy` touches memory.
pub mod lazy {
    use crate::mapping::Spot;

    /// Where it finds nothing at first, and root maps a page.
    pub const PAGE_AT: Spot = crate::spot!(0xa000_0000, 4096);
    /// Where nothing is ever mapped.
    pub const REGION_AT: Spot = PAGE_AT.after::<4096>();
    pub const NOWHERE: usize = 0x4000_bad0_0000;

    /// `lazy`'s argument when it runs code `root` maps for it instead.
    pub const RUN_CODE: u64 = 1;
    /// The page they tell each other what to do through: three words of
    /// `AtomicU64`. `GO` is the number of the turn, or `STOP`; `AT` the
    /// address to call; `DONE` the last turn taken, shifted up by 32, with
    /// what the call returned below.
    pub const MAILBOX: Spot = crate::spot!(0xd000_0000, 4096);
    pub const GO: usize = 0;
    pub const AT: usize = 1;
    pub const DONE: usize = 2;
    pub const STOP: u64 = u64::MAX;
    /// Where the code is: mapped with `MAP_INTO`, and by `REGION_MAP`.
    pub const CODE_AT: Spot = crate::spot!(0xd100_0000, 4096);
    pub const CODE_REGION_AT: Spot = crate::spot!(0xd200_0000, 4096);
    /// All of them, for `mapping::apart`.
    pub const SPOTS: &[Spot] = &[PAGE_AT, REGION_AT, MAILBOX, CODE_AT, CODE_REGION_AT];
}

/// The slots of the console server's table, as `root` fills it: the serial
/// port's registers or ports, its interrupt and the endpoint clients call;
/// then, where the machine has them, the screen and the PS/2 keyboard's two
/// ports and interrupt. Its argument says which (`Argument`).
pub mod console {
    pub const DEVICE: u64 = 0;
    pub const INTERRUPT: u64 = 1;
    pub const SERVICE: u64 = 2;
    pub const SCREEN: u64 = 3;
    pub const KEYBOARD_DATA: u64 = 4;
    pub const KEYBOARD_COMMAND: u64 = 5;
    pub const KEYBOARD_INTERRUPT: u64 = 6;

    /// In a kernel with a desktop (docs/design-ui.md), with
    /// [`Argument::desktop`]: the notification the screen program signals a
    /// frame on, which the console waits on and signals itself to wake the
    /// thread that copies.
    pub const DESK_FRAMES: u64 = 7;
    /// In the test build of such a kernel: the notification on which the
    /// console passes the test keys on to the screen program.
    pub const DESK_KEYS: u64 = 8;
    /// In a kernel with a desktop: a capability to send to the screen program,
    /// badged `console::window::ORDER_BADGE`, for the order of the tiles. It
    /// is only ever sent with a deadline that has passed, so that the screen
    /// program can keep the console waiting for nothing.
    pub const DESK_ORDER: u64 = 9;

    /// Set in the port if the keyboard's capabilities are there.
    const KEYBOARD: usize = 1 << 15;
    /// Set in the port where there is a desktop.
    const DESKTOP: usize = 1 << 14;

    /// What the console is started with, in one word.
    #[derive(Clone, Copy, Default)]
    pub struct Argument {
        /// The serial port's first I/O port; 0 where it has registers.
        pub port: u16,
        pub keyboard: bool,
        /// There is a screen program, and a screen: the console has its line,
        /// and Ctrl-\ and Ctrl-] are its own.
        pub desktop: bool,
        /// The screen's size in pixels and pixels per line, each under 65536
        /// and the last under 16384; a width of 0 is no screen.
        pub width: usize,
        pub height: usize,
        pub stride: usize,
        /// How it keeps colours (`font::Layout::code`), under 4.
        pub layout: u8,
    }

    impl Argument {
        pub fn pack(self) -> u64 {
            let port = usize::from(self.port)
                | if self.keyboard { KEYBOARD } else { 0 }
                | if self.desktop { DESKTOP } else { 0 };
            let line = self.stride | usize::from(self.layout) << 14;
            (port | self.width << 16 | self.height << 32 | line << 48) as u64
        }

        pub fn unpack(word: usize) -> Argument {
            Argument {
                port: (word & (DESKTOP - 1)) as u16,
                keyboard: word & KEYBOARD != 0,
                desktop: word & DESKTOP != 0,
                width: word >> 16 & 0xffff,
                height: word >> 32 & 0xffff,
                stride: word >> 48 & 0x3fff,
                layout: (word >> 62) as u8,
            }
        }
    }
}

/// The screen program's (`desk`, docs/design-ui.md 2.1): what root gives it,
/// and nothing else.
pub mod desk {
    /// The console's endpoint, badged as the screen program's.
    pub const CONSOLE: u64 = 0;
    /// The notification it signals a frame on.
    pub const FRAMES: u64 = 1;
    /// In the test build: the notification the test keys come on.
    pub const KEYS: u64 = 2;
    /// Its endpoint, which the shell and the programs with windows call.
    pub const SERVICE: u64 = 3;
    /// The bits of [`KEYS`].
    pub const MARK: u64 = 1;
    pub const HANG: u64 = 2;
    pub const END: u64 = 4;
    pub const REFUSE: u64 = 8;
    pub const LATE: u64 = 16;

    /// What it is started with: its picture's size and how the screen keeps
    /// colours.
    #[derive(Clone, Copy, Default)]
    pub struct Argument {
        pub width: usize,
        pub height: usize,
        /// `font::Layout::code`.
        pub layout: u8,
    }

    impl Argument {
        pub fn pack(self) -> u64 {
            self.width as u64 | (self.height as u64) << 16 | u64::from(self.layout) << 32
        }

        pub fn unpack(word: usize) -> Argument {
            Argument {
                width: word & 0xffff,
                height: word >> 16 & 0xffff,
                layout: (word >> 32) as u8,
            }
        }
    }
}
/// `term`'s: its endpoint, which the shell calls and lends to text programs,
/// badged with their window's number. It is started with the pixels a dot of
/// the font takes.
pub mod term {
    pub const SERVICE: u64 = 0;
}

/// The shell's and what it runs.
pub mod shell {
    /// The shell's console, where `root` puts it: slot 1, the boot
    /// information being in slot 0 and the images from slot 2.
    pub const CONSOLE: u64 = 1;
    /// The grant of the file service (`docs/design-shell-files.md`), when the
    /// shell's argument is [`WITH_FILES`].
    pub const FILES: u64 = 2;
    pub const WITH_FILES: u64 = 1;
    /// The network service's root grant, with [`WITH_NETWORK`]
    /// (`docs/design-shell-net.md`).
    pub const NETWORK: u64 = 3;
    pub const WITH_NETWORK: u64 = 2;
    /// The kernel carries the USB supervisor, whose programs take domains of
    /// their own: the shell runs fewer.
    pub const WITH_USB: u64 = 4;
    /// The capability to call the stick endpoint, in slot
    /// `stick::wiring::SHELL`, when the argument has [`WITH_STICK`].
    pub const WITH_STICK: u64 = 8;
    /// `full`: the shell says at its start where its files are, by the bits
    /// below.
    pub const SAYS_FILES: u64 = 16;
    /// The disk is an NVMe drive.
    pub const ON_NVME: u64 = 32;
    /// Nothing on the disk can be changed.
    pub const READ_ONLY: u64 = 64;
    /// One of the `NOTE_` numbers, from this bit on: what of the boot options
    /// the person at the shell must know.
    pub const NOTE_SHIFT: u32 = 7;
    pub const NOTE_MASK: u64 = 7;
    /// `nvme=off`: no NVMe drive is used.
    pub const NOTE_OFF: u64 = 1;
    /// The drive is used although: the file was not opened under Secure Boot;
    /// it was cut or not read; it has words that nothing reads.
    pub const NOTE_NOT_OPENED: u64 = 2;
    pub const NOTE_CUT: u64 = 3;
    pub const NOTE_UNKNOWN: u64 = 4;
    /// The shell may ask the root task to finish the files (`off`): the
    /// capability that signals it, and the notification it answers on
    /// (`nacre_supervise::off`). It may do nothing else with either.
    pub const WITH_OFF: u64 = 1 << 10;
    pub const OFF_ASK: u64 = 32;
    pub const OFF_ANSWER: u64 = 33;
    const _: () = assert!(OFF_ASK as usize > abi::boot::IMAGE_SLOTS + abi::boot::MAX_IMAGES);
    const _: () = assert!(NOTE_MASK << NOTE_SHIFT < WITH_OFF);
    /// There are no files although there is a disk, whose driver ran and did
    /// not confirm that it is ready for the power to go.
    pub const DISK_IN_DOUBT: u64 = 1 << 11;
    /// `fetch https://` is possible: the shell lends `tls` a `READ` copy of the generator ([`ENTROPY`]) and of the clock ([`CLOCK`]) for one
    /// fetch (`docs/design-tls.md` 4). Only in a kernel that has both a network and the image, and the clock.
    pub const WITH_TLS: u64 = 1 << 12;
    /// The shell holds the wall clock, `READ | WRITE`, in [`CLOCK`], in any kernel with a shell: it reads it for `date` and, typed at its
    /// console, sets it for `date set` (`docs/design-tls.md` 7). No program it starts is given it; `tls` is lent a `READ` copy.
    pub const WITH_CLOCK: u64 = 1 << 14;
    /// Pages of the shell's budget on a small machine, its own use included,
    /// and what programs that were not asked for with `--mem` share on any.
    pub const PAGES: usize = 4096;
    /// The argument from this bit up: the pages of the budget the shell was
    /// given (`console::shell::pool_pages`), [`PAGES`] or more.
    pub const POOL_SHIFT: u32 = 32;
    /// The shell holds the generator, read only, in [`ENTROPY`], in any kernel whose root could derive it ([`WITH_ENTROPY`]): it gives every
    /// program it starts for a person a `READ` copy (`start::kind::ENTROPY`; the owner's decision of 2027-01-01), and lends `tls` one.
    pub const ENTROPY: u64 = 34;
    pub const WITH_ENTROPY: u64 = 1 << 15;
    /// The kernel has a desktop (docs/design-ui.md): the shell tells the
    /// console who has the terminal, and gives up on a file call that is not
    /// answered.
    pub const WITH_DESK: u64 = 1 << 16;
    /// The screen program's endpoint, unbadged, with [`WITH_DESK`]: the shell
    /// says which windows there are, and derives each program's badge.
    pub const DESK: u64 = 36;
    /// The kernel has `term`, and this is its endpoint, unbadged.
    pub const WITH_TERM: u64 = 1 << 17;
    pub const TERM: u64 = 37;
    pub const CLOCK: u64 = 35;
    const _: () = assert!(CLOCK < abi::BUDGET_SLOT as u64 + 5 && ENTROPY > OFF_ANSWER);
    /// Where a program the shell runs finds the console it was lent.
    pub const LENT_CONSOLE: u64 = 0;
}

/// What `root`, `vnet` and later `net` share (`docs/design-network.md` 4.1
/// and 4.4).
pub mod vnet {
    /// `vnet`'s slots, as `root` fills them: the virtio-net function (with
    /// `CONTROL` only: it can attach a DMA space and ask for a message, and
    /// cannot claim anything), its one BAR, and the endpoint the root task's
    /// hand-over call and, from stage N3, the stack's `ATTACH` arrive on.
    pub const FUNCTION: u64 = 0;
    pub const BAR: u64 = 1;
    pub const SERVICE: u64 = 2;

    /// The argument: bit 0 runs the stage N2 self-test (a static-IP
    /// responder and sender inside `vnet`, on its own pools); the BAR's
    /// size in pages is above `PAGES_SHIFT`.
    pub const SELF_TEST: u64 = 1;
    pub const PAGES_SHIFT: u32 = 8;
    /// `igb`'s argument, in the test kernels: stop and start the card once,
    /// under the first frame the stack sends.
    pub const RESTART_ONCE: u64 = 2;

    /// The hand-over call from the root task, unbadged, before anything
    /// else: where the virtio structures are in the BAR. Each word is
    /// `offset | length << 32`, of the common configuration, the notify
    /// region and the device configuration; the fourth is the ISR's offset
    /// (`NO_ISR` for none) and the notify multiplier above bit 32.
    pub const CONFIG: u32 = 1;
    pub const NO_ISR: u64 = 0xffff_ffff;
    /// The root task's call (unbadged, as the hand-over is) that asks the
    /// driver to stop when no stack is attached: it answers `OK`, leaves the
    /// device reset and ends. A stack that has ended no longer ends the
    /// driver (`docs/restart-n6.md`); it waits for the next `ATTACH`.
    pub const SHUTDOWN: u32 = 9;
    /// `vnet`'s answer: it has the regions and checked that they fit.
    pub const OK: u32 = 0;
    pub const BAD: u32 = 1;

    /// Ring opcodes (4.4). `RX_POST` names pool 0, `TX` pool 1.
    pub const ATTACH: u32 = 1;
    pub const RX_POST: u32 = 2;
    pub const TX: u32 = 3;
    pub const RX_DONE: u32 = 4;
    pub const TX_DONE: u32 = 5;
    pub const LINK: u32 = 6;
    /// The device is retired: no more frames, no more resets.
    pub const GONE: u32 = 7;
    /// Test build only (`net-crash-test`): `net` passes on a lookup of
    /// `crash-vnet-<s>.test`; the first word is `s`. `vnet` answers nothing.
    #[cfg(feature = "net-crash-test")]
    pub const TEST_CRASH: u32 = 0x7e57;
    /// Ring geometry: at least the RX and TX buffers together, so `vnet`
    /// never waits to post a completion.
    pub const SUBMIT: u32 = 512;
    pub const COMPLETE: u32 = 512;
    /// Pages of the ring memory: header and both rings, 65 984 bytes.
    pub const RING_PAGES: usize = 17;
    /// Pages of each pool: 256 buffers of 2 048 bytes.
    pub const POOL_PAGES: usize = 128;
}

/// The USB controller's driver, `xhci`, and the root task (`docs/design-usb.md`
/// 3.2, 4.2 (2)).
pub mod usb {
    use nacre_usb::bind::PortPath;

    /// `xhci`'s slots, as `root` fills them: the function (with `CONTROL` only),
    /// the BAR, the endpoint the root task's calls arrive on, the notification
    /// `xhci` sleeps on (the message interrupt and the root task's doorbell set
    /// its bits), and the one it signals when the device list has changed.
    pub const FUNCTION: u64 = 0;
    pub const BAR: u64 = 1;
    pub const SERVICE: u64 = 2;
    pub const BELL: u64 = 3;
    pub const CHANGED: u64 = 4;
    /// Signals the same notification as [`CHANGED`], with [`BIT_STUCK`]: the
    /// controller did not halt.
    pub const GIVE_UP: u64 = 5;

    /// In the kernel `full` the root task's program, started again, claims
    /// nothing and supervises `xhci` and its class drivers: this value in the
    /// argument's low byte says so (the network's supervisor has
    /// [`super::net::SUPERVISOR`]), and the BAR's size in pages is above
    /// [`SUPERVISOR_PAGES_SHIFT`]. It is given the function, the BAR and the
    /// console's capability for `KEYS` in these slots.
    pub const SUPERVISOR: u64 = 2;
    pub const SUPERVISOR_PAGES_SHIFT: u32 = 8;
    pub const SUPERVISOR_FUNCTION: u64 = 1;
    pub const SUPERVISOR_BAR: u64 = 2;
    pub const SUPERVISOR_KEYS: u64 = 3;
    /// The stick endpoint, to receive on, in a kernel with `usbread`
    /// (`docs/design-one-kernel.md` 3.2).
    pub const SUPERVISOR_STICK: u64 = 4;
    /// The save endpoint, to receive on, in a kernel with `usbput`
    /// (`docs/design-stick-write.md` 1).
    pub const SUPERVISOR_SAVE: u64 = 5;
    const _: () = assert!((SUPERVISOR_SAVE as usize) < abi::boot::IMAGE_SLOTS);
    /// The link to the network's supervisor, to receive on, where the network
    /// is a USB adapter (`docs/design-one-kernel.md` 10).
    pub const SUPERVISOR_NET_LINK: u64 = 30;
    /// In the supervisor's argument: that link is there.
    pub const SUPERVISOR_NETWORK: u64 = 1 << 62;
    /// The console's capability for the pointer, where a mouse's port is
    /// named. Above the boot images' slots and the budget's.
    pub const SUPERVISOR_MOUSE: u64 = 32;
    const _: () = assert!(SUPERVISOR_MOUSE != abi::BUDGET_SLOT as u64 && SUPERVISOR_MOUSE != abi::PRINT_SLOT as u64);

    /// The console's capability for what the supervisor itself asks and says
    /// of devices (`usbask.rs`), where it has what types. No driver gets it.
    pub const SUPERVISOR_ASK: u64 = 33;
    const _: () = assert!(SUPERVISOR_ASK != abi::BUDGET_SLOT as u64 && SUPERVISOR_ASK != abi::PRINT_SLOT as u64);

    /// The argument is the BAR's size in pages, below this bit; this bit, in
    /// the kernel `usb-restart-test` alone, makes the driver take the
    /// controller for one that does not halt.
    pub const PRETEND_STUCK: u64 = 1 << 32;
    /// In that kernel alone too: the driver spoils every Disable Slot command,
    /// so that the controller refuses it.
    pub const PRETEND_REFUSE: u64 = 1 << 33;
    /// The argument's 28 bits from here: the port path whose keyboard the
    /// owner named (`usb-keyboard=`), as [`PortPath::word`]; 0 for none.
    pub const KEYBOARD_PATH_SHIFT: u32 = 36;
    /// The argument's bit that says that [`NAME_NET`] follows: `xhci` looks
    /// at no port until that call has come, or [`NAME_NET_NS`] have passed, so
    /// that the adapter is not listed before its port is known.
    pub const NET_FOLLOWS: u64 = 1 << 34;
    /// See [`NET_FOLLOWS`].
    pub const NAME_NET_NS: u64 = 2_000_000_000;
    /// `NAME_NET`, unbadged: word 0 is the port path whose network adapter
    /// the owner named (`usb-net=`), as [`PortPath::word`]; 0 for none.
    /// `OK`; `BAD` for no path, and for a call that is not awaited: the
    /// argument had no [`NET_FOLLOWS`], or the ports are already looked at.
    pub const NAME_NET: u32 = 7;
    /// The argument's bit that says that [`NAME_MOUSE`] follows, and that
    /// `xhci` waits for it as it does for [`NAME_NET`]: the argument has no
    /// room for a second port path.
    pub const MOUSE_FOLLOWS: u64 = 1 << 35;
    /// `NAME_MOUSE`, unbadged: word 0 is the port path whose mouse the owner
    /// named (`usb-mouse=`). As [`NAME_NET`].
    pub const NAME_MOUSE: u32 = 8;
    /// `GRANT_HID`, unbadged: the keyboard's port (word 0: 0) or the mouse's
    /// (1) is the port path of word 1 from now on, 0 for none; word 2 is the
    /// one it was, 0 for none. The devices on both are enumerated anew, if the
    /// two differ or the new one is a port. `OK`, or `BAD` for words that name
    /// neither. The root task alone sends it, by the rule of
    /// `nacre_usb::ask`.
    pub const GRANT_HID: u32 = 9;

    /// The argument is the BAR's size in pages.
    ///
    /// The bits of `BELL`: the controller's message, and "a call follows".
    pub const BIT_INTERRUPT: u64 = 1;
    pub const BIT_CALL: u64 = 2;
    /// The bits of `CHANGED`, as the root task sees it: the list changed, and
    /// the driver ended.
    pub const BIT_CHANGED: u64 = 1;
    pub const BIT_ENDED: u64 = 2;
    /// The controller did not halt within 100 ms: it is not to be given to
    /// another driver (design 6.3).
    pub const BIT_STUCK: u64 = 4;
    /// The root task's own: a `usbdisk` ended, and its test's client says
    /// something.
    pub const BIT_DISK: u64 = 8;
    /// `usbread` cannot read its volume. (16 is `usbkbd`'s end, `usbsupervise`.)
    pub const BIT_UNREADABLE: u64 = 32;
    /// `usbread` makes way for `usbput`, or `usbput` is done
    /// (`docs/design-stick-write.md`).
    pub const BIT_SWITCH: u64 = 256;
    /// `usbread` classified the stick and wrote its report (`wiring::REPORT`): one Pearl partition and where, or NOT_PEARL. For a Pearl partition the root task
    /// has it served by a file service in `usbread`'s place; for anything else it gives up what only a Pearl stick needs.
    pub const BIT_PEARL: u64 = 512;
    /// Test only: `usbread` asks for its `usbdisk` to be ended.
    pub const BIT_TEST: u64 = 64;
    /// The same for `xhci`.
    pub const BIT_TEST_XHCI: u64 = 128;

    /// `LIST`, unbadged: word 0 is the record wanted, from 0. The answer is
    /// `OK` with a [`Record`], or `END` with only the list's sequence number
    /// (word 2) and, in word 0, the controller's ports that are turned off
    /// (bit `p - 1` for port `p`, the first 64) when there is no such record. An `xhci`
    /// that is about to end because slots could not be disabled says those
    /// devices' ports in word 1, in the same way. Word 3 is the port whose
    /// device is being listed or waits to be, or 0.
    pub const LIST: u32 = 1;
    /// `STATS`, unbadged: answered `OK` with what `xhci` has done since it
    /// started: word 0 the times it woke, word 1 the nanoseconds it was
    /// awake, word 2 the DMA faults the kernel has counted for the function,
    /// word 3 the log lines it left out.
    pub const STATS: u32 = 2;
    /// `BIND`, unbadged (only the root task has that): word 0 is the badge
    /// the class driver will call with, not 0 and not in use; word 1 the port
    /// in bits 0 to 31, as [`Record::place`] names it, and the device's
    /// generation above bit 32; word 2 the interface. `OK` with the session's place `n` in word 0: the root task
    /// gives the class driver a doorbell that signals [`doorbell_bit`]`(n)`.
    /// `BAD` for no such grant or a badge in use, `FULL` for no place,
    /// `GONE` for a device that is not there.
    pub const BIND: u32 = 3;
    /// `UNBIND`, unbadged: word 0 is the badge. The session is closed and its
    /// place freed once the controller is done with its memory: `OK` when
    /// that is so, `AGAIN` until then.
    pub const UNBIND: u32 = 4;
    /// `PORT_OFF`, unbadged: word 0 is the port, as [`Record::place`] names
    /// it: a controller's port is its number. Its device goes, and the
    /// port stays off until a new connection after it has been empty for a
    /// few seconds. `OK`, or `BAD` for no such port.
    pub const PORT_OFF: u32 = 6;
    /// `ABOUT`, unbadged: answered `OK` with what differs between
    /// controllers, in the words of `nacre_usb::about::About`, which the root
    /// task checks. Only the builds that report answer it.
    pub const ABOUT: u32 = 16;
    /// Only the kernel `usb-restart-test` answers it, by never answering
    /// anything again: a hang, for the root task to notice.
    pub const HANG: u32 = 100;
    /// Only that kernel answers it, `OK`: `xhci` takes its rings away from the
    /// controller, whose next look at them is a DMA fault, and ends.
    pub const FAULT: u32 = 101;

    /// `ATTACH`, on the badge `BIND` named, after a signal of the doorbell:
    /// words 0 to 2 are [`RING_PAGES`], [`POOL_PAGES`] and [`POOL_PAGES`],
    /// and the capabilities are the ring's memory (laid out by the caller with
    /// `ring::init`, [`SUBMIT`] and [`COMPLETE`]) and a signal of the caller's
    /// own notification. The pools are `xhci`'s own memory, so that a class
    /// driver cannot take from under the controller what a transfer is writing:
    /// the answer lends the one the device writes (to be read) and the one it
    /// reads, which the caller maps.
    /// `OK`: word 0 is the interface, the bulk in address, the bulk out
    /// address (for a keyboard: its interrupt endpoint's and 0) and the speed
    /// (as in [`Record`]), a byte each, and in bits 32 to 39 the value of the
    /// configuration that is set; word 1 the two
    /// packet sizes, 16 bits each; the capabilities are the two pools.
    /// `AGAIN`: the grant was used before (the device is being reset and will
    /// come under a new generation) or another session of the device is open:
    /// bind again later. `GONE`: the device left. `FULL`: no memory for the
    /// pools yet. `BAD`: refused.
    pub const ATTACH: u32 = 5;

    pub const OK: u32 = 0;
    pub const END: u32 = 1;
    pub const BAD: u32 = 2;
    pub const AGAIN: u32 = 3;
    pub const GONE: u32 = 4;
    pub const FULL: u32 = 5;

    /// Sessions `xhci` serves at once. The design (6.2) hoped for 4; a program
    /// had 32 capability places when this was set (64 since ABI 4.5), and a
    /// session takes 4 of them.
    pub const SESSIONS: usize = 3;
    /// The least limit of a `CLEAR`: one that does not end in its limit resets
    /// the device, so the last moment of a caller's budget is not its limit.
    pub const CLEAR_LEAST_NS: u64 = 3_000_000_000;
    /// The bit of `BELL` that the class driver of place `n` signals: a call
    /// follows, or its ring has something.
    pub const fn doorbell_bit(n: usize) -> u64 {
        1 << (8 + n)
    }
    /// The bit of `BELL` for the unmap notice of place `n`'s memory.
    pub const fn unmapped_bit(n: usize) -> u64 {
        1 << (16 + n)
    }

    /// The pipe session's ring (4.2 (1)).
    pub const SUBMIT: u32 = 32;
    pub const COMPLETE: u32 = 64;
    /// Pages of the ring memory: header and both rings, 6 592 bytes.
    pub const RING_PAGES: usize = 2;
    /// Pages of each pool: 128 KiB. Pool 0 is written by the device, pool 1
    /// only read.
    pub const POOL_PAGES: usize = 32;
    pub const POOL_BYTES: usize = POOL_PAGES * 4096;
    /// Requests of one session that may be unanswered.
    pub const OUTSTANDING: usize = 16;
    /// The longest time limit a request may have.
    pub const LIMIT_MOST_NS: u64 = 30_000_000_000;

    /// Ring opcodes. Every request is answered by one `DONE` with its tag,
    /// the status in `flags` ([`status`]) and the bytes moved in `length`.
    /// Inline words: `CONTROL`: the setup packet, the time limit in ns; its
    /// data is at `pool`, `offset` (pool 0 for a request that reads). `IN`,
    /// `OUT`: the endpoint address, the time limit; `pool` 0 and 1.
    /// `CANCEL`: the endpoint, 0 for the control transfers. `CLEAR`: the
    /// endpoint, the time limit. A limit is at least 1 ms and at most
    /// [`LIMIT_MOST_NS`]; an `IN` with a limit of 0 has none. A `CLEAR`, or a cancel of a late `CONTROL`, that
    /// does not end in time resets the device and ends the session.
    pub const CONTROL: u32 = 1;
    pub const IN: u32 = 2;
    pub const OUT: u32 = 3;
    pub const CANCEL: u32 = 4;
    pub const CLEAR: u32 = 5;
    pub const DONE: u32 = 6;
    /// Not a request: `xhci` answers an opcode it does not know at once, with
    /// `REFUSED` and without touching the device. A class driver asks it to
    /// learn that `xhci` still serves its ring.
    pub const PING: u32 = 8;
    /// Restart test, built with `usb-crash-test`: `xhci` does nothing more, or,
    /// with `inline[0]` 1, ends; with 2, makes DMA faults.
    pub const HANG_NOW: u32 = 9;
    /// The device left or the session ended. Nothing follows.
    pub const GONE_NOW: u32 = 7;

    /// The `flags` of a `DONE`.
    pub mod status {
        pub const OK: u32 = 0;
        /// An endpoint stays halted until a `CLEAR`.
        pub const STALL: u32 = 1;
        pub const BABBLE: u32 = 2;
        pub const TRANSACTION: u32 = 3;
        pub const FAILED: u32 = 4;
        pub const CANCELLED: u32 = 5;
        /// The limit passed and the controller has stopped the transfer.
        pub const TIMEOUT: u32 = 6;
        pub const GONE: u32 = 7;
        pub const LOST: u32 = 8;
        /// Not of this grant, not allowed, or outside its pool.
        pub const REFUSED: u32 = 9;
        /// Too many unanswered, or the endpoint is being worked on.
        pub const BUSY: u32 = 10;
        /// The endpoint is halted: nothing was sent.
        pub const HALTED: u32 = 11;
    }

    /// `usbdisk`'s slots, as `root` fills them: the endpoint of its block
    /// service, `xhci`'s endpoint badged for this session, the doorbell and
    /// where it reports. The argument is the interface.
    pub mod disk {
        pub const BLOCK: u64 = 0;
        pub const XHCI: u64 = 1;
        pub const DOORBELL: u64 = 2;
        pub const REPORT: u64 = 3;
        /// A notification it signals at least once a second while it runs: a
        /// `usbdisk` that does not is hung.
        pub const ALIVE: u64 = 4;
        /// The argument is the interface, below this bit; this bit, in the
        /// kernel `usb-restart-test` alone, makes the driver hang after it
        /// has served some reads.
        pub const HANG_LATER: u64 = 1 << 16;
        /// Its report, one call: `READY` (words: blocks, block size), `AGAIN`
        /// (bind again later), `FAILED` (word 0: which step), `EMPTY` (no
        /// medium: the driver stays, asks the drive now and then, and reports
        /// again when there is one).
        pub const READY: u32 = 1;
        pub const AGAIN: u32 = 2;
        pub const FAILED: u32 = 3;
        pub const EMPTY: u32 = 4;
    }

    /// `usbkbd`'s slots, as `root` fills them: the console, through the one
    /// badge that may send it `KEYS` and may ask nothing else, `xhci`'s
    /// endpoint badged for this session, the doorbell, where it reports and
    /// where it says that it is alive. The argument is the interface. Its
    /// report is [`disk::READY`], [`disk::AGAIN`] or [`disk::FAILED`].
    /// **`usbmouse` has the same slots**, with the badge that may send the
    /// console `POINTER` and nothing else in the console's place.
    pub mod keyboard {
        pub const CONSOLE: u64 = 0;
        pub const XHCI: u64 = 1;
        pub const DOORBELL: u64 = 2;
        pub const REPORT: u64 = 3;
        pub const ALIVE: u64 = 4;
    }

    /// A place's number ([`Record::place`]) as it is written.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct At(pub u32);

    impl core::fmt::Display for At {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            match PortPath::from_word(self.0) {
                Some(path) => path.fmt(f),
                None => write!(f, "{}", self.0),
            }
        }
    }

    /// `usbnet`'s slots, as the root task is to fill them: `xhci`'s endpoint
    /// badged for this session, the doorbell, the endpoint `net`'s `ATTACH`
    /// (and a `SHUTDOWN`) arrives on, which is where the other network drivers
    /// have it, where it reports and where it says that it is alive. The
    /// argument is the interface. Its report is [`disk::READY`],
    /// [`disk::AGAIN`] or [`disk::FAILED`].
    pub mod adapter {
        pub const XHCI: u64 = 0;
        pub const DOORBELL: u64 = 1;
        pub const SERVICE: u64 = crate::link::vnet::SERVICE;
        pub const REPORT: u64 = 3;
        pub const ALIVE: u64 = 4;
    }

    /// What became of an interface.
    pub mod verdict {
        /// The device has no configuration or no interface.
        pub const NONE: u8 = 0;
        pub const STORAGE: u8 = 1;
        pub const KEYBOARD: u8 = 2;
        pub const ECM: u8 = 3;
        pub const NCM: u8 = 4;
        pub const HUB: u8 = 5;
        /// Listed, no driver: nothing serves it.
        pub const NOT_SERVED: u8 = 6;
        /// Listed: a keyboard or adapter on a port the owner did not name.
        pub const PORT_NOT_NAMED: u8 = 7;
        /// Listed: the device already has a bound function of this kind.
        pub const SECOND: u8 = 8;
        /// The data interface of a bound network adapter.
        pub const PART: u8 = 9;
        /// Listed: storage on the port named for a network adapter.
        pub const ADAPTERS_PORT: u8 = 10;
        pub const MOUSE: u8 = 11;
        /// Listed: a keyboard, and a mouse, on a port that is not named, which
        /// the root task may still be told to use.
        pub const UNNAMED_KEYBOARD: u8 = 12;
        pub const UNNAMED_MOUSE: u8 = 13;
        /// Listed: a network adapter on a port that is not named.
        pub const UNNAMED_ECM: u8 = 14;
        pub const UNNAMED_NCM: u8 = 15;
    }

    /// The shell's `usb`, asked of the USB supervisor on the stick endpoint
    /// (badge 0): the word is the number of a record of its list, from 0; the
    /// answer is [`PORT_RECORD`] with that [`Record`]'s words, or
    /// [`PORT_END`] past the last. It reads the list that is kept and changes
    /// nothing. The number is apart from `nacre_stick`'s on the endpoint.
    pub const PORT_ASK: u32 = 17;
    pub const PORT_RECORD: u32 = 0;
    /// Apart from every status the endpoint answers with.
    pub const PORT_END: u32 = 256;

    /// One interface of one device. The device's class triple is given, not
    /// the interface's, which the crate `nacre-xhci` does not keep.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Record {
        /// The controller's port the device is on or below.
        pub port: u8,
        /// The ports of the hubs from there, four bits each, nearest first; 0
        /// for a device on the port itself.
        pub route: u32,
        pub interface: u8,
        /// 1 low, 2 full, 3 high, 4 SuperSpeed.
        pub speed: u8,
        pub verdict: u8,
        /// Never used twice.
        pub generation: u32,
        pub vendor: u16,
        pub product: u16,
        pub class: [u8; 3],
        pub configuration: u8,
        /// Changes when the list does.
        pub sequence: u64,
        /// Descriptor faults of the device.
        pub faults: u16,
        /// The connections of its place since the controller's driver started
        /// (28 bits): a device under a new generation on the same one was
        /// reset, not taken out.
        pub connection: u32,
    }

    impl Record {
        /// Where the device is, as one number: `port` for a controller's port,
        /// with the route above it behind a hub ([`PortPath::word`]).
        pub fn place(&self) -> u32 {
            u32::from(self.port) | self.route << 8
        }

        /// Where the device is, as it is written: `2`, `2.1.4`.
        pub fn path(&self) -> At {
            At(self.place())
        }

        pub fn words(&self) -> [u64; 4] {
            let [a, b, c] = self.class.map(u64::from);
            [
                u64::from(self.port)
                    | u64::from(self.interface) << 8
                    | u64::from(self.speed) << 16
                    | u64::from(self.verdict) << 24
                    | u64::from(self.generation) << 32,
                u64::from(self.vendor)
                    | u64::from(self.product) << 16
                    | a << 32
                    | b << 40
                    | c << 48
                    | u64::from(self.configuration) << 56,
                self.sequence,
                u64::from(self.faults)
                    | u64::from(self.connection & 0x0fff_ffff) << 16
                    | u64::from(self.route & 0x000f_ffff) << 44,
            ]
        }

        pub fn from_words(w: [u64; 4]) -> Record {
            Record {
                port: w[0] as u8,
                interface: (w[0] >> 8) as u8,
                speed: (w[0] >> 16) as u8,
                verdict: (w[0] >> 24) as u8,
                generation: (w[0] >> 32) as u32,
                vendor: w[1] as u16,
                product: (w[1] >> 16) as u16,
                class: [(w[1] >> 32) as u8, (w[1] >> 40) as u8, (w[1] >> 48) as u8],
                configuration: (w[1] >> 56) as u8,
                sequence: w[2],
                faults: w[3] as u16,
                connection: (w[3] >> 16) as u32 & 0x0fff_ffff,
                route: (w[3] >> 44) as u32,
            }
        }
    }
}
