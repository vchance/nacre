//! Decodes AArch64 exceptions into the portable `Fault`.

use core::arch::{asm, global_asm};
use core::fmt;

use crate::fault::{self, Access, Action, Fault};

use super::{timer, user};

global_asm!(include_str!("vectors.s"));

/// Saved state, in the layout `vectors.s` writes.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Frame {
    pub x: [u64; 31],
    pub elr: u64,
    pub spsr: u64,
    pub esr: u64,
    pub far: u64,
}

impl Frame {
    pub const ZERO: Frame = Frame {
        x: [0; 31],
        elr: 0,
        spsr: 0,
        esr: 0,
        far: 0,
    };
}

impl fmt::Display for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "pc   {:016x}  spsr {:016x}", self.elr, self.spsr)?;
        writeln!(f, "esr  {:016x}  far  {:016x}", self.esr, self.far)?;
        for (i, value) in self.x.iter().enumerate() {
            let end = if i % 3 == 2 { "\n" } else { "  " };
            write!(f, "x{i:<3} {value:016x}{end}")?;
        }
        Ok(())
    }
}

pub fn init() {
    // SAFETY: `vector_table` is a complete, 2 KiB aligned vector table. Turning
    // on FP and SIMD (CPACR_EL1.FPEN) is for programs, whose registers
    // `user.s` saves; the kernel is built soft float.
    unsafe {
        asm!(
            "mrs {t}, cpacr_el1",
            "orr {t}, {t}, #(3 << 20)",
            "msr cpacr_el1, {t}",
            "isb",
            t = out(reg) _,
            options(nostack),
        );
        asm!(
            "adrp {t}, vector_table",
            "add {t}, {t}, :lo12:vector_table",
            "msr vbar_el1, {t}",
            "isb",
            t = out(reg) _,
            options(nostack),
        );
    }
}

pub fn decode(frame: &Frame) -> Fault {
    let class = (frame.esr >> 26) & 0x3f;
    let address = frame.far as usize;
    // The fault status code of an abort: translation (levels 0 to 3), access
    // flag and permission faults.
    let translation = matches!(frame.esr & 0x3f, 0x04..=0x07 | 0x09..=0x0b | 0x0d..=0x0f);
    match class {
        0x00 => Fault::IllegalInstruction,
        0x20 | 0x21 => Fault::Memory {
            address,
            access: Access::Execute,
            translation,
        },
        0x24 | 0x25 => {
            let write = frame.esr & (1 << 6) != 0;
            let access = if write { Access::Write } else { Access::Read };
            Fault::Memory {
                address,
                access,
                translation,
            }
        }
        0x3c => Fault::Breakpoint,
        _ => Fault::Unknown { code: frame.esr },
    }
}

#[unsafe(no_mangle)]
extern "C" fn arch_exception(frame: &mut Frame, vector: u64) {
    // From a 64-bit program: a synchronous exception, or an IRQ.
    match vector {
        8 => user::trapped(frame, false),
        9 => {
            timer::interrupt();
            user::trapped(frame, true)
        }
        _ => {}
    }
    // Only synchronous exceptions (every fourth entry) have a meaningful ESR.
    let fault = if vector % 4 == 0 {
        decode(frame)
    } else {
        Fault::Unknown { code: vector }
    };
    match fault::handle(fault, frame) {
        // `brk` leaves ELR on itself; instructions are 4 bytes.
        Action::Resume => frame.elr += 4,
    }
}
