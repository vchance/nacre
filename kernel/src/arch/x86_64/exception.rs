//! Our own GDT and IDT, and decoding x86 exceptions into the portable `Fault`.

use core::arch::{asm, global_asm};
use core::fmt;

use crate::fault::{self, Access, Action, Fault};

global_asm!(include_str!("vectors.s"));

const CODE_SELECTOR: u16 = 0x08;

/// Null, 64-bit code, data, and two slots for the task state segment.
static mut GDT: [u64; 5] = [0, 0x00af_9a00_0000_ffff, 0x00cf_9200_0000_ffff, 0, 0];

const TASK_SELECTOR: u16 = 0x18;

/// Only used to name a separate stack, so that a stack overflow can still be
/// reported.
#[repr(C, packed)]
struct TaskState {
    reserved0: u32,
    privilege_stacks: [u64; 3],
    reserved1: u64,
    interrupt_stacks: [u64; 7],
    reserved2: [u16; 5],
    io_map: u16,
}

static mut TASK: TaskState = TaskState {
    reserved0: 0,
    privilege_stacks: [0; 3],
    reserved1: 0,
    interrupt_stacks: [0; 7],
    reserved2: [0; 5],
    io_map: size_of::<TaskState>() as u16,
};

#[repr(C, align(16))]
struct FaultStack([u8; 16 * 1024]);

static mut FAULT_STACK: FaultStack = FaultStack([0; 16 * 1024]);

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
        TASK.interrupt_stacks[0] = (&raw mut FAULT_STACK).add(1) as u64;
        let base = (&raw const TASK) as u64;
        // Present, available 64-bit task state segment.
        GDT[3] = (size_of::<TaskState>() as u64 - 1)
            | ((base & 0x00ff_ffff) << 16)
            | (0x89 << 40)
            | ((base & 0xff00_0000) << 32);
        GDT[4] = base >> 32;

        let gdt = TablePointer {
            limit: size_of::<[u64; 5]>() as u16 - 1,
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
        asm!("ltr {0:x}", in(reg) TASK_SELECTOR, options(nostack));

        let idt = &mut *(&raw mut IDT);
        let stubs = &*(&raw const exception_stubs);
        for (vector, (gate, &handler)) in idt.iter_mut().zip(stubs).enumerate() {
            *gate = Gate {
                offset_low: handler as u16,
                selector: CODE_SELECTOR,
                // Double and page faults run on the separate stack.
                stack_table: u8::from(vector == 8 || vector == 14),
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
