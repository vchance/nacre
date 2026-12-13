//! Why a program stopped running.
#![forbid(unsafe_code)]

use crate::fault::Fault;

pub enum Trap {
    /// `number` and up to three arguments, from the program's registers.
    Syscall {
        number: u64,
        args: [u64; 3],
    },
    /// The timer interrupted it.
    Timer,
    Fault(Fault),
}
