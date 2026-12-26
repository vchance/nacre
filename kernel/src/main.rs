#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

mod arch;
#[cfg(feature = "bench")]
mod bench;
mod fault;
mod frames;
mod irq;
mod kmain;
mod linear;
mod machine;
mod mm;
mod percore;
mod process;
mod raw_cell;
mod services;
#[cfg(feature = "pan-test")]
mod space;
mod trap;
mod window;

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    use core::fmt::Write;
    arch::crash();
    let _ = writeln!(arch::Console, "kernel panic: {info}");
    #[cfg(target_arch = "x86_64")]
    arch::panicked(info);
    arch::halt()
}
