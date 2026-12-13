//! AArch64 on the QEMU `virt` machine.

mod exception;
mod fdt;
pub mod paging;
mod timer;
mod user;

use core::arch::{asm, global_asm};
use core::fmt;

global_asm!(include_str!("boot.s"));

pub const NAME: &str = "aarch64";
pub const ELF_MACHINE: u16 = 183;

/// PL011 UART data and flag registers on QEMU `virt`.
const UART_DR: *mut u32 = 0x0900_0000 as *mut u32;
const UART_FR: *const u32 = 0x0900_0018 as *const u32;
const UART_FR_TXFF: u32 = 1 << 5;

pub struct Console;

impl fmt::Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            // SAFETY: fixed device registers on `virt`. The MMU is either off or maps
            // this page to itself as device memory.
            unsafe {
                while UART_FR.read_volatile() & UART_FR_TXFF != 0 {}
                UART_DR.write_volatile(u32::from(byte));
            }
        }
        Ok(())
    }
}

/// Faults on purpose: one breakpoint that returns, then a fatal bad read.
#[cfg(feature = "fault-test")]
pub fn test_faults() {
    use fmt::Write;
    // SAFETY: the handler resumes after `brk`.
    unsafe { asm!("brk #0") };
    let _ = writeln!(Console, "resumed after breakpoint");
    // SAFETY: this address is past the RAM of any machine the run script
    // starts, so the load faults and never completes.
    unsafe { asm!("ldr {v}, [{a}]", v = out(reg) _, a = in(reg) 0x4_0000_0000_u64) };
}

pub use paging::free_memory;
pub use timer::start as start_timer;
pub use user::{Context, run, sync_code};

pub fn protect_memory() {
    paging::init();
}

pub fn halt() -> ! {
    loop {
        // SAFETY: `wfe` only waits for an event.
        unsafe { asm!("wfe", options(nomem, nostack)) };
    }
}

#[unsafe(no_mangle)]
extern "C" fn arch_start() -> ! {
    exception::init();
    crate::kmain::kmain()
}
