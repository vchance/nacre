//! Our own GDT and IDT, and decoding x86 exceptions into the portable `Fault`.

use core::arch::{asm, global_asm};
use core::fmt;

use crate::fault::{self, Access, Action, Fault};
use crate::raw_cell::RawCell;

use nacre_core::cores::BootCell;

use super::{ioapic, timer, user};

global_asm!(
    include_str!("vectors.s"),
    user_code = const USER_CODE_SELECTOR,
    user_data = const USER_DATA_SELECTOR,
);

const CODE_SELECTOR: u16 = 0x08;
// The low two bits are the ring they are used from. SYSRET fixes the order:
// user data, then user code, 8 bytes apart after the kernel's pair.
pub const USER_DATA_SELECTOR: u16 = 0x18 | 3;
pub const USER_CODE_SELECTOR: u16 = 0x20 | 3;

/// What a `SYSCALL` leaves in `Frame::vector`, which marks it as one.
pub const SYSTEM_CALL: u64 = 0x100;
// Past every vector: one in the devices' range would be taken for a line's
// interrupt at each call.
const _: () = assert!(SYSTEM_CALL > 0xff);

/// Null, kernel code and data, user data and code, two slots for the task
/// state segment, and one whose limit is the core's number. The GDT every core
/// has a copy of: `init` fills in the last three.
const GDT: [u64; GDT_ENTRIES] = [
    0,
    0x00af_9a00_0000_ffff,
    0x00cf_9200_0000_ffff,
    0x00cf_f200_0000_ffff,
    0x00af_fa00_0000_ffff,
    0,
    0,
    0,
];

const GDT_ENTRIES: usize = 8;

/// The selector of the descriptor whose limit is the number of the core whose
/// table it is in, which `timer::core_id` reads with `lsl`.
pub const CORE_SELECTOR: u16 = 0x38;

const TASK_SELECTOR: u16 = 0x28;

/// Names the stack for traps from programs, and a separate one so that a kernel
/// stack overflow can still be reported.
#[repr(C, packed)]
struct TaskState {
    reserved0: u32,
    privilege_stacks: [u64; 3],
    reserved1: u64,
    interrupt_stacks: [u64; 7],
    reserved2: [u16; 5],
    io_map: u16,
    /// The I/O permission bitmap: a bit per port, set to deny, and the byte of
    /// ones the CPU wants after it. See `ports`.
    ports: [u8; PORT_BITMAP],
}

const PORT_BITMAP: usize = (1 << 16) / 8 + 1;

/// What `syscall_entry` finds through GS: the kernel stack to switch to, and a
/// place to park the program's stack pointer while it does.
#[repr(C, align(64))]
struct SyscallData {
    kernel_rsp: u64,
    user_rsp: u64,
}

const EFER: u32 = 0xc000_0080;
const STAR: u32 = 0xc000_0081;
const LSTAR: u32 = 0xc000_0082;
const FMASK: u32 = 0xc000_0084;
const KERNEL_GS_BASE: u32 = 0xc000_0102;

/// Flags SYSCALL clears on entry: interrupts (the stub has no safe stack
/// until it switches), and a program's direction, single-step, nested-task,
/// resume and alignment-check (SMAP override) flags.
const SYSCALL_MASK: u64 = 0x0200 | 0x0400 | 0x0100 | 0x4000 | 0x1_0000 | 0x4_0000;

/// # Safety
/// Writing an MSR must be valid for `msr`.
unsafe fn wrmsr(msr: u32, value: u64) {
    // SAFETY: the caller's promise.
    unsafe {
        asm!("wrmsr", in("ecx") msr, in("eax") value as u32, in("edx") (value >> 32) as u32, options(nomem, nostack))
    };
}

/// Turns on SYSCALL for this core: `syscall_entry` takes the calls, on the
/// same stack as traps from programs. KERNEL_GS_BASE points at where the entry
/// finds it, swapped in with SWAPGS for the few instructions that need it.
///
/// # Safety
/// Once per core, after its task state is set up, with interrupts off.
unsafe fn enable_system_calls(tables: *mut Tables) {
    // SAFETY: the MSRs are the architectural ones; the selectors match the GDT.
    unsafe {
        (*tables).syscall.kernel_rsp = (*tables).task.privilege_stacks[0];
        let (low, high): (u32, u32);
        asm!("rdmsr", in("ecx") EFER, out("eax") low, out("edx") high, options(nomem, nostack));
        wrmsr(EFER, u64::from(high) << 32 | u64::from(low) | 1);
        // SYSCALL loads CS from bits 32-47 (SS is the next slot); SYSRET
        // loads SS from bits 48-63 plus 8 and CS plus 16.
        // SYSRET takes SS from this plus 8 and CS from this plus 16. Intel
        // sets both selectors' privilege to 3 itself; AMD leaves SS's as
        // given, and IRETQ later refuses the SS an interrupt then saves.
        wrmsr(STAR, 0x13 << 48 | u64::from(CODE_SELECTOR) << 32);
        wrmsr(LSTAR, syscall_entry as *const () as u64);
        wrmsr(FMASK, SYSCALL_MASK);
        wrmsr(KERNEL_GS_BASE, (&raw const (*tables).syscall) as u64);
    }
}

/// The tables one core has to itself.
#[repr(C, align(64))]
struct Tables {
    gdt: [u64; GDT_ENTRIES],
    syscall: SyscallData,
    task: TaskState,
}

/// Core 0's, used before there is anywhere to take memory from.
static BOOT_TABLES: RawCell<Tables> = RawCell::new(Tables {
    gdt: GDT,
    syscall: SyscallData {
        kernel_rsp: 0,
        user_rsp: 0,
    },
    task: TaskState {
        reserved0: 0,
        privilege_stacks: [0; 3],
        reserved1: 0,
        interrupt_stacks: [0; 7],
        reserved2: [0; 5],
        io_map: core::mem::offset_of!(TaskState, ports) as u16,
        ports: [0xff; PORT_BITMAP],
    },
});

/// Cores 1 and up's, made before they start.
static OTHER_TABLES: BootCell<&'static [RawCell<Tables>]> = BootCell::new();

fn tables(core: usize) -> *mut Tables {
    match core {
        0 => BOOT_TABLES.get(),
        _ => OTHER_TABLES.get().expect("the other cores are not set up")[core - 1].get(),
    }
}

/// For page faults and traps from programs.
const FAULT_STACK: usize = 16 * 1024;
/// For double faults, NMIs and machine checks.
const SMALL_STACK: usize = 8 * 1024;

/// Makes the tables and exception stacks of cores 1 to `cores - 1`, which
/// `init` on each of them then loads.
pub fn prepare(cores: usize) {
    // SAFETY: all zero bytes are a valid `Tables`, which is plain integers.
    let others: &'static [RawCell<Tables>] = unsafe { crate::percore::zeroed(cores - 1) };
    for each in others {
        let each = each.get();
        let fault = crate::percore::stack(FAULT_STACK) as u64;
        let stacks = [
            fault,
            crate::percore::stack(SMALL_STACK) as u64,
            crate::percore::stack(SMALL_STACK) as u64,
            crate::percore::stack(SMALL_STACK) as u64,
            0,
            0,
            0,
        ];
        // SAFETY: the core that will use these has not started; only this one
        // reaches them.
        unsafe {
            (*each).gdt = GDT;
            (*each).task.io_map = core::mem::offset_of!(TaskState, ports) as u16;
            (&raw mut (*each).task.ports)
                .cast::<u8>()
                .write_bytes(0xff, PORT_BITMAP);
            (*each).task.privilege_stacks = [fault, 0, 0];
            (*each).task.interrupt_stacks = stacks;
        }
    }
    OTHER_TABLES.set(others);
}

/// Lets programs on `core`, which this runs on, use the `count` ports from
/// `first`, or stops them.
pub fn permit_ports(core: usize, first: u16, count: u16, allow: bool) {
    let first = usize::from(first);
    for port in first..(first + usize::from(count)).min(1 << 16) {
        // SAFETY: a byte of this core's own bitmap, which only this core
        // writes, in the kernel; the CPU reads it at each port instruction.
        unsafe {
            let byte = (&raw mut (*tables(core)).task.ports)
                .cast::<u8>()
                .add(port / 8);
            let bit = 1 << (port % 8);
            byte.write(if allow {
                byte.read() & !bit
            } else {
                byte.read() | bit
            });
        }
    }
}

/// An exception stack with an unmapped guard page below it, so that running
/// off its end faults rather than corrupting the stack before it.
#[repr(C, align(4096))]
struct FaultStack<const SIZE: usize> {
    guard: [u8; 4096],
    memory: [u8; SIZE],
}

impl<const SIZE: usize> FaultStack<SIZE> {
    const NEW: Self = FaultStack {
        guard: [0; 4096],
        memory: [0; SIZE],
    };
}

// Core 0's stacks; the others' come from `percore`.

/// For page faults and traps from programs.
static FAULT_STACKS: RawCell<FaultStack<FAULT_STACK>> = RawCell::new(FaultStack::NEW);
/// For double faults alone, so that overflowing the stack above, which
/// faults, can still be reported rather than triple-faulting.
static DOUBLE_FAULT_STACKS: RawCell<FaultStack<SMALL_STACK>> = RawCell::new(FaultStack::NEW);

/// For non-maskable interrupts, which can arrive at any instruction, including
/// the few after SYSCALL where RSP is still the program's.
static NMI_STACKS: RawCell<FaultStack<SMALL_STACK>> = RawCell::new(FaultStack::NEW);
/// For machine checks, which are as unpredictable.
static MACHINE_CHECK_STACKS: RawCell<FaultStack<SMALL_STACK>> = RawCell::new(FaultStack::NEW);

/// The guard page of each of core 0's exception stacks.
pub fn guard_pages() -> impl Iterator<Item = usize> {
    // SAFETY: only addresses are taken.
    unsafe {
        [
            (&raw const (*FAULT_STACKS.get()).guard) as usize,
            (&raw const (*DOUBLE_FAULT_STACKS.get()).guard) as usize,
            (&raw const (*NMI_STACKS.get()).guard) as usize,
            (&raw const (*MACHINE_CHECK_STACKS.get()).guard) as usize,
        ]
    }
    .into_iter()
}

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

/// The CPU exceptions and the timer.
static IDT: RawCell<[Gate; 256]> = RawCell::new([EMPTY; 256]);

#[repr(C, packed)]
struct TablePointer {
    limit: u16,
    base: u64,
}

unsafe extern "C" {
    static exception_stubs: [u64; 32];
    static device_stubs: [u64; ioapic::LINES];
    fn syscall_entry();
    fn timer_stub();
    fn spurious_stub();
    fn kick_stub();
}

/// Saved state, in the layout `vectors.s` and the CPU push it.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Frame {
    /// r15 up to rax.
    pub registers: [u64; 15],
    pub vector: u64,
    pub error: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

impl Frame {
    pub const R13: usize = 2;
    pub const R12: usize = 3;
    pub const R10: usize = 5;
    pub const R9: usize = 6;
    pub const R8: usize = 7;
    pub const RDI: usize = 9;
    pub const RSI: usize = 10;
    pub const RDX: usize = 11;
    pub const RAX: usize = 14;
    pub const ZERO: Frame = Frame {
        registers: [0; 15],
        vector: 0,
        error: 0,
        rip: 0,
        cs: 0,
        rflags: 0,
        rsp: 0,
        ss: 0,
    };
}

impl fmt::Display for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const NAMES: [&str; 15] = [
            "r15", "r14", "r13", "r12", "r11", "r10", "r9", "r8", "rbp", "rdi", "rsi", "rdx",
            "rcx", "rbx", "rax",
        ];
        writeln!(f, "rip {:016x}  rsp {:016x}", self.rip, self.rsp)?;
        writeln!(
            f,
            "vector {}  error {:x}  rflags {:x}",
            self.vector, self.error, self.rflags
        )?;
        for (i, (name, value)) in NAMES.iter().zip(&self.registers).enumerate() {
            let end = if i % 3 == 2 { "\n" } else { "  " };
            write!(f, "{name:<3} {value:016x}{end}")?;
        }
        Ok(())
    }
}

/// Call once on each core, with interrupts off; core 0 first, which also
/// builds the shared interrupt table.
pub fn init(core: usize) {
    let tables = tables(core);
    // SAFETY: nothing else touches this core's tables, which live for ever. The
    // new selectors describe the same flat memory the firmware used.
    unsafe {
        if core == 0 {
            let fault = FAULT_STACKS.get().add(1) as u64;
            (*tables).task.interrupt_stacks = [
                fault,
                DOUBLE_FAULT_STACKS.get().add(1) as u64,
                NMI_STACKS.get().add(1) as u64,
                MACHINE_CHECK_STACKS.get().add(1) as u64,
                0,
                0,
                0,
            ];
            (*tables).task.privilege_stacks = [fault, 0, 0];
        }
        let base = (&raw const (*tables).task) as u64;
        // Present, available 64-bit task state segment.
        (*tables).gdt[5] = (size_of::<TaskState>() as u64 - 1)
            | ((base & 0x00ff_ffff) << 16)
            | (0x89 << 40)
            | ((base & 0xff00_0000) << 32);
        (*tables).gdt[6] = base >> 32;
        // A data segment of ring 0 whose limit, in bytes, is the core's number.
        assert!(core < 1 << 20, "no descriptor limit holds this core's number");
        let number = core as u64;
        (*tables).gdt[7] = (number & 0xffff) | 0x92 << 40 | (number >> 16) << 48;

        let gdt = TablePointer {
            limit: size_of::<[u64; GDT_ENTRIES]>() as u16 - 1,
            base: (&raw const (*tables).gdt) as u64,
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
        // No hardware breakpoint is set on this core, whatever firmware left:
        // a debug exception in ring 0 on a program's stack, after `SYSCALL`,
        // needs one, and no call lets a program set one.
        // SAFETY: writing zero to DR7 only disables breakpoints; this runs
        // in ring 0 and touches no memory.
        asm!("mov dr7, {0}", in(reg) 0_u64, options(nostack, nomem, preserves_flags));
        enable_system_calls(tables);

        if core == 0 {
            let idt = &mut *IDT.get();
            let stubs = &*(&raw const exception_stubs);
            for (vector, (gate, &handler)) in idt.iter_mut().zip(stubs).enumerate() {
                *gate = Gate {
                    offset_low: handler as u16,
                    selector: CODE_SELECTOR,
                    // Page faults run on a separate stack, and double faults,
                    // NMIs and machine checks each on another, so that none
                    // depends on the stack it interrupted.
                    stack_table: match vector {
                        14 => 1,
                        8 => 2,
                        2 => 3,
                        18 => 4,
                        _ => 0,
                    },
                    // Present, ring 0, interrupt gate.
                    kind: 0x8e,
                    offset_middle: (handler >> 16) as u16,
                    offset_high: (handler >> 32) as u32,
                    reserved: 0,
                };
            }
            for (vector, stub) in [
                (timer::VECTOR, timer_stub as *const ()),
                (timer::SPURIOUS, spurious_stub as *const ()),
                (timer::KICK, kick_stub as *const ()),
            ] {
                let handler = stub as u64;
                idt[vector as usize] = Gate {
                    offset_low: handler as u16,
                    selector: CODE_SELECTOR,
                    stack_table: 0,
                    kind: 0x8e,
                    offset_middle: (handler >> 16) as u16,
                    offset_high: (handler >> 32) as u32,
                    reserved: 0,
                };
            }
            let devices = &*(&raw const device_stubs);
            for (line, &handler) in devices.iter().enumerate() {
                idt[ioapic::VECTOR as usize + line] = Gate {
                    offset_low: handler as u16,
                    selector: CODE_SELECTOR,
                    stack_table: 0,
                    kind: 0x8e,
                    offset_middle: (handler >> 16) as u16,
                    offset_high: (handler >> 32) as u32,
                    reserved: 0,
                };
            }
        }
        let pointer = TablePointer {
            limit: size_of::<[Gate; 256]>() as u16 - 1,
            base: IDT.get() as u64,
        };
        asm!("lidt [{}]", in(reg) &pointer, options(readonly, nostack));
    }
}

pub fn decode(frame: &Frame) -> Fault {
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
            // Reserved bit, protection key and SGX violations are not
            // cured by the entry's permissions.
            let translation = frame.error & (1 << 3 | 1 << 5 | 1 << 15) == 0;
            Fault::Memory {
                address,
                access,
                translation,
            }
        }
        vector => Fault::Unknown { code: vector },
    }
}

#[unsafe(no_mangle)]
extern "sysv64" fn arch_exception(frame: &mut Frame) {
    // Double faults, NMIs and machine checks are fatal, and they arrive on
    // their own stacks at any instruction, from the kernel or a program. They
    // must not reach `user::trapped`, which would take one that hit a program
    // as that program's trap and leave this stack for good, with NMIs still
    // blocked. Nothing on this path trusts the interrupted RSP or GS base: an
    // NMI right after SYSCALL finds RSP still the program's, and between the
    // two SWAPGS of `syscall_entry` finds GS swapped. The stubs do not use
    // SWAPGS (the CPU does not tell them which state they interrupted, and an
    // NMI between a SWAPGS and the next instruction would make a guess from
    // CS wrong), `core_id` reads the APIC, and the handler only prints and
    // panics.
    // After a crash an NMI is the order to stop (`stop`): the core halts here,
    // whatever it was doing, the firmware's own code included.
    if frame.vector == 2 && super::stop::nmi() {
        return;
    }
    if matches!(frame.vector, 2 | 8 | 18) {
        match fault::handle(decode(frame), frame) {
            Action::Resume => {}
        }
        return;
    }
    let device = ioapic::line_of(frame.vector);
    if let Some(line) = device {
        ioapic::interrupt(line);
    }
    let timer = matches!(frame.vector, timer::VECTOR | timer::KICK);
    if timer {
        timer::interrupt(frame.vector == timer::VECTOR);
    }
    if frame.cs & 3 == 3 {
        user::trapped(frame);
    }
    if timer || device.is_some() {
        return;
    }
    match fault::handle(decode(frame), frame) {
        // `int3` already leaves RIP on the next instruction.
        Action::Resume => {}
    }
}
