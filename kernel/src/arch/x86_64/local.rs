//! What each core keeps about itself for this architecture's code. Core 0's is
//! static, as it is used from the first moment; the others' are made at boot,
//! before they start (`smp`).

use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64};

use nacre_core::cores::BootCell;

use super::devices::RANGES;
use super::user::Context;

/// A cache line at least, as a core writes its own often.
#[repr(align(64))]
pub struct Local {
    /// The core's APIC ID, where interrupts to it are sent.
    pub apic_id: AtomicU32,
    /// Its logical destination, as the ICR's destination field takes it: in
    /// x2APIC mode its LDR, in xAPIC mode `1 << core` in the top byte for cores
    /// 0 to 7 (flat model), and 0, which no logical send reaches, otherwise.
    pub logical: AtomicU32,
    pub ticks: AtomicU64,
    /// The program it runs, and its stack to come back to (`user`).
    pub current: AtomicPtr<Context>,
    pub kernel_rsp: AtomicU64,
    /// The FPU state its registers hold, by token (`user`).
    pub fpu: AtomicU64,
    /// The I/O port ranges its bitmap permits (`devices`).
    pub ports: [AtomicU32; RANGES],
    /// An NMI can be sent to it (`stop`).
    pub stoppable: AtomicBool,
    /// It halted for a crash.
    pub stopped: AtomicBool,
}

impl Local {
    pub const fn new() -> Self {
        Local {
            apic_id: AtomicU32::new(u32::MAX),
            logical: AtomicU32::new(0),
            ticks: AtomicU64::new(0),
            current: AtomicPtr::new(core::ptr::null_mut()),
            kernel_rsp: AtomicU64::new(0),
            fpu: AtomicU64::new(u64::MAX),
            ports: [const { AtomicU32::new(0) }; RANGES],
            stoppable: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
        }
    }
}

static BOOT: Local = Local::new();
static OTHERS: BootCell<&'static [Local]> = BootCell::new();

/// Core `core`'s.
pub fn of(core: usize) -> &'static Local {
    match core {
        0 => &BOOT,
        _ => &OTHERS.get().expect("the other cores are not set up")[core - 1],
    }
}

/// Makes what cores 1 to `cores - 1` keep.
pub fn prepare(cores: usize) {
    OTHERS.set(crate::percore::slice(cores - 1, |_| Local::new()));
}

/// How many cores have one.
pub fn count() -> usize {
    1 + OTHERS.get().map_or(0, |others| others.len())
}
