//! The message-interrupt test (ABI 5.2). Takes one interrupt from an Intel
//! 82574 (QEMU's `e1000e`), which has both an MSI and an MSI-X capability: by
//! the default `MESSAGE` (MSI-X first, as before 5.2) and by `message::MSI`.
//! A cause is raised by the card's own register, written from the card's data
//! sheet ("Intel 82574 GbE Controller family datasheet", the interrupt
//! registers): ICR 0xC0 (read clears), ICS 0xC8 (write raises a cause), IMS
//! 0xD0 (enable), IMC 0xD8 (disable), IVAR 0xE4 (the MSI-X routing: bits 18:16
//! the vector of the "other" cause, bit 19 says it is valid). The cause used is
//! link status change (bit 2); the card sets "other" (bit 24) beside it.
#![no_std]
#![no_main]

use user::mapping::Spot;
use user::{
    clock, create_notification, dma_attach, dma_create, interrupt_ack, interrupt_bind, map, message,
    message_msi, println, wait_until, BUDGET,
};

user::program!(main);

const FUNCTION: u64 = 0;
const BAR: u64 = 1;
const BAR_AT: Spot = user::spot!(0x5000_0000, 128 << 10);
const ICR: usize = 0xc0;
const ICS: usize = 0xc8;
const IMS: usize = 0xd0;
const IMC: usize = 0xd8;
const IVAR: usize = 0xe4;
const LSC: u32 = 1 << 2;
const OTHER: u32 = 1 << 24;
const WAIT_NS: u64 = 500_000_000;

fn write(offset: usize, value: u32) {
    // SAFETY: the card's registers, mapped at `BAR_AT`, 128 KiB; every offset used is below that.
    unsafe { ((BAR_AT.here() + offset) as *mut u32).write_volatile(value) }
}

fn read(offset: usize) -> u32 {
    // SAFETY: as `write`.
    unsafe { ((BAR_AT.here() + offset) as *const u32).read_volatile() }
}

/// Arms `interrupt`, raises the link status cause, waits for the message.
fn take(name: &str, interrupt: Result<u64, user::Error>, routed_by_ivar: bool) -> bool {
    // The card says which kind carried it: with MSI-X routing it sets "other" (bit 24) beside the link
    // cause; with MSI it does not. A wrong default kind would show here.
    let Ok(interrupt) = interrupt else {
        println!("msitest: {name}: MESSAGE refused");
        return false;
    };
    let Ok(note) = create_notification(BUDGET) else {
        println!("msitest: {name}: no notification");
        return false;
    };
    if interrupt_bind(interrupt, note, 1).is_err() {
        println!("msitest: {name}: the interrupt could not be bound");
        return false;
    }
    write(IMC, u32::MAX);
    let _ = read(ICR);
    if routed_by_ivar {
        // MSI-X: the card sends nothing until a cause names a vector.
        write(IVAR, 1 << 19);
        write(IMS, LSC | OTHER);
    } else {
        write(IVAR, 0);
        write(IMS, LSC);
    }
    write(ICS, LSC);
    let taken = wait_until(note, 1, clock().saturating_add(WAIT_NS)).is_ok();
    let cause = read(ICR);
    write(IMC, u32::MAX);
    let _ = interrupt_ack(interrupt);
    let kind_right = (cause & OTHER != 0) == routed_by_ivar;
    if taken && !kind_right {
        println!("msitest: {name}: taken, but by the wrong kind (cause {cause:#x})");
        return false;
    }
    if taken {
        println!("msitest: {name}: interrupt taken (cause {cause:#x})");
    } else {
        println!("msitest: {name}: NO interrupt within 500 ms (cause {cause:#x})");
    }
    taken
}

fn main(pages: usize) {
    let length = pages * 4096;
    if length != 128 << 10 || map(BAR, BAR_AT.at(length)).is_err() {
        println!("msitest: the card's registers could not be mapped");
        return;
    }
    let Ok(space) = dma_create(BUDGET) else {
        println!("msitest: no DMA space");
        return;
    };
    // The card writes its message as a bus master: it must be attached.
    if dma_attach(space, FUNCTION).is_err() {
        println!("msitest: the function could not be attached");
        return;
    }
    let both = take("msix (default)", message(FUNCTION), true) & take("msi", message_msi(FUNCTION), false);
    println!("msitest: {}", if both { "both taken" } else { "FAILED" });
}

const _: () = assert!(user::mapping::apart(&[&[BAR_AT]]));
