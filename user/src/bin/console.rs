//! The serial driver and console server (docs/terminal.md), one program of two
//! threads. The first serves the console protocol to whoever calls; the second
//! waits for the port's interrupt. The kernel has no way to wait for both in
//! one thread, so the two share the console behind a lock.
//!
//! The kernel prints to the same port by polling its transmit side. This
//! program changes no line setting: only interrupt enables (and, on a PC, the
//! modem control line that lets the port's interrupt out).
#![no_std]
#![no_main]

use console::protocol::{Message as Protocol, Reply, Request, Size};
use console::uart::{Cause, Uart};
use console::{Console, Handled, Ring, Signal};
use user::link::console::{DEVICE, INTERRUPT, SERVICE};
use user::rights::SIGNAL;
use user::sync::Mutex;
use user::terminal::{STATS, from_message, to_message};
use user::{
    BUDGET, Error, Message, NEVER, allocate, create_notification, create_reply, delete, derive,
    interrupt_ack, interrupt_bind, map, println, receive, reply, signal, thread_create,
    thread_start, wait,
};

/// Ctrl-], the key that asks for the terminal back. It reaches the lender only,
/// never a program's input, so that Ctrl-C can be the programs' own.
const ATTENTION: u8 = 0x1d;
/// Output not yet in the port.
const OUTPUT: usize = 4096;
/// The interrupt thread's stack.
const STACK: usize = 0x4000_2100_0000;
const STACK_PAGES: usize = 4;
/// Causes handled for one interrupt before the line is looked at anyway, so a
/// stuck device cannot hold the lock for ever.
const CAUSES: usize = 64;

#[cfg(target_arch = "aarch64")]
mod port {
    use console::uart::{Pl011, Registers};
    use user::{Error, map};

    const AT: usize = 0x4000_2000_0000;

    pub struct Mmio;

    impl Registers for Mmio {
        fn read(&mut self, register: usize) -> u32 {
            // SAFETY: a register of the PL011, within its mapped page.
            unsafe { ((AT + (register & 0xffc)) as *const u32).read_volatile() }
        }

        fn write(&mut self, register: usize, value: u32) {
            // SAFETY: as for `read`.
            unsafe { ((AT + (register & 0xffc)) as *mut u32).write_volatile(value) };
        }
    }

    pub type Port = Pl011<Mmio>;

    /// Maps the registers. The kernel's settings and the firmware's stay.
    pub fn open(device: u64, _first: usize) -> Result<Port, Error> {
        map(device, AT)?;
        Ok(Pl011::new(Mmio))
    }
}

#[cfg(target_arch = "x86_64")]
mod port {
    use core::arch::asm;

    use console::uart::{Ns16550, Registers};
    use user::Error;

    /// The port's eight I/O ports from `0`, which the program holds.
    pub struct Ports(u16);

    impl Registers for Ports {
        fn read(&mut self, register: usize) -> u32 {
            let value: u8;
            // SAFETY: a port this program holds; no memory is touched.
            unsafe {
                asm!("in al, dx", in("dx") self.0 + (register & 7) as u16, out("al") value,
                     options(nomem, nostack))
            };
            u32::from(value)
        }

        fn write(&mut self, register: usize, value: u32) {
            // SAFETY: as for `read`.
            unsafe {
                asm!("out dx, al", in("dx") self.0 + (register & 7) as u16, in("al") value as u8,
                     options(nomem, nostack))
            };
        }
    }

    pub type Port = Ns16550<Ports>;

    /// The line settings are the kernel's and stay: `init` is not called, so
    /// the driver writes a byte only after it has seen the transmitter empty,
    /// as the kernel does.
    pub fn open(_device: u64, first: usize) -> Result<Port, Error> {
        let mut registers = Ports(first as u16);
        // Data terminal ready, request to send, and OUT2, which a PC wires to
        // let the port's interrupt out.
        registers.write(4, 0x0b);
        Ok(Ns16550::new(registers))
    }
}

/// What the two threads share.
struct State {
    uart: port::Port,
    console: Console<u64>,
    output: Ring<u8, OUTPUT>,
    /// The reply object of the read that waits.
    waiting: Option<u64>,
    /// The lender's notification and the bits the attention key sets in it.
    owner: Option<(u64, u64)>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// Signals `bits` on the notification in `to`.
fn notify(to: u64, bits: u64) {
    // A badged capability sets its badge's bits; one that has a badge already
    // keeps it.
    match derive(to, SIGNAL, bits) {
        Ok(badged) => {
            let _ = signal(badged);
            let _ = delete(badged);
        }
        Err(_) => {
            let _ = signal(to);
        }
    }
}

impl State {
    /// Moves output into the port while it takes it, and asks for an interrupt
    /// if some is left.
    fn flush(&mut self) {
        while let Some(byte) = self.output.peek() {
            if !self.uart.send(byte) {
                break;
            }
            self.output.pop();
        }
        self.uart.enable_interrupts(true, !self.output.is_empty());
    }

    fn answer(&mut self, reader: Option<Reply>) {
        if let Some(answer) = reader
            && let Some(to) = self.waiting.take()
        {
            // The reader may be gone, as when it was ended.
            let _ = reply(to, &to_message(&answer.encode(), None));
        }
    }

    fn typed(&mut self, byte: u8) {
        // Heard by the lender whoever is reading and in any mode, so that a
        // program it lent to cannot keep the terminal.
        if byte == ATTENTION {
            if let Some((to, bits)) = self.owner {
                notify(to, bits);
            }
            return;
        }
        let output = &mut self.output;
        let typed = self.console.typed(byte, &mut |b| output.push_all(b));
        self.answer(typed.reader);
        if let Some(Signal { to, bits }) = typed.signal {
            notify(to, bits);
        }
    }

    /// Everything the port has to say.
    fn service(&mut self) {
        for _ in 0..CAUSES {
            match self.uart.interrupt() {
                None => break,
                Some(Cause::Receive) => self.drain(),
                Some(_) => {}
            }
        }
        self.drain();
        self.flush();
    }

    fn drain(&mut self) {
        // No more than a FIFO's worth many times over.
        for _ in 0..CAUSES * 4 {
            let Some(byte) = self.uart.receive() else {
                break;
            };
            self.typed(byte);
        }
    }

    /// One message received through `badge`, to be answered through `from`.
    /// Returns whether `from` is now held for a read that waits.
    fn message(&mut self, message: &Message, badge: u64, cap: Option<u64>, from: u64) -> bool {
        let (protocol, _) = from_message(message);
        if badge == 0 && message.label == STATS && cap.is_none() {
            let c = self.console.counters();
            let words = [c.bytes_in, c.bytes_out, c.dropped, c.resets];
            let _ = reply(from, &Message::new(STATS, words));
            return false;
        }
        if badge == 0
            && let Ok(Request::Watch { interrupt, .. }) = Request::decode(&protocol)
        {
            let new = cap.map(|cap| (cap, interrupt));
            if let Some((old, _)) = core::mem::replace(&mut self.owner, new) {
                let _ = delete(old);
            }
            let _ = reply(from, &to_message(&Reply::Watching.encode(), None));
            return false;
        }
        self.protocol(&protocol, cap, from)
    }

    fn protocol(&mut self, message: &Protocol, cap: Option<u64>, from: u64) -> bool {
        let output = &mut self.output;
        let Handled {
            reply: now,
            reader,
            release,
        } = self
            .console
            .handle(message, cap, &mut |b| output.push_all(b));
        // The read that was waiting before this message.
        self.answer(reader);
        let waits = now.is_none();
        match now {
            Some(now) => {
                let _ = reply(from, &to_message(&now.encode(), None));
            }
            None => self.waiting = Some(from),
        }
        if let Some(slot) = release {
            let _ = delete(slot);
        }
        self.flush();
        waits
    }
}

/// Waits for the port's interrupt.
extern "C" fn interrupts(packed: usize) -> ! {
    // The interrupt's notification and the lock's.
    let (fired, lock) = ((packed & 0xffff) as u64, (packed >> 16) as u64);
    loop {
        if wait(fired).is_err() {
            break;
        }
        STATE.with(lock, |s| s.as_mut().map(State::service));
        let _ = interrupt_ack(INTERRUPT);
        // An edge that came while the line was masked is not seen again.
        STATE.with(lock, |s| s.as_mut().map(State::service));
    }
    println!("console: WRONG, the interrupt thread stopped");
    user::thread_exit()
}

/// Two reply objects: one for the read that waits and one to receive with.
struct Setup {
    lock: u64,
    replies: [u64; 2],
}

fn setup(first: usize) -> Result<Setup, Error> {
    let uart = port::open(DEVICE, first)?;
    let lock = create_notification(BUDGET)?;
    let fired = create_notification(BUDGET)?;
    let replies = [create_reply(BUDGET)?, create_reply(BUDGET)?];
    STATE.with(lock, |s| {
        *s = Some(State {
            uart,
            console: Console::new(Size::default()),
            output: Ring::new_with(0),
            waiting: None,
            owner: None,
        });
    });
    interrupt_bind(INTERRUPT, fired, 1)?;
    let stack = allocate(STACK_PAGES)?;
    map(stack, STACK)?;
    let thread = thread_create(BUDGET)?;
    let packed = (fired | lock << 16) as usize;
    thread_start(thread, interrupts, STACK + STACK_PAGES * 4096, packed)?;
    // What was typed before now raises no edge: look once.
    signal(fired)?;
    Ok(Setup { lock, replies })
}

user::program!(main);

fn main(first: usize) {
    let Setup { lock, replies } = match setup(first) {
        Ok(setup) => setup,
        Err(error) => {
            println!("console: WRONG, could not start: {error:?}");
            return;
        }
    };
    let mut current = replies[0];
    loop {
        let got = match receive(SERVICE, current, 1, NEVER) {
            Ok(got) => got,
            Err(error) => {
                println!("console: WRONG, receiving gave {error:?}");
                return;
            }
        };
        let (_, cap) = from_message(&got.message);
        // Every request is a call: a message nobody waits on the answer of
        // could take input that no one would see.
        if !got.message.called() {
            if let Some(slot) = cap {
                let _ = delete(slot);
            }
            continue;
        }
        let held = STATE.with(lock, |s| {
            s.as_mut()
                .is_some_and(|s| s.message(&got.message, got.badge, cap, current))
        });
        if held {
            current = replies[usize::from(current == replies[0])];
        }
    }
}
