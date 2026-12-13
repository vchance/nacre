//! Our own GDT and IDT, and decoding x86 exceptions into the portable `Fault`.

use core::arch::{asm, global_asm};
use core::fmt;

use crate::fault::{self, Access, Action, Fault};

global_asm!(include_str!("vectors.s"));

const CODE_SELECTOR: u16 = 0x08;

/// Null, 64-bit code, data.
static mut GDT: [u64; 3] = [0, 0x00af_9a00_0000_ffff, 0x00cf_9200_0000_ffff];

#[repr(C)]
#[derive(Clone, Copy)]
struct Gate {
    offset_low: u16,
    selector: u16,
    stack_table: u8,
    kind: u8,
    offset_middle: u16,
    offset_high: u32,
    reserved: u32,
}

const EMPTY: Gate = Gate {
    offset_low: 0,
    selector: 0,
    stack_table: 0,
    kind: 0,
    offset_middle: 0,
    offset_high: 0,
    reserved: 0,
};

/// Only the CPU exceptions; interrupts are never enabled.
static mut IDT: [Gate; 32] = [EMPTY; 32];

#[repr(C, packed)]
struct TablePointer {
    limit: u16,
    base: u64,
}

unsafe extern "C" {
    static exception_stubs: [u64; 32];
}

/// Saved state, in the layout `vectors.s` and the CPU push it.
#[repr(C)]
struct Frame {
    /// r15 up to rax.
    registers: [u64; 15],
    vector: u64,
    error: u64,
    rip: u64,
    cs: u64,
    rflags: u64,
    rsp: u64,
    ss: u64,
}

impl fmt::Display for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const NAMES: [&str; 15] = [
            "r15", "r14", "r13", "r12", "r11", "r10", "r9", "r8", "rbp", "rdi", "rsi", "rdx",
            "rcx", "rbx", "rax",
        ];
        writeln!(f, "rip {:016x}  rsp {:016x}", self.rip, self.rsp)?;
        writeln!(f, "vector {}  error {:x}  rflags {:x}", self.vector, self.error, self.rflags)?;
        for (i, (name, value)) in NAMES.iter().zip(&self.registers).enumerate() {
            let end = if i % 3 == 2 { "\n" } else { "  " };
            write!(f, "{name:<3} {value:016x}{end}")?;
        }
        Ok(())
    }
}

/// Call once, on one core, with interrupts off.
pub fn init() {
    // SAFETY: nothing else touches the tables, which live for ever. The new
    // selectors describe the same flat memory the firmware used.
    unsafe {
        let gdt = TablePointer {
            limit: size_of::<[u64; 3]>() as u16 - 1,
            base: (&raw const GDT) as u64,
        };
        asm!(
            "lgdt [{gdt}]",
            "push {code}",
            "lea {tmp}, [rip + 2f]",
            "push {tmp}",
            "retfq",
            "2:",
            "mov ds, {data:x}",
            "mov es, {data:x}",
            "mov fs, {data:x}",
            "mov gs, {data:x}",
            "mov ss, {data:x}",
            gdt = in(reg) &gdt,
            code = const CODE_SELECTOR,
            data = in(reg) 0x10_u16,
            tmp = out(reg) _,
        );

        let idt = &mut *(&raw mut IDT);
        for (gate, &handler) in idt.iter_mut().zip(&*(&raw const exception_stubs)) {
            *gate = Gate {
                offset_low: handler as u16,
                selector: CODE_SELECTOR,
                stack_table: 0,
                // Present, ring 0, interrupt gate.
                kind: 0x8e,
                offset_middle: (handler >> 16) as u16,
                offset_high: (handler >> 32) as u32,
                reserved: 0,
            };
        }
        let pointer = TablePointer {
            limit: size_of::<[Gate; 32]>() as u16 - 1,
            base: (&raw const IDT) as u64,
        };
        asm!("lidt [{}]", in(reg) &pointer, options(readonly, nostack));
    }
}

fn decode(frame: &Frame) -> Fault {
    match frame.vector {
        3 => Fault::Breakpoint,
        6 => Fault::IllegalInstruction,
        14 => {
            let address: usize;
            // SAFETY: reading CR2, which holds the faulting address.
            unsafe { asm!("mov {}, cr2", out(reg) address, options(nomem, nostack)) };
            let access = if frame.error & (1 << 4) != 0 {
                Access::Execute
            } else if frame.error & (1 << 1) != 0 {
                Access::Write
            } else {
                Access::Read
            };
            Fault::Memory { address, access }
        }
        vector => Fault::Unknown { code: vector },
    }
}

#[unsafe(no_mangle)]
extern "sysv64" fn arch_exception(frame: &mut Frame) {
    match fault::handle(decode(frame), frame) {
        // `int3` already leaves RIP on the next instruction.
        Action::Resume => {}
    }
}
