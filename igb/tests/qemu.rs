//! The crate against QEMU's model of the 82576, with no guest: this test reads
//! and writes the machine through QEMU's qtest socket, the machine's own
//! processor halts at its first instruction ([`HALT`]), and the other end of
//! the card's wire is a datagram socket. Time is real: the accelerator that
//! would let the test set the clock (`-accel qtest`) is not in Ubuntu's QEMU.
//! Not run by `cargo test` alone:
//!
//! ```text
//! cargo test -p nacre-igb --test qemu -- --ignored --nocapture
//! ```
//!
//! It needs `qemu-system-x86_64` (or `QEMU_SYSTEM_X86_64` naming one), tried
//! with 11.2; runs in seconds once built; and gives up after [`LIMIT`].
#![cfg(unix)]

use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use nacre_igb::device::*;
use nacre_igb::regs::*;
use nacre_igb::rings::*;
use nacre_igb::{Hw, Ring, BUFFER, HEADER};

/// The whole test, in real time.
const LIMIT: Duration = Duration::from_secs(90);

/// Where things are put in the guest's physical space.
const BAR: u64 = 0xe000_0000;
const MSIX: u64 = 0xe010_0000;
const RX_RING: u64 = 0x10_0000;
const TX_RING: u64 = 0x10_2000;
const RX_POOL: u64 = 0x20_0000;
const TX_POOL: u64 = 0x30_0000;
const MESSAGE: u64 = 0x40_0000;
const DATA: u32 = 0xabcd;

const MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
/// The card's function: device 3.
const FUNCTION: u32 = 3 << 3;

/// What the processor finds at its reset vector, 16 bytes before the end of
/// the firmware: `cli; hlt; jmp` back to the `hlt`.
const HALT: [u8; 4] = [0xfa, 0xf4, 0xeb, 0xfd];

/// QEMU, its two sockets and when it was started. Dropping it kills it.
struct Machine {
    child: Child,
    dir: PathBuf,
    lines: BufReader<UnixStream>,
    commands: UnixStream,
    wire: UnixDatagram,
    began: Instant,
    give_up: Instant,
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
    fn start() -> Self {
        let give_up = Instant::now() + LIMIT;
        // Short names: a socket's path holds about a hundred bytes.
        let dir = std::env::temp_dir().join(format!("igb-{}", std::process::id()));
        std::fs::create_dir(&dir).expect("a new directory");
        let [control, card, ours] = ["q", "card", "test"].map(|name| dir.join(name));
        let wire = UnixDatagram::bind(&ours).expect("the wire");
        let firmware = dir.join("halt");
        let mut image = vec![0xf4; 0x1_0000];
        image[0xfff0..0xfff4].copy_from_slice(&HALT);
        std::fs::write(&firmware, image).expect("the firmware");
        let qemu = std::env::var("QEMU_SYSTEM_X86_64").unwrap_or_else(|_| "qemu-system-x86_64".into());
        let child = Command::new(&qemu)
            .args(["-M", "q35", "-m", "128M", "-accel", "tcg", "-display", "none", "-nodefaults"])
            .arg("-bios")
            .arg(&firmware)
            .arg("-qtest")
            .arg(format!("unix:{},server=on,wait=off", control.display()))
            .args(["-qtest-log", "none", "-netdev"])
            .arg(format!(
                "dgram,id=n,local.type=unix,local.path={},remote.type=unix,remote.path={}",
                card.display(),
                ours.display()
            ))
            .args(["-device", "igb,netdev=n,addr=3,romfile=,mac=52:54:00:12:34:56"])
            .stdin(Stdio::null())
            .spawn()
            .unwrap_or_else(|error| panic!("{qemu}: {error}"));
        let connected = Instant::now() + Duration::from_secs(20);
        let mut child = child;
        let commands = loop {
            if let Ok(stream) = UnixStream::connect(&control) {
                break stream;
            }
            if Instant::now() > connected || child.try_wait().expect("QEMU").is_some() {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_dir_all(&dir);
                panic!("{qemu} did not open its qtest socket");
            }
            sleep(Duration::from_millis(10));
        };
        commands.set_read_timeout(Some(Duration::from_secs(10))).expect("timeout");
        commands.set_write_timeout(Some(Duration::from_secs(10))).expect("timeout");
        wire.set_nonblocking(true).expect("non-blocking");
        let lines = BufReader::new(commands.try_clone().expect("a second handle"));
        let mut machine = Machine { child, dir, lines, commands, wire, began: Instant::now(), give_up };
        // QEMU has bound its end by the time it answers.
        machine.readl(MESSAGE);
        machine.wire.connect(card).expect("the card's end of the wire");
        machine
    }

    /// Says how far the test has come, for a run that fails or hangs.
    fn phase(&self, name: &str) {
        println!("{:>7.2?} {name}", LIMIT - self.give_up.saturating_duration_since(Instant::now()));
    }

    /// One qtest command and what follows `OK` in its answer.
    fn command(&mut self, command: &str) -> String {
        assert!(Instant::now() < self.give_up, "over {LIMIT:?}");
        writeln!(self.commands, "{command}").expect("QEMU is gone");
        loop {
            let mut line = String::new();
            assert!(self.lines.read_line(&mut line).expect("QEMU does not answer") > 0, "QEMU is gone");
            if let Some(rest) = line.strip_prefix("OK") {
                return rest.trim().to_string();
            }
            assert!(line.starts_with("IRQ"), "{command}: {line}");
        }
    }

    fn readl(&mut self, address: u64) -> u32 {
        number(&self.command(&format!("readl {address:#x}"))) as u32
    }

    fn writel(&mut self, address: u64, value: u32) {
        self.command(&format!("writel {address:#x} {value:#x}"));
    }

    fn read(&mut self, address: u64, length: usize) -> Vec<u8> {
        let answer = self.command(&format!("read {address:#x} {length:#x}"));
        let hex = answer.trim_start_matches("0x");
        (0..length).map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("hex")).collect()
    }

    fn write(&mut self, address: u64, data: &[u8]) {
        let hex: String = data.iter().map(|byte| format!("{byte:02x}")).collect();
        self.command(&format!("write {address:#x} {:#x} 0x{hex}", data.len()));
    }

    /// Lets time pass.
    fn step(&mut self, ns: u64) {
        assert!(Instant::now() < self.give_up, "over {LIMIT:?}");
        sleep(Duration::from_nanos(ns));
    }

    fn config_read(&mut self, register: u32) -> u32 {
        self.command(&format!("outl 0xcf8 {:#x}", 0x8000_0000 | FUNCTION << 8 | register));
        number(&self.command("inl 0xcfc")) as u32
    }

    fn config_write(&mut self, register: u32, value: u32) {
        self.command(&format!("outl 0xcf8 {:#x}", 0x8000_0000 | FUNCTION << 8 | register));
        self.command(&format!("outl 0xcfc {value:#x}"));
    }

    /// Places the BARs, allows memory and bus mastering, and sets MSI-X entry
    /// 0 to write [`DATA`] to [`MESSAGE`].
    fn configure(&mut self) {
        assert_eq!(self.config_read(0), 0x10c9_8086, "an 82576");
        for (register, value) in [(0x10, BAR), (0x14, 0xe008_0000), (0x18, 0xc001), (0x1c, MSIX), (4, 6)] {
            self.config_write(register, value as u32);
        }
        let mut capability = self.config_read(0x34) & 0xff;
        while capability != 0 {
            let header = self.config_read(capability);
            if header & 0xff == 0x11 {
                self.config_write(capability, header | 1 << 31);
                break;
            }
            capability = header >> 8 & 0xff;
        }
        assert_ne!(capability, 0, "MSI-X");
        for (word, value) in [MESSAGE as u32, 0, DATA, 0].into_iter().enumerate() {
            self.writel(MSIX + 4 * word as u64, value);
        }
    }

    /// Whether a message has come since the last call. The throttle may hold
    /// one back for 50 µs, so time passes first.
    fn message(&mut self) -> bool {
        self.step(1_000_000);
        let value = self.readl(MESSAGE);
        self.writel(MESSAGE, 0);
        value == DATA
    }

    /// Lets QEMU get on.
    fn turn(&mut self) {
        self.step(1_000_000);
    }

    /// Puts `frame` on the wire if the socket has room.
    fn offer(&mut self, frame: &[u8]) -> bool {
        let Err(error) = self.wire.send(frame) else { return true };
        // A full socket: macOS says `ENOBUFS` (55), where Linux would block
        // or say the same (105).
        let full = error.kind() == ErrorKind::WouldBlock || matches!(error.raw_os_error(), Some(55 | 105));
        assert!(full, "send: {error}");
        false
    }

    fn send(&mut self, frame: &[u8]) {
        while !self.offer(frame) {
            self.turn();
        }
    }

    /// The next frame the card sent.
    fn receive(&mut self) -> Vec<u8> {
        let mut frame = vec![0; 4096];
        for _ in 0..2000 {
            match self.wire.recv(&mut frame) {
                Ok(length) => {
                    frame.truncate(length);
                    return frame;
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => self.turn(),
                Err(error) => panic!("receive: {error}"),
            }
        }
        panic!("the card sent nothing");
    }
}

impl Hw for Machine {
    fn read32(&mut self, register: usize) -> u32 {
        self.readl(BAR + register as u64)
    }

    fn write32(&mut self, register: usize, value: u32) {
        self.writel(BAR + register as u64, value);
    }

    fn load(&mut self, ring: Ring, at: usize) -> u32 {
        self.readl(if ring == Ring::Rx { RX_RING } else { TX_RING } + at as u64)
    }

    fn store(&mut self, ring: Ring, at: usize, value: u32) {
        self.writel(if ring == Ring::Rx { RX_RING } else { TX_RING } + at as u64, value);
    }

    fn notify(&mut self, register: usize, value: u32) {
        self.writel(BAR + register as u64, value);
    }

    fn now(&mut self) -> u64 {
        self.began.elapsed().as_nanos() as u64
    }

    fn idle(&mut self, deadline: u64, _turn: u32) {
        let ns = deadline.saturating_sub(self.now()).min(1_000_000);
        self.step(ns);
    }
}

/// The stack's side of reception: every frame is taken and kept.
#[derive(Default)]
struct Sink(Vec<(u16, usize)>);

impl RxSink for Sink {
    fn frame(&mut self, id: u16, length: usize) -> bool {
        self.0.push((id, length));
        true
    }
}

fn frame(destination: [u8; 6], length: usize, seed: u8) -> Vec<u8> {
    let mut frame = destination.to_vec();
    frame.extend([2, 0, 0, 0, 0, 9, 0x88, 0xb5]);
    frame.extend((frame.len()..length).map(|i| seed.wrapping_add(i as u8)));
    frame.truncate(length);
    frame
}

/// Takes received frames until one equal to `last` has come, and gives their
/// buffers back. What came, in order: the frames' bytes.
fn receive_until(machine: &mut Machine, rx: &mut Rx, last: &[u8]) -> Vec<Vec<u8>> {
    let mut came = Vec::new();
    for _ in 0..2000 {
        let mut sink = Sink::default();
        rx.wake(machine, &mut sink).expect("a rule was broken");
        for (id, length) in sink.0 {
            let at = RX_POOL + u64::from(id) * BUFFER as u64 + HEADER as u64;
            came.push(machine.read(at, length));
            rx.post(machine, id).expect("just taken");
        }
        rx.publish(machine);
        if came.last().is_some_and(|frame| frame == last) {
            return came;
        }
        machine.turn();
    }
    panic!("the frame did not come; {} others did", came.len());
}

/// Sends `frame` from buffer `id`; it must come out of the card as it is.
fn transmit(machine: &mut Machine, tx: &mut Tx, id: u16, frame: &[u8]) {
    let mut buffer = vec![0; HEADER];
    buffer.extend(frame);
    machine.write(TX_POOL + u64::from(id) * BUFFER as u64, &buffer);
    assert_eq!(tx.post(machine, id, buffer.len() as u32), Ok(Sent::Queued));
    tx.publish(machine);
    assert!(machine.receive() == frame, "not the frame that was given, {} bytes", frame.len());
    let mut back = Vec::new();
    for _ in 0..2000 {
        tx.reap(machine, |id| back.push(id));
        if !back.is_empty() {
            break;
        }
        machine.turn();
    }
    assert_eq!(back, [id]);
}

fn wait_for_link(machine: &mut Machine) {
    for _ in 0..100 {
        if link_up(machine) == Some(true) {
            return;
        }
        machine.step(100_000_000);
    }
    panic!("no link after 10 s");
}

/// Stop and bring up. With `held`, the software semaphore is taken between the
/// two and left so, as a driver that was ended while it held it would leave it
/// on a chip (QEMU's model frees it at a reset).
fn bring_up(machine: &mut Machine, stale: &mut StaleSemaphore, held: bool) -> Up {
    let chip = Chip::I82576;
    let began = machine.now();
    let stopped = stop(machine, chip).expect("stop");
    assert!(stopped.reset() && !stopped.pending(), "{stopped:?}");
    // No wait of the stop ran out.
    let took = machine.now() - began;
    assert!(took < 100_000_000, "stop took {took} ns");
    if held {
        machine.read32(SWSM);
        assert_ne!(machine.read32(SWSM) & SWSM_SMBI, 0);
    }
    machine.write(RX_RING, &[0; RING_BYTES]);
    machine.write(TX_RING, &[0; RING_BYTES]);
    let up = start(machine, chip, stopped, Rings { rx: RX_RING, tx: TX_RING }, stale).expect("start");
    println!("{up:?}");
    assert_eq!(up.mac, MAC);
    assert!(!matches!(up.phy, Phy::Busy | Phy::Failed));
    wait_for_link(machine);
    up
}

#[test]
#[ignore = "needs qemu-system-x86_64"]
fn against_the_model_of_the_82576() {
    let mut machine = Machine::start();
    let m = &mut machine;
    m.configure();
    let mut stale = StaleSemaphore::default();
    bring_up(m, &mut stale, false);
    assert!(link_changed(m), "the link's cause");
    assert!(!link_changed(m), "cleared by reading");
    assert!(m.message(), "and its message");

    let (mut rx, mut tx) = (Rx::new(RX_POOL), Tx::new(TX_POOL));
    for id in 0..BUFFERS {
        rx.post(m, id).unwrap();
    }
    rx.publish(m);

    m.phase("receive");
    // Receive: what the filters and the lengths let through. A frame after
    // those that must not come shows that they did not.
    for length in [60, 1514] {
        let sent = frame(MAC, length, 1);
        m.send(&sent);
        assert_eq!(receive_until(m, &mut rx, &sent).len(), 1, "{length}");
        assert!(m.message(), "a receive sends the message");
    }
    let broadcast = frame([0xff; 6], 60, 2);
    m.send(&broadcast);
    receive_until(m, &mut rx, &broadcast);
    let mut tagged = frame(MAC, 1518, 3);
    tagged[12..14].copy_from_slice(&[0x81, 0]);
    let before = rx.counts();
    for dropped in [
        frame(MAC, 1515, 4),
        frame(MAC, 2000, 4),
        frame([0x01, 0, 0x5e, 0, 0, 1], 60, 5),
        frame([0x52, 0x54, 0, 9, 9, 9], 60, 6),
        tagged,
    ] {
        m.send(&dropped);
    }
    let after = frame(MAC, 100, 7);
    m.send(&after);
    assert_eq!(receive_until(m, &mut rx, &after).len(), 1);
    assert_eq!(rx.counts(), Counts { oversize: before.oversize + 1, ..before }, "the tagged one is ours to drop");

    m.phase("transmit");
    // Transmit.
    for length in [17, 60, 1514] {
        transmit(m, &mut tx, 0, &frame([0xff; 6], length, 8));
        assert!(m.message(), "a completion sends the message");
    }

    m.phase("both rings past their ends");
    // Both rings past their ends.
    for round in 0..RING as u32 + 40 {
        let length = 60 + (round * 37 % 1455) as usize;
        let sent = frame(MAC, length, round as u8);
        m.send(&sent);
        assert_eq!(receive_until(m, &mut rx, &sent).len(), 1, "round {round}");
        transmit(m, &mut tx, (round % 256) as u16, &frame([0xff; 6], length, round as u8));
        // As a driver does now and then; it reads every descriptor held.
        if round % 128 == 0 {
            rx.look(m).expect("a descriptor was skipped");
            m.phase(&format!("round {round}"));
        }
    }
    assert_eq!((rx.outstanding(), tx.outstanding()), (BUFFERS, 0));

    m.phase("mask");
    // The mask holds the message back, and it comes once allowed.
    mask(m);
    m.message();
    let held_back = frame(MAC, 60, 9);
    m.send(&held_back);
    receive_until(m, &mut rx, &held_back);
    assert!(!m.message(), "masked");
    unmask(m);
    m.turn();
    assert!(m.message(), "what was held back");

    m.phase("stop while receiving");
    // Stopped with frames arriving: nothing is written afterwards.
    for k in 0..20 {
        m.send(&frame(MAC, 200, k));
    }
    let stopped = stop(m, Chip::I82576).expect("stop");
    assert!(stopped.reset() && !stopped.pending(), "{stopped:?}");
    let held = rx.reset(m);
    assert_eq!(tx.reset(m), [0; 4]);
    assert_eq!(held.iter().map(|word| word.count_ones()).sum::<u32>(), u32::from(BUFFERS));
    m.write(RX_POOL, &[0xa5; BUFFER]);
    m.message();
    // With its receiver off the card takes nothing from the socket, so these
    // wait there, as far as there is room.
    for k in 0..20 {
        m.offer(&frame(MAC, 200, k));
        m.turn();
    }
    assert!(m.read(RX_RING, RING_BYTES).iter().all(|&byte| byte == 0), "the ring was written");
    assert!(m.read(RX_POOL, BUFFER).iter().all(|&byte| byte == 0xa5), "a buffer was written");
    assert!(!m.message());

    m.phase("again, over a stale semaphore");
    let mut stale = StaleSemaphore::default();
    bring_up(m, &mut stale, true);
    assert_ne!(stale, StaleSemaphore::default(), "it was in the way");
    rx.repost(m, held);
    let again = frame(MAC, 300, 10);
    m.send(&again);
    receive_until(m, &mut rx, &again);
    transmit(m, &mut tx, 1, &frame([0xff; 6], 300, 11));
    assert_eq!(m.read32(SWSM) & SWSM_SMBI, 0, "not left taken");
    m.phase("done");
}
