//! Why a program stopped running.
#![forbid(unsafe_code)]

use nacre_core::scheduler::WORDS;

use crate::fault::Fault;

pub enum Trap {
    /// `number` and eight arguments, from the program's registers.
    Syscall {
        number: u64,
        args: [u64; WORDS],
    },
    /// An interrupt: the timer, or another core.
    Interrupt,
    Fault(Fault),
}
