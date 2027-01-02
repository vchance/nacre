//! The crate against QEMU's two xHCI controllers, with no guest: this test
//! reads and writes the machine through QEMU's qtest socket, the machine's own
//! processor halts at its first instruction ([`HALT`]), and devices are
//! plugged and pulled through the monitor. Time is real: the accelerator that
//! would let the test set the clock (`-accel qtest`) is not in Ubuntu's QEMU.
//! Not run by `cargo test` alone:
//!
//! ```text
//! cargo test -p nacre-xhci --test qemu -- --ignored --nocapture
//! ```
//!
//! It needs `qemu-system-x86_64` (or `QEMU_SYSTEM_X86_64` naming one), tried
//! with 11.2; runs in seconds once built; and gives up after [`LIMIT`].
//!
//! The bus tests enumerate a stick, a keyboard and a network adapter, at
//! SuperSpeed and at high speed, and use them.
//!
//! What QEMU's models do not have is in the crate's own tests (`src/fake.rs`):
//! the hand-off from the firmware, scratchpads, 64-byte contexts and a
//! controller that is slow or never ready.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command as Process, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use nacre_usb::bind::{Kind, Named, PortPath};
use nacre_usb::request::Setup;
use nacre_xhci::ring::{COMMAND_TRBS, EVENT_TRBS, MAX_COMMANDS};
use nacre_xhci::*;

/// One controller's whole test, in real time.
const LIMIT: Duration = Duration::from_secs(90);

/// Where things are put in the guest's physical space.
const BAR: u64 = 0xe000_0000;
const BAR_BYTES: usize = 0x4000;
const MEMORY: u64 = 0x10_0000;
const MESSAGE: u64 = 0x40_0000;
const DATA: u32 = 0xabcd;
/// The controller's function: device 3.
const FUNCTION: u32 = 3 << 3;

/// What the processor finds at its reset vector, 16 bytes before the end of
/// the firmware: `cli; hlt; jmp` back to the `hlt`.
const HALT: [u8; 4] = [0xfa, 0xf4, 0xeb, 0xfd];

const PROMPT: &[u8] = b"(qemu) ";

/// QEMU, its two sockets and when it was started. Dropping it kills it.
struct Machine {
    child: Child,
    dir: PathBuf,
    lines: BufReader<UnixStream>,
    commands: UnixStream,
    monitor: UnixStream,
    began: Instant,
    /// Where the doorbells are, once known.
    doorbells: u64,
    /// Doorbell writes still to be thrown away, to make a command that is
    /// never run.
    swallow: u32,
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn number(text: &str) -> u64 {
    let parsed = match text.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => text.parse(),
    };
    parsed.unwrap_or_else(|_| panic!("not a number: {text}"))
}

impl Machine {
    fn start(model: &str) -> Self {
        // There from the start: one device on each bus.
        let devices = [
            "-device",
            "usb-storage,id=stick,drive=disk,bus=xhci.0,port=1",
            "-device",
            "usb-kbd,id=kbd,bus=xhci.0,port=2",
        ];
        Machine::start_with(model, "u2", "", &devices, &vec![0; 1 << 20])
    }

    /// QEMU with the controller `model` with `options`, a drive `disk` that
    /// holds `image`, and `devices`.
    fn start_with(model: &str, name: &str, options: &str, devices: &[&str], image: &[u8]) -> Self {
        // Short names: a socket's path holds about a hundred bytes.
        let dir = std::env::temp_dir().join(format!(
            "xhci-{}-{}-{name}",
            std::process::id(),
            &model[..3]
        ));
        std::fs::create_dir(&dir).expect("a new directory");
        let [control, hmp, stick, firmware] =
            ["q", "m", "stick", "halt"].map(|name| dir.join(name));
        let mut rom = vec![0xf4; 0x1_0000];
        rom[0xfff0..0xfff4].copy_from_slice(&HALT);
        std::fs::write(&firmware, rom).expect("the firmware");
        std::fs::write(&stick, image).expect("the stick");
        let qemu =
            std::env::var("QEMU_SYSTEM_X86_64").unwrap_or_else(|_| "qemu-system-x86_64".into());
        let mut child = Process::new(&qemu)
            .args([
                "-M",
                "q35",
                "-m",
                "128M",
                "-accel",
                "tcg",
                "-display",
                "none",
                "-nodefaults",
            ])
            .arg("-bios")
            .arg(&firmware)
            .arg("-qtest")
            .arg(format!("unix:{},server=on,wait=off", control.display()))
            .args(["-qtest-log", "none", "-monitor"])
            .arg(format!("unix:{},server=on,wait=off", hmp.display()))
            .args(["-device", &format!("{model},id=xhci,addr=3{options}")])
            .arg("-drive")
            .arg(format!(
                "if=none,id=disk,format=raw,file={}",
                stick.display()
            ))
            .args(devices)
            .stdin(Stdio::null())
            .spawn()
            .unwrap_or_else(|error| panic!("{qemu}: {error}"));
        let connected = Instant::now() + Duration::from_secs(20);
        let mut connect = |path: &PathBuf| loop {
            if let Ok(stream) = UnixStream::connect(path) {
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .expect("timeout");
                stream
                    .set_write_timeout(Some(Duration::from_secs(10)))
                    .expect("timeout");
                break stream;
            }
            if Instant::now() > connected || child.try_wait().expect("QEMU").is_some() {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_dir_all(&dir);
                panic!("{qemu} did not open its sockets");
            }
            sleep(Duration::from_millis(10));
        };
        let commands = connect(&control);
        let monitor = connect(&hmp);
        let lines = BufReader::new(commands.try_clone().expect("a second handle"));
        let mut machine = Machine {
            child,
            dir,
            lines,
            commands,
            monitor,
            began: Instant::now(),
            doorbells: 0,
            swallow: 0,
        };
        machine.until_prompt();
        machine
    }

    fn check_time(&self) {
        assert!(self.began.elapsed() < LIMIT, "over {LIMIT:?}");
    }

    /// Says how far the test has come, for a run that fails or hangs.
    fn phase(&self, name: &str) {
        println!("{:>7.2?} {name}", self.began.elapsed());
    }

    /// One qtest command and what follows `OK` in its answer.
    fn command(&mut self, command: &str) -> String {
        self.check_time();
        writeln!(self.commands, "{command}").expect("QEMU is gone");
        loop {
            let mut line = String::new();
            assert!(
                self.lines
                    .read_line(&mut line)
                    .expect("QEMU does not answer")
                    > 0,
                "QEMU is gone"
            );
            if let Some(rest) = line.strip_prefix("OK") {
                return rest.trim().to_string();
            }
            assert!(line.starts_with("IRQ"), "{command}: {line}");
        }
    }

    fn until_prompt(&mut self) -> String {
        let mut said = Vec::new();
        let mut part = [0; 256];
        while !said.ends_with(PROMPT) {
            self.check_time();
            let length = self.monitor.read(&mut part).expect("the monitor");
            assert!(length > 0, "QEMU is gone");
            said.extend(&part[..length]);
        }
        String::from_utf8_lossy(&said).into_owned()
    }

    fn monitor(&mut self, command: &str) {
        writeln!(self.monitor, "{command}").expect("QEMU is gone");
        let said = self.until_prompt();
        assert!(!said.contains("Error"), "{command}: {said}");
    }

    /// Plugs the stick in again after it was pulled. Pulling it took its drive
    /// with it, but QEMU lets go of the image a little later: until then the
    /// new drive is refused for the old one's lock, and it is asked again.
    fn plug_stick_again(&mut self) {
        let image = self.dir.join("stick");
        self.monitor(&format!(
            "drive_add 0 if=none,id=disk2,format=raw,file={}",
            image.display()
        ));
        let command = "device_add usb-storage,id=stick,drive=disk2,bus=xhci.0,port=1";
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            writeln!(self.monitor, "{command}").expect("QEMU is gone");
            let said = self.until_prompt();
            if !said.contains("Error") {
                return;
            }
            let held = said.contains("Failed to get") && said.contains("lock");
            assert!(held && Instant::now() < until, "{command}: {said}");
            sleep(Duration::from_millis(20));
        }
    }

    fn readl(&mut self, address: u64) -> u32 {
        number(&self.command(&format!("readl {address:#x}"))) as u32
    }

    fn writel(&mut self, address: u64, value: u32) {
        self.command(&format!("writel {address:#x} {value:#x}"));
    }

    fn config_read(&mut self, register: u32) -> u32 {
        self.command(&format!(
            "outl 0xcf8 {:#x}",
            0x8000_0000 | FUNCTION << 8 | register
        ));
        number(&self.command("inl 0xcfc")) as u32
    }

    fn config_write(&mut self, register: u32, value: u32) {
        self.command(&format!(
            "outl 0xcf8 {:#x}",
            0x8000_0000 | FUNCTION << 8 | register
        ));
        self.command(&format!("outl 0xcfc {value:#x}"));
    }

    /// Places the BAR, allows memory and bus mastering, and sets MSI-X entry 0
    /// to write [`DATA`] to [`MESSAGE`].
    fn configure(&mut self, id: u32) {
        assert_eq!(self.config_read(0), id);
        for (register, value) in [(0x10, BAR as u32), (0x14, 0), (4, 6)] {
            self.config_write(register, value);
        }
        let mut capability = self.config_read(0x34) & 0xff;
        while capability != 0 {
            let header = self.config_read(capability);
            if header & 0xff == 0x11 {
                let table = self.config_read(capability + 4);
                assert_eq!(table & 7, 0, "the table is in BAR 0");
                for (word, value) in [MESSAGE as u32, 0, DATA, 0].into_iter().enumerate() {
                    self.writel(BAR + u64::from(table) + 4 * word as u64, value);
                }
                self.config_write(capability, header | 1 << 31);
                return;
            }
            capability = header >> 8 & 0xff;
        }
        panic!("no MSI-X");
    }

    /// Whether a message has come since the last call. The controller holds
    /// them apart by 125 µs, so time passes first.
    fn message(&mut self) -> bool {
        sleep(Duration::from_millis(1));
        let value = self.readl(MESSAGE);
        self.writel(MESSAGE, 0);
        value == DATA
    }
}

impl Hw for Machine {
    fn read32(&mut self, offset: usize) -> u32 {
        assert!(offset < BAR_BYTES && offset % 4 == 0);
        self.readl(BAR + offset as u64)
    }

    fn write32(&mut self, offset: usize, value: u32) {
        assert!(offset < BAR_BYTES && offset % 4 == 0);
        if BAR + offset as u64 == self.doorbells && self.swallow > 0 {
            self.swallow -= 1;
            return;
        }
        self.writel(BAR + offset as u64, value);
    }

    fn write64(&mut self, offset: usize, value: u64) {
        assert!(offset < BAR_BYTES && offset % 8 == 0);
        self.command(&format!("writeq {:#x} {value:#x}", BAR + offset as u64));
    }

    fn write8(&mut self, offset: usize, value: u8) {
        self.command(&format!("writeb {:#x} {value:#x}", BAR + offset as u64));
    }

    fn load(&mut self, at: usize) -> u32 {
        assert!(at < BUS_MEMORY_BYTES);
        self.readl(MEMORY + at as u64)
    }

    fn store(&mut self, at: usize, value: u32) {
        assert!(at < BUS_MEMORY_BYTES);
        self.writel(MEMORY + at as u64, value);
    }

    fn scratchpad(&mut self, _page: u16) -> u64 {
        panic!("QEMU's models ask for none")
    }

    // The qtest socket takes one command after the other.
    fn release(&mut self) {}
    fn acquire(&mut self) {}

    fn now(&mut self) -> u64 {
        self.began.elapsed().as_nanos() as u64
    }

    fn idle(&mut self, deadline: u64, _turn: u32) {
        let ns = deadline.saturating_sub(self.now()).min(1_000_000);
        self.check_time();
        sleep(Duration::from_nanos(ns));
    }
}

/// Where the operational registers are.
fn caps_length(m: &mut Machine) -> usize {
    (m.read32(regs::CAPLENGTH) & 0xff) as usize
}

fn poll(m: &mut Machine, controller: &mut Controller, events: &mut Vec<Event>) {
    while controller
        .poll(m, |event| events.push(event))
        .expect("the controller died")
    {
        m.check_time();
    }
}

/// Polls until `count` events have come, for 5 s at most.
fn collect(m: &mut Machine, controller: &mut Controller, count: usize) -> Vec<Event> {
    let until = Instant::now() + Duration::from_secs(5);
    let mut events = Vec::new();
    loop {
        poll(m, controller, &mut events);
        if events.len() >= count {
            return events;
        }
        assert!(Instant::now() < until, "only {events:?}");
        sleep(Duration::from_millis(2));
    }
}

fn done(event: &Event) -> (Ticket, Outcome) {
    match *event {
        Event::Command {
            ticket, outcome, ..
        } => (ticket, outcome),
        _ => panic!("not a completion: {event:?}"),
    }
}

/// One command and how it ended.
fn command(m: &mut Machine, controller: &mut Controller, command: Command) -> Outcome {
    let ticket = controller.submit(m, command).expect("submit");
    let events = collect(m, controller, 1);
    assert_eq!(events.len(), 1, "{events:?}");
    let (answered, outcome) = done(&events[0]);
    assert_eq!(answered, ticket);
    outcome
}

const NO_OP_DONE: Outcome = Outcome::Done {
    code: code::SUCCESS,
    slot: 0,
};

/// Sends `count` No Ops, `batch` at a time.
fn no_ops(m: &mut Machine, controller: &mut Controller, count: usize, batch: usize) {
    let mut sent = 0;
    while sent < count {
        let tickets: Vec<_> = (0..batch.min(count - sent))
            .map(|_| controller.submit(m, Command::NoOp).expect("room"))
            .collect();
        sent += tickets.len();
        let events = collect(m, controller, tickets.len());
        let answered: Vec<_> = events.iter().map(done).collect();
        let want: Vec<_> = tickets.iter().map(|&ticket| (ticket, NO_OP_DONE)).collect();
        assert_eq!(answered, want);
    }
}

/// The hand-off, halt, reset and start, whatever state the controller is in.
fn bring_up(m: &mut Machine, caps: &Caps) -> Controller {
    assert_eq!(
        hand_off(m, caps),
        Ok(HandOff::None),
        "no Legacy Support here"
    );
    let halted = halt(m, caps).expect("halt");
    let reset = reset(m, caps, halted).expect("reset");
    start(m, caps, reset, MEMORY, 16).expect("start")
}

/// The first look: the stick is announced and enabled, the keyboard announced
/// and, once reset, enabled. Returns their two ports.
fn find(m: &mut Machine, caps: &Caps, controller: &mut Controller) -> (u8, u8) {
    let events = collect(m, controller, 3);
    let ports: Vec<PortEvent> = events
        .iter()
        .map(|event| match *event {
            Event::Port(port) => port,
            _ => panic!("{event:?}"),
        })
        .collect();
    let at = |usb| {
        ports
            .iter()
            .find_map(|event| match *event {
                PortEvent::Connected { port, usb: found, .. } if found == usb => Some(port),
                _ => None,
            })
            .unwrap_or_else(|| panic!("nothing on {usb:?}: {ports:?}"))
    };
    let (keyboard, stick) = (at(Usb::Two), at(Usb::Three));
    assert_eq!(ports.len(), 3, "{ports:?}");
    assert!(
        ports.iter().any(|event| matches!(*event,
            PortEvent::Enabled { port, speed: Speed::Super, .. } if port == stick)),
        "{ports:?}"
    );
    assert_eq!(caps.protocol(stick).map(|p| p.usb), Some(Usb::Three));
    assert!(
        controller
            .port(m, keyboard)
            .is_some_and(|port| port.connected && !port.enabled)
    );
    assert!(controller.reset_port(m, keyboard));
    let events = collect(m, controller, 1);
    match events[..] {
        [
            Event::Port(PortEvent::Enabled {
                port,
                speed,
                speed_id,
            }),
        ] => {
            assert_eq!(port, keyboard);
            println!("the keyboard: {speed:?} ({speed_id})");
            assert!(matches!(speed, Speed::Full | Speed::High));
        }
        _ => panic!("{events:?}"),
    }
    (keyboard, stick)
}

fn against(model: &str, id: u32) {
    let mut machine = Machine::start(model);
    let m = &mut machine;
    m.configure(id);
    m.phase(model);
    let caps = probe(m, BAR_BYTES).expect("probe");
    println!("{caps:?}");
    assert_eq!(
        (caps.max_ports, caps.scratchpads, caps.context_bytes),
        (8, 0, 32)
    );
    assert!(caps.addresses_64 && !caps.has_legacy_support() && caps.max_slots >= 16);
    m.doorbells = BAR + u64::from(m.readl(BAR + 0x14) & !3);
    let mut controller = bring_up(m, &caps);

    m.phase("first look");
    let (keyboard, stick) = find(m, &caps, &mut controller);

    m.phase("interrupt");
    m.message();
    assert_eq!(command(m, &mut controller, Command::NoOp), NO_OP_DONE);
    assert!(m.message(), "a completion sends the message");
    assert!(!m.message(), "once");
    assert_eq!(command(m, &mut controller, Command::NoOp), NO_OP_DONE);
    assert!(m.message(), "and the next one again");

    m.phase("rings past their ends");
    let count = 2 * EVENT_TRBS + 300;
    assert!(count > 8 * COMMAND_TRBS);
    no_ops(m, &mut controller, count, 61);

    m.phase("a full command ring");
    let tickets: Vec<_> = (0..MAX_COMMANDS)
        .map(|_| controller.submit(m, Command::NoOp).expect("room"))
        .collect();
    assert_eq!(controller.submit(m, Command::NoOp), Err(SubmitError::Full));
    let events = collect(m, &mut controller, MAX_COMMANDS);
    assert_eq!(
        events.iter().map(|event| done(event).0).collect::<Vec<_>>(),
        tickets
    );
    no_ops(m, &mut controller, 3, 3);

    m.phase("slots");
    let slot_type = caps.protocol(stick).expect("a protocol").slot_type;
    let enable = Command::EnableSlot { slot_type };
    for slot in 1..=16 {
        let outcome = command(m, &mut controller, enable);
        assert_eq!(
            outcome,
            Outcome::Done {
                code: code::SUCCESS,
                slot
            }
        );
    }
    // QEMU's model gives out more than were enabled: the driver does not take
    // such a slot.
    let past = command(m, &mut controller, enable);
    println!("a 17th slot: {past:?}");
    assert!(matches!(
        past,
        Outcome::Nonsense { slot: 17 }
            | Outcome::Done {
                code: code::NO_SLOTS,
                ..
            }
    ));
    for slot in 1..=16 {
        let outcome = command(m, &mut controller, Command::DisableSlot { slot });
        assert_eq!(
            outcome,
            Outcome::Done {
                code: code::SUCCESS,
                slot
            }
        );
    }
    let outcome = command(m, &mut controller, Command::DisableSlot { slot: 5 });
    assert_eq!(
        outcome,
        Outcome::Done {
            code: code::SLOT_NOT_ENABLED,
            slot: 5
        }
    );

    m.phase("a command that is never run");
    // QEMU's models never set "command ring running", so there is nothing to
    // abort: the controller is given up and reset. The abort itself is tested
    // against the fake.
    m.swallow = 1;
    let unrun = controller.submit(m, Command::NoOp).expect("submit");
    let crcr = caps_length(m) + regs::CRCR;
    assert_eq!(
        m.read32(crcr) & regs::CRCR_CRR,
        0,
        "QEMU sets it now: test the abort"
    );
    let began = Instant::now();
    let dead = loop {
        match controller.poll(m, |event| panic!("{event:?}")) {
            Ok(_) => sleep(Duration::from_millis(5)),
            Err(dead) => break dead,
        }
        m.check_time();
    };
    assert_eq!(dead, Dead::AbortFailed);
    assert!(
        began.elapsed() >= Duration::from_millis(5900),
        "{:?}",
        began.elapsed()
    );
    let mut lost = Vec::new();
    controller.abandon(|event| lost.push(event));
    assert_eq!(
        lost.iter().map(done).collect::<Vec<_>>(),
        [(unrun, Outcome::Lost)]
    );
    let mut controller = bring_up(m, &caps);
    assert_eq!(find(m, &caps, &mut controller), (keyboard, stick));
    no_ops(m, &mut controller, 600, 50);

    m.phase("plug");
    m.monitor("device_add usb-mouse,id=hot,bus=xhci.0,port=3");
    let events = collect(m, &mut controller, 1);
    let Event::Port(PortEvent::Connected {
        port: hot,
        usb: Usb::Two,
        ..
    }) = events[0]
    else {
        panic!("{events:?}");
    };
    assert!(hot != keyboard && controller.reset_port(m, hot));
    let events = collect(m, &mut controller, 1);
    assert!(
        matches!(events[..], [Event::Port(PortEvent::Enabled { port, .. })] if port == hot),
        "{events:?}"
    );

    m.phase("pull");
    for (name, port) in [("hot", hot), ("stick", stick), ("kbd", keyboard)] {
        m.monitor(&format!("device_del {name}"));
        let events = collect(m, &mut controller, 1);
        assert_eq!(events, [Event::Port(PortEvent::Disconnected { port })]);
    }
    m.phase("plug again");
    // Pulling the stick took its drive with it.
    m.plug_stick_again();
    m.monitor("device_add usb-kbd,id=kbd,bus=xhci.0,port=2");
    assert_eq!(find(m, &caps, &mut controller), (keyboard, stick));

    m.phase("restart while running");
    // As after a driver that was killed: nothing is stopped first.
    command(m, &mut controller, enable);
    m.swallow = 1;
    let pending = controller.submit(m, Command::NoOp).expect("submit");
    let mut lost = Vec::new();
    controller.abandon(|event| lost.push(event));
    assert_eq!(
        lost.iter().map(done).collect::<Vec<_>>(),
        [(pending, Outcome::Lost)]
    );
    let mut controller = bring_up(m, &caps);
    assert_eq!(find(m, &caps, &mut controller), (keyboard, stick));
    let outcome = command(m, &mut controller, enable);
    assert_eq!(
        outcome,
        Outcome::Done {
            code: code::SUCCESS,
            slot: 1
        },
        "the slots are free"
    );
    no_ops(m, &mut controller, 300, 30);

    m.phase("stop and start");
    controller
        .stop(m, |event| panic!("{event:?}"))
        .expect("stop");
    m.message();
    let mut controller = bring_up(m, &caps);
    assert_eq!(find(m, &caps, &mut controller), (keyboard, stick));
    no_ops(m, &mut controller, 10, 10);
    assert_eq!(controller.counts(), Counts::default());
    controller
        .stop(m, |event| panic!("{event:?}"))
        .expect("stop");
    m.phase("done");
}

#[test]
#[ignore = "needs qemu-system-x86_64"]
fn against_qemu_xhci() {
    against("qemu-xhci", 0x000d_1b36);
}

#[test]
#[ignore = "needs qemu-system-x86_64"]
fn against_nec_usb_xhci() {
    against("nec-usb-xhci", 0x0194_1033);
}

// The bus: devices and their transfers.

/// Where sessions' regions are, one of [`REGION`] bytes each.
const REGIONS: u64 = 0x20_0000;
const REGION: u32 = 0x1_0000;
/// The block that is read, and the stick's blocks.
const BLOCK: u32 = 3;
const BLOCK_BYTES: usize = 512;

impl Machine {
    fn read_bytes(&mut self, address: u64, length: usize) -> Vec<u8> {
        let hex = self.command(&format!("read {address:#x} {length:#x}"));
        let hex = hex.strip_prefix("0x").expect("hex");
        (0..length)
            .map(|at| u8::from_str_radix(&hex[2 * at..2 * at + 2], 16).expect("hex"))
            .collect()
    }

    fn write_bytes(&mut self, address: u64, bytes: &[u8]) {
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        self.command(&format!("write {address:#x} {:#x} 0x{hex}", bytes.len()));
    }
}

struct Served<'s> {
    m: Machine,
    bus: Bus<'s>,
    events: Vec<BusEvent>,
    tag: u64,
}

impl Served<'_> {
    fn poll(&mut self) {
        let events = &mut self.events;
        while self
            .bus
            .poll(&mut self.m, |event| events.push(event))
            .expect("the controller died")
        {
            self.m.check_time();
        }
    }

    /// Polls until `done` says so, for 30 s at most.
    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let limit = Instant::now() + Duration::from_secs(30);
        loop {
            self.poll();
            if done(self) {
                return;
            }
            assert!(Instant::now() < limit, "no {what}: {:?}", self.events);
            sleep(Duration::from_millis(1));
        }
    }

    fn id(&self, port: u8) -> Option<DeviceId> {
        self.bus
            .devices()
            .map(|(id, _)| id)
            .find(|id| id.port == port)
    }

    fn open(&mut self, port: u8, region: u32) -> (DeviceId, SessionId, u64) {
        self.until("device", |s| s.id(port).is_some());
        let id = self.id(port).expect("listed");
        let base = REGIONS + u64::from(region * REGION);
        let region = Region::new(base, REGION).expect("low");
        let session = self.bus.open(id, 0, region).expect("open");
        (id, session, base)
    }

    fn submit(&mut self, session: SessionId, request: Request) -> u64 {
        self.tag += 1;
        self.bus
            .submit(&mut self.m, session, self.tag, request)
            .unwrap_or_else(|why| panic!("{request:?}: {why:?}"));
        self.tag
    }

    fn answer(&self, tag: u64) -> Option<(Status, u32)> {
        self.events.iter().find_map(|event| match *event {
            BusEvent::Done {
                tag: of,
                status,
                bytes,
                ..
            } if of == tag => Some((status, bytes)),
            _ => None,
        })
    }

    fn wait(&mut self, tag: u64) -> (Status, u32) {
        self.until("answer", |s| s.answer(tag).is_some());
        let answer = self.answer(tag).expect("an answer");
        self.events
            .retain(|e| !matches!(e, BusEvent::Done { tag: of, .. } if *of == tag));
        answer
    }

    fn ask(&mut self, session: SessionId, request: Request) -> (Status, u32) {
        let tag = self.submit(session, request);
        self.wait(tag)
    }

    fn control(&mut self, session: SessionId, setup: Setup, offset: u32) -> (Status, u32) {
        self.ask(session, Request::Control { setup, offset })
    }
}

/// A bulk-only stick in use.
struct Stick {
    session: SessionId,
    base: u64,
    bulk_in: u8,
    bulk_out: u8,
    tag: u32,
}

fn bulk(endpoint: u8, offset: u32, length: u32) -> Request {
    if endpoint & 0x80 != 0 {
        Request::In {
            endpoint,
            offset,
            length,
            limit_ns: Some(10_000_000_000),
        }
    } else {
        Request::Out {
            endpoint,
            offset,
            length,
            limit_ns: 10_000_000_000,
        }
    }
}

impl Stick {
    fn command_block(&mut self, s: &mut Served, command: &[u8], length: u32) {
        self.tag += 1;
        let mut block = [0u8; 31];
        block[..4].copy_from_slice(b"USBC");
        block[4..8].copy_from_slice(&self.tag.to_le_bytes());
        block[8..12].copy_from_slice(&length.to_le_bytes());
        block[12] = 0x80;
        block[14] = command.len() as u8;
        block[15..15 + command.len()].copy_from_slice(command);
        s.m.write_bytes(self.base, &block);
        let sent = s.ask(self.session, bulk(self.bulk_out, 0, 31));
        assert_eq!(sent, (Status::Ok, 31));
    }

    /// One SCSI command that reads: its data and its status. The data is at
    /// offset 0x1000.
    fn scsi(&mut self, s: &mut Served, command: &[u8], length: u32) -> (Vec<u8>, u8) {
        self.command_block(s, command, length);
        let (status, bytes) = s.ask(self.session, bulk(self.bulk_in, 0x1000, length));
        assert_eq!(status, Status::Ok);
        let data = s.m.read_bytes(self.base + 0x1000, bytes as usize);
        let wrapper = s.ask(self.session, bulk(self.bulk_in, 64, 13));
        assert_eq!(wrapper, (Status::Ok, 13));
        let wrapper = s.m.read_bytes(self.base + 64, 13);
        assert_eq!(&wrapper[..4], b"USBS");
        (data, wrapper[12])
    }

    fn inquiry(&mut self, s: &mut Served) {
        let (data, status) = self.scsi(s, &[0x12, 0, 0, 0, 36, 0], 36);
        assert_eq!((data.len(), status), (36, 0));
        assert_eq!(&data[8..12], b"QEMU");
    }

    fn read_block(&mut self, s: &mut Served, want: &[u8]) {
        let mut command = [0x28, 0, 0, 0, 0, 0, 0, 0, 1, 0];
        command[2..6].copy_from_slice(&BLOCK.to_be_bytes());
        // The first command after a plug may be told of it.
        for _ in 0..3 {
            let (data, status) = self.scsi(s, &command, BLOCK_BYTES as u32);
            if status == 0 {
                assert_eq!(data, want);
                return;
            }
        }
        panic!("the block is not read");
    }
}

fn open_stick(s: &mut Served, port: u8, region: u32) -> (DeviceId, Stick) {
    let (id, session, base) = s.open(port, region);
    let info = *s.bus.device(id).expect("listed");
    let grant = *s.bus.grant(id, 0).expect("a grant");
    println!("the stick: {:?}, {:?}", info.speed, info.descriptor);
    assert_eq!(grant.kind(), Kind::Storage);
    let stick = Stick {
        session,
        base,
        bulk_in: grant.bulk_in().expect("in").address,
        bulk_out: grant.bulk_out().expect("out").address,
        tag: 0,
    };
    (id, stick)
}

/// A key is pressed and released: a report for each, and then no more.
fn key(s: &mut Served, session: SessionId, base: u64, endpoint: u8) {
    let report = Request::In {
        endpoint,
        offset: 0,
        length: 8,
        limit_ns: None,
    };
    let tag = s.submit(session, report);
    s.m.monitor("sendkey a");
    assert_eq!(s.wait(tag), (Status::Ok, 8));
    assert_eq!(s.m.read_bytes(base, 8)[2], 4, "the key A");
    // The release comes when the monitor lets go of the key.
    assert_eq!(s.ask(session, report), (Status::Ok, 8));
    assert_eq!(s.m.read_bytes(base, 8)[2], 0);
}

/// What a pull must do, with the requests `tags` unanswered.
fn pulled(s: &mut Served, name: &str, id: DeviceId, session: SessionId, tags: &[u64]) {
    let before = s.events.len();
    assert_eq!(before, 0, "{:?}", s.events);
    s.m.monitor(&format!("device_del {name}"));
    s.until("removal", |s| s.events.contains(&BusEvent::Removed(id)));
    for &tag in tags {
        assert_eq!(s.answer(tag), Some((Status::Gone, 0)), "{:?}", s.events);
    }
    let done = s
        .events
        .iter()
        .filter(|e| matches!(e, BusEvent::Done { .. }))
        .count();
    assert_eq!(done, tags.len(), "each once: {:?}", s.events);
    assert!(s.events.contains(&BusEvent::SessionGone(session)));
    assert!(
        s.events.iter().any(|e| matches!(e, BusEvent::Released(_))),
        "{:?}",
        s.events
    );
    s.events.clear();
}

fn serve(model: &str, id: u32, usb3: bool) {
    let block: Vec<u8> = (0..BLOCK_BYTES).map(|k| (k * 13 + 5) as u8).collect();
    let mut image = vec![0; 1 << 20];
    image[BLOCK as usize * BLOCK_BYTES..][..BLOCK_BYTES].copy_from_slice(&block);
    let devices = [
        "-netdev",
        "hubport,hubid=0,id=n0",
        "-device",
        "usb-storage,id=stick,drive=disk,bus=xhci.0,port=1",
        "-device",
        "usb-kbd,id=kbd,bus=xhci.0,port=2",
        "-device",
        "usb-net,id=net,netdev=n0,bus=xhci.0,port=3",
    ];
    let (name, options) = if usb3 { ("ss", "") } else { ("hs", ",p3=0") };
    let mut m = Machine::start_with(model, name, options, &devices, &image);
    m.configure(id);
    m.phase(&format!("{model}, {name}"));
    let caps = probe(&mut m, BAR_BYTES).expect("probe");
    m.doorbells = BAR + u64::from(m.readl(BAR + 0x14) & !3);
    assert_eq!(hand_off(&mut m, &caps), Ok(HandOff::None));
    let halted = halt(&mut m, &caps).expect("halt");
    let done = reset(&mut m, &caps, halted).expect("reset");
    let controller = start(&mut m, &caps, done, MEMORY, 32).expect("start");
    // QEMU numbers the ports of each bus from the `port=` of the device.
    let first = |usb| {
        (1..=caps.max_ports)
            .find(|&p| caps.protocol(p).is_some_and(|p| p.usb == usb))
            .expect("a bus")
    };
    let two = first(Usb::Two);
    let stick_port = if usb3 { first(Usb::Three) } else { two };
    let (keyboard_port, net_port) = (two + 1, two + 2);
    let named = Named {
        keyboard: PortPath::root(keyboard_port),
        net: PortPath::root(net_port),
        mouse: None,
    };
    let store = Box::leak(Box::new(Store::new()));
    let bus = Bus::new(controller, store, named).ok().expect("low memory");
    let mut s = Served {
        m,
        bus,
        events: Vec::new(),
        tag: 0,
    };

    s.m.phase("enumeration");
    s.until("three devices", |s| s.bus.devices().count() == 3);
    let added = s.events.iter().filter(|e| matches!(e, BusEvent::Added(_)));
    assert_eq!(added.count(), 3, "{:?}", s.events);
    s.events.clear();

    s.m.phase("control read");
    let (stick_id, mut stick) = open_stick(&mut s, stick_port, 0);
    let speed = s.bus.device(stick_id).expect("listed").speed;
    let want = if usb3 {
        nacre_usb::Speed::Super
    } else {
        nacre_usb::Speed::High
    };
    assert_eq!(speed, want);
    let setup = Setup::get_descriptor(1, 0, 0, 18);
    assert_eq!(s.control(stick.session, setup, 0x2000), (Status::Ok, 18));
    let descriptor = s.m.read_bytes(stick.base + 0x2000, 18);
    assert_eq!(descriptor[..2], [18, 1]);
    assert_eq!(&descriptor[8..10], &0x46f4_u16.to_le_bytes());
    let max_lun = Setup::get_max_lun(0);
    assert_eq!(s.control(stick.session, max_lun, 0), (Status::Ok, 1));

    s.m.phase("INQUIRY and READ");
    stick.inquiry(&mut s);
    stick.read_block(&mut s, &block);

    s.m.phase("stalls");
    // GET_STATUS of the interface, which QEMU's stick does not do: endpoint 0
    // stalls and is had back.
    let interface_status = Setup::from_bytes([0x81, 0, 0, 0, 0, 0, 2, 0]);
    assert_eq!(
        s.control(stick.session, interface_status, 0),
        (Status::Stall, 0)
    );
    assert_eq!(s.control(stick.session, max_lun, 0), (Status::Ok, 1));
    // A command block of the wrong length.
    let short = s.ask(stick.session, bulk(stick.bulk_out, 0, 30));
    assert_eq!(short.0, Status::Stall);
    let refused = s
        .bus
        .submit(&mut s.m, stick.session, 0, bulk(stick.bulk_out, 0, 31));
    assert_eq!(refused, Err(Refused::Halted));
    let reset = Setup::bulk_only_reset(0);
    assert_eq!(s.control(stick.session, reset, 0), (Status::Ok, 0));
    for endpoint in [stick.bulk_in, stick.bulk_out] {
        let cleared = s.ask(stick.session, Request::Clear { endpoint });
        assert_eq!(cleared, (Status::Ok, 0));
    }
    stick.inquiry(&mut s);
    stick.read_block(&mut s, &block);

    s.m.phase("keyboard");
    let (kbd_id, kbd, kbd_base) = s.open(keyboard_port, 1);
    let interrupt = s.bus.grant(kbd_id, 0).expect("a grant").interrupt_in();
    let interrupt = interrupt.expect("in").address;
    key(&mut s, kbd, kbd_base, interrupt);
    s.events.clear();
    let report = Request::In {
        endpoint: interrupt,
        offset: 0,
        length: 8,
        limit_ns: None,
    };
    let waiting = s.submit(kbd, report);
    let cancel = s.submit(
        kbd,
        Request::Cancel {
            endpoint: interrupt,
        },
    );
    assert_eq!(s.wait(cancel), (Status::Ok, 0));
    assert_eq!(s.wait(waiting), (Status::Cancelled, 0));
    let late = Request::In {
        endpoint: interrupt,
        offset: 0,
        length: 8,
        limit_ns: Some(200_000_000),
    };
    assert_eq!(s.ask(kbd, late), (Status::Timeout, 0));
    key(&mut s, kbd, kbd_base, interrupt);

    s.m.phase("network adapter");
    let (net_id, net, net_base) = s.open(net_port, 2);
    let info = *s.bus.device(net_id).expect("listed");
    assert_eq!(info.configuration, 1, "CDC ECM");
    let grant = *s.bus.grant(net_id, 0).expect("a grant");
    assert_eq!(grant.kind(), Kind::Ecm);
    let (data, alternate) = grant.data().expect("a data interface");
    // What `usbnet` is written for (design 7.4): RNDIS in the first
    // configuration, of value 2, and CDC-ECM in the second, of value 1.
    for (index, value, class) in [(0, 2, [2, 2, 0xff]), (1, 1, [2, 6, 0])] {
        let header = Setup::get_descriptor(2, index, 0, 18);
        assert_eq!(s.control(net, header, 0x3000), (Status::Ok, 18));
        let read = s.m.read_bytes(net_base + 0x3000, 18);
        // Its value, then its first interface's class, subclass and protocol.
        assert_eq!((read[5], &read[14..17]), (value, &class[..]), "{read:02x?}");
    }
    let mac = Setup::get_descriptor(3, grant.mac_string(), 0x409, 64);
    assert_eq!(s.control(net, mac, 0).0, Status::Ok);
    let select = Setup::set_interface(data, alternate);
    assert_eq!(s.control(net, select, 0), (Status::Ok, 0));
    let out = grant.bulk_out().expect("out").address;
    let mut frame = [0u8; 64];
    frame[..6].fill(0xff);
    frame[12..14].copy_from_slice(&[0x88, 0xb5]);
    s.m.write_bytes(net_base, &frame);
    assert_eq!(s.ask(net, bulk(out, 0, 64)), (Status::Ok, 64));
    // A packet of no bytes, which ends a transfer of a whole number of them.
    assert_eq!(s.ask(net, bulk(out, 0, 0)), (Status::Ok, 0));
    // Its interrupt endpoint answers every time it is asked, with
    // `NETWORK_CONNECTION` for interface 1, the data interface: not the
    // communications interface, so it is passed over and the link is up.
    let notify = grant.interrupt_in().expect("in").address;
    let asked = Request::In {
        endpoint: notify,
        offset: 0x2000,
        length: 16,
        limit_ns: None,
    };
    for _ in 0..2 {
        assert_eq!(s.ask(net, asked), (Status::Ok, 8));
        let said = s.m.read_bytes(net_base + 0x2000, 8);
        assert_eq!(said, [0xa1, 0, 1, 0, 1, 0, 0, 0]);
    }
    assert_eq!(grant.interface(), 0);
    let received = Request::In {
        endpoint: grant.bulk_in().expect("in").address,
        offset: 0x1000,
        length: 2048,
        limit_ns: None,
    };

    s.m.phase("pulls with transfers waiting");
    s.events.clear();
    let waiting = s.submit(net, received);
    pulled(&mut s, "net", net_id, net, &[waiting]);
    let first = s.submit(kbd, report);
    let second = s.submit(kbd, report);
    pulled(&mut s, "kbd", kbd_id, kbd, &[first, second]);
    // In the middle of a command: its data is never asked for.
    stick.command_block(&mut s, &[0x12, 0, 0, 0, 36, 0], 36);
    s.events.clear();
    pulled(&mut s, "stick", stick_id, stick.session, &[]);
    assert_eq!(s.bus.devices().count(), 0);

    s.m.phase("the same ports again");
    s.m.plug_stick_again();
    s.m.monitor("device_add usb-kbd,id=kbd,bus=xhci.0,port=2");
    let (new_id, mut new_stick) = open_stick(&mut s, stick_port, 0);
    assert_ne!(new_id, stick_id);
    new_stick.inquiry(&mut s);
    new_stick.read_block(&mut s, &block);
    let (new_kbd_id, new_kbd, base) = s.open(keyboard_port, 1);
    assert_ne!(new_kbd_id, kbd_id);
    let old = s.bus.submit(&mut s.m, kbd, 0, report);
    assert_eq!(old, Err(Refused::NoSession));
    key(&mut s, new_kbd, base, interrupt);

    s.m.phase("a port reset");
    s.events.clear();
    assert!(s.bus.reset_device(new_id));
    s.until("the stick anew", |s| {
        s.id(stick_port).is_some_and(|id| id != new_id)
    });
    let (_, mut again) = open_stick(&mut s, stick_port, 0);
    again.inquiry(&mut s);

    s.m.phase("stop");
    s.events.clear();
    let Served { mut m, bus, .. } = s;
    let mut events = Vec::new();
    bus.stop(&mut m, |e| events.push(e)).ok().expect("halted");
    let released = events.iter().filter(|e| matches!(e, BusEvent::Released(_)));
    assert_eq!(released.count(), 2, "{events:?}");
    m.phase("done");
}

#[test]
#[ignore = "needs qemu-system-x86_64"]
fn bus_against_qemu_xhci_super_speed() {
    serve("qemu-xhci", 0x000d_1b36, true);
}

#[test]
#[ignore = "needs qemu-system-x86_64"]
fn bus_against_qemu_xhci_high_speed() {
    serve("qemu-xhci", 0x000d_1b36, false);
}

#[test]
#[ignore = "needs qemu-system-x86_64"]
fn bus_against_nec_usb_xhci_super_speed() {
    serve("nec-usb-xhci", 0x0194_1033, true);
}

#[test]
#[ignore = "needs qemu-system-x86_64"]
fn bus_against_nec_usb_xhci_high_speed() {
    serve("nec-usb-xhci", 0x0194_1033, false);
}
