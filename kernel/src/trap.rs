//! Why a program stopped running.
#![forbid(unsafe_code)]

use crate::fault::Fault;

pub enum Trap {
    Syscall { number: u64, argument: u64 },
    Fault(Fault),
}
