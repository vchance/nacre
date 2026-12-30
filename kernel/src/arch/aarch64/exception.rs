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
    close_to_programs();
    // SAFETY: `vector_table` is a complete, 2 KiB aligned vector table.
    unsafe {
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

/// What a program may do without the kernel, set on every core whatever the
/// firmware or the reset left there (those values are UNKNOWN to the
/// architecture). `paging::install` sets the rest, in SCTLR_EL1.
fn close_to_programs() {
    // SAFETY: control registers of this core's EL1 and EL0; none changes what
    // the kernel, built soft float, does itself.
    unsafe {
        // Written whole: FP and SIMD on (FPEN), whose registers `user.s` saves,
        // and SVE (ZEN), SME (SMEN) and everything else off.
        asm!(
            "msr cpacr_el1, {t}",
            "isb",
            t = in(reg) 3u64 << 20,
            options(nostack),
        );
        // No counter and no timer at EL0 (EL0PCTEN, EL0VCTEN, EL0VTEN,
        // EL0PTEN): programs ask the kernel for the time, and the virtual
        // timer is the kernel's own. The event stream bits stay.
        asm!(
            "mrs {t}, cntkctl_el1",
            "bic {t}, {t}, #(3 << 0)",
            "bic {t}, {t}, #(3 << 8)",
            "msr cntkctl_el1, {t}",
            t = out(reg) _,
            options(nostack),
        );
        // The debug communications channel traps at EL0 (TDCC).
        asm!(
            "mrs {t}, mdscr_el1",
            "orr {t}, {t}, #(1 << 12)",
            "msr mdscr_el1, {t}",
            t = out(reg) _,
            options(nostack),
        );
        // The performance monitors, where the CPU has PMUv3 (PMUVer 0: none;
        // 0xf: its own kind, without this register).
        let debug: u64;
        asm!("mrs {}, id_aa64dfr0_el1", out(reg) debug, options(nomem, nostack));
        if !matches!((debug >> 8) & 0xf, 0 | 0xf) {
            asm!("msr pmuserenr_el0, xzr", options(nostack));
        }
        asm!("isb", options(nostack));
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
