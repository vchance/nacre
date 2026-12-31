//! What to do about a CPU fault. Portable: the architecture code decodes the
//! hardware's report into `Fault` and keeps the registers to itself.
#![forbid(unsafe_code)]

use core::fmt::{self, Write};

use crate::arch;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    Execute,
}

#[derive(Clone, Copy, Debug)]
// `code` is only printed (via `Debug`): a fault handler is told the kind.
#[allow(dead_code)]
pub enum Fault {
    /// A memory access the hardware refused: unmapped, forbidden, misaligned
    /// or not backed by anything.
    Memory {
        address: usize,
        access: Access,
        /// Refused for want of a translation or of permission, so that an
        /// entry that allows the access lets a retry through. Not so for
        /// misalignment, a bad address or an abort from the bus.
        translation: bool,
    },
    IllegalInstruction,
    Breakpoint,
    Unknown {
        code: u64,
    },
}

/// What the architecture code should do next.
pub enum Action {
    /// Continue after the faulting instruction.
    Resume,
}

/// `registers` is only for printing. Only the kernel's own faults come here (a
/// program's are returned from the arch layer's `run` as `Trap::Fault`), so all
/// but a breakpoint are fatal.
pub fn handle(fault: Fault, registers: &dyn fmt::Display) -> Action {
    if !matches!(fault, Fault::Breakpoint) {
        arch::crash();
        crate::kmain::crash_output();
        // As in the panic handler.
        arch::serial_break(b"\x18\x1b[0m\r\n");
    }
    // A failed console write has nowhere to be reported.
    let _ = writeln!(arch::Console, "fault: {fault:x?}");
    match fault {
        Fault::Breakpoint => Action::Resume,
        _ => panic!("unrecoverable fault\n{registers}"),
    }
}
