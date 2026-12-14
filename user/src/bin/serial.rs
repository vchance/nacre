//! Takes the first serial port as a driver would (`docs/devices.md`): asks for
//! its registers (AArch64) or I/O ports (x86-64) and its interrupt with the
//! device control in slot 0 (lent by root), and lets the port's transmit interrupt, which
//! needs nothing from outside the machine, wake it twice. Then gives the port
//! up and touches it once more, which must end this program.
//!
//! Where the port is, root does not say yet (it has no device tree or ACPI
//! tables to read): this program tries the places it has on the machines the
//! tests use.
//!
//! The kernel prints to the same port, which is allowed: this program only
//! adds a NUL byte, to have something transmitted, and interrupt enables.
#![no_std]
#![no_main]

use user::{
    BUDGET, Error, clock, create_notification, delete, device_memory, interrupt_ack,
    interrupt_bind, interrupt_create, ports_create, println, wait_until,
};

/// The device control.
const CONTROL: u64 = 0;
/// How long to wait for an interrupt.
const PATIENCE_NS: u64 = 5_000_000_000;

#[cfg(target_arch = "aarch64")]
mod port {
    use user::{Error, delete, map};

    const AT: usize = 0x4000_2000_0000;
    const DR: usize = 0x00;
    const IMSC: usize = 0x38;
    const ICR: usize = 0x44;
    const TRANSMIT: u32 = 1 << 5;
    /// The kernel's own RAM and interrupt controller on QEMU `virt`.
    pub const REFUSED_MEMORY: [usize; 2] = [0x4000_0000, 0x0800_0000];
    /// The timer's interrupt.
    pub const REFUSED_LINE: u64 = 27;

    fn write(register: usize, value: u32) {
        // SAFETY: a register of the PL011, mapped at `AT` as device memory.
        unsafe { ((AT + register) as *mut u32).write_volatile(value) };
    }

    /// The first PL011 and its interrupt: on QEMU `virt`, and on a
    /// Raspberry Pi 4, where the first of those addresses is RAM.
    const PORTS: [(usize, u64); 2] = [(0x0900_0000, 33), (0xfe20_1000, 153)];

    pub fn take(control: u64) -> Result<(u64, u64), Error> {
        let mut refused = Error::Invalid;
        for (base, line) in PORTS {
            match super::device_memory(control, base, 1) {
                Ok(memory) => {
                    map(memory, AT)?;
                    write(IMSC, 0);
                    return Ok((memory, line));
                }
                Err(error) => refused = error,
            }
        }
        Err(refused)
    }

    /// Ports are x86's alone.
    pub fn check_refusals(control: u64) -> bool {
        super::ports_create(control, 0x3f8, 8) == Err(Error::Invalid)
    }

    pub fn transmit_interrupt_on() {
        write(ICR, TRANSMIT);
        write(IMSC, TRANSMIT);
        write(DR, 0);
    }

    pub fn transmit_interrupt_off() {
        write(IMSC, 0);
        write(ICR, TRANSMIT);
    }

    pub fn give_up(memory: u64) -> Result<(), Error> {
        delete(memory)
    }

    /// Faults if the registers are no longer mapped.
    pub fn touch() {
        write(IMSC, 0);
    }
}

#[cfg(target_arch = "x86_64")]
mod port {
    use core::arch::asm;

    use user::{Error, delete};

    const BASE: u16 = 0x3f8;
    const DATA: u16 = BASE;
    const INTERRUPT_ENABLE: u16 = BASE + 1;
    const IDENTIFY: u16 = BASE + 2;
    const MODEM_CONTROL: u16 = BASE + 4;
    /// Ordinary RAM, and the I/O APIC.
    pub const REFUSED_MEMORY: [usize; 2] = [0x10_0000, 0xfec0_0000];
    /// The legacy timer's line, on a PC.
    pub const REFUSED_LINE: u64 = 2;

    fn write(port: u16, value: u8) {
        // SAFETY: a port this program holds, or one whose refusal, a fault,
        // is what is being tested; no memory is touched.
        unsafe { asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack)) };
    }

    fn read(port: u16) -> u8 {
        let value: u8;
        // SAFETY: as for `write`.
        unsafe { asm!("in al, dx", in("dx") port, out("al") value, options(nomem, nostack)) };
        value
    }

    pub fn take(control: u64) -> Result<(u64, u64), Error> {
        let ports = super::ports_create(control, BASE, 8)?;
        write(INTERRUPT_ENABLE, 0);
        // Data terminal ready, request to send, and OUT2, which a PC wires
        // to let the port's interrupt out.
        write(MODEM_CONTROL, 0x0b);
        // COM1's ISA interrupt request, which no machine here moves.
        Ok((ports, 4))
    }

    /// The interrupt controller's ports are the kernel's.
    pub fn check_refusals(control: u64) -> bool {
        super::ports_create(control, 0x20, 2) == Err(Error::NotPermitted)
    }

    pub fn transmit_interrupt_on() {
        write(DATA, 0);
        // "Transmitter empty", which it is at once or soon.
        write(INTERRUPT_ENABLE, 0b10);
    }

    pub fn transmit_interrupt_off() {
        // Reading the identification clears the transmit interrupt.
        read(IDENTIFY);
        write(INTERRUPT_ENABLE, 0);
    }

    pub fn give_up(ports: u64) -> Result<(), Error> {
        delete(ports)
    }

    /// Faults if the ports are no longer this program's.
    pub fn touch() {
        read(IDENTIFY);
    }
}

user::program!(main);

fn main(_: usize) {
    if let Err(error) = run() {
        println!("serial: WRONG, {error:?}");
    }
}

fn run() -> Result<(), Error> {
    // What the kernel keeps to itself.
    let refused = port::REFUSED_MEMORY
        .iter()
        .all(|&base| device_memory(CONTROL, base, 1) == Err(Error::NotPermitted))
        && interrupt_create(CONTROL, port::REFUSED_LINE) == Err(Error::NotPermitted)
        && port::check_refusals(CONTROL);
    if !refused {
        println!("serial: WRONG, something of the kernel's was not refused");
    }
    let (device, line) = port::take(CONTROL)?;
    let interrupt = interrupt_create(CONTROL, line)?;
    if interrupt_create(CONTROL, line) != Err(Error::Full) {
        println!("serial: WRONG, the line was given twice");
    }
    let fired = create_notification(BUDGET)?;
    interrupt_bind(interrupt, fired, 1)?;
    for _ in 0..2 {
        if wait_until(fired, 0, 0) != Err(Error::TimedOut) {
            println!("serial: WRONG, an interrupt nobody asked for");
        }
        port::transmit_interrupt_on();
        wait_until(fired, 0, clock() + PATIENCE_NS)?;
        port::transmit_interrupt_off();
        // Whatever arrived while the line was masked is cleared before the
        // acknowledgement unmasks it.
        let _ = wait_until(fired, 0, 0);
        interrupt_ack(interrupt)?;
    }
    println!("serial: woken by the transmit interrupt twice");
    delete(interrupt)?;
    port::give_up(device)?;
    println!("serial: touching the port after giving it up");
    port::touch();
    println!("serial: WRONG, the port could still be reached");
    Ok(())
}
