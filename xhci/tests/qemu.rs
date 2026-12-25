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
        // Short names: a socket's path holds about a hundred bytes.
        let dir = std::env::temp_dir().join(format!("xhci-{}-{}", std::process::id(), &model[..3]));
        std::fs::create_dir(&dir).expect("a new directory");
        let [control, hmp, stick, firmware] =
            ["q", "m", "stick", "halt"].map(|name| dir.join(name));
        let mut image = vec![0xf4; 0x1_0000];
        image[0xfff0..0xfff4].copy_from_slice(&HALT);
        std::fs::write(&firmware, image).expect("the firmware");
        std::fs::write(&stick, vec![0; 1 << 20]).expect("the stick");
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
            .args(["-device", &format!("{model},id=xhci,addr=3")])
            .arg("-drive")
            .arg(format!(
                "if=none,id=disk,format=raw,file={}",
                stick.display()
            ))
            // There from the start: one device on each bus.
            .args([
                "-device",
                "usb-storage,id=stick,drive=disk,bus=xhci.0,port=1",
            ])
            .args(["-device", "usb-kbd,id=kbd,bus=xhci.0,port=2"])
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

    fn write8(&mut self, offset: usize, value: u8) {
        self.command(&format!("writeb {:#x} {value:#x}", BAR + offset as u64));
    }

    fn load(&mut self, at: usize) -> u32 {
        assert!(at < MEMORY_BYTES);
        self.readl(MEMORY + at as u64)
    }

    fn store(&mut self, at: usize, value: u32) {
        assert!(at < MEMORY_BYTES);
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

/// Polls for `ms` milliseconds.
fn run(m: &mut Machine, controller: &mut Controller, ms: u64) -> Vec<Event> {
    let until = Instant::now() + Duration::from_millis(ms);
    let mut events = Vec::new();
    loop {
        poll(m, controller, &mut events);
        if Instant::now() >= until {
            return events;
        }
        sleep(Duration::from_millis(5));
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
    let events = run(m, controller, 300);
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
                PortEvent::Connected { port, usb: found } if found == usb => Some(port),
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
    no_ops(m, &mut controller, count, 97);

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
        Outcome::Nonsense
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
        began.elapsed() >= Duration::from_millis(1900),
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
    let image = m.dir.join("stick");
    m.monitor(&format!(
        "drive_add 0 if=none,id=disk2,format=raw,file={}",
        image.display()
    ));
    m.monitor("device_add usb-storage,id=stick,drive=disk2,bus=xhci.0,port=1");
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
