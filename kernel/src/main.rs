#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

mod arch;
mod cap;
mod elf;
mod fault;
mod frames;
mod kmain;
mod mm;
mod object;
mod process;
mod space;
mod sync;
mod trap;

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    use core::fmt::Write;
    let _ = writeln!(arch::Console, "kernel panic: {info}");
    arch::halt()
}
