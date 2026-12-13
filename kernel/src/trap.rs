//! Why a program stopped running.
#![forbid(unsafe_code)]

use crate::fault::Fault;

pub enum Trap {
    /// `number` and up to four arguments, from the program's registers.
    Syscall {
        number: u64,
        args: [u64; 4],
    },
    /// An interrupt: the timer, or another core.
    Interrupt,
    Fault(Fault),
}
