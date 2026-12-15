//! What each core keeps about itself for this architecture's code. Core 0's is
//! static, as it is used from the first moment; the others' are made at boot,
//! before they start (`smp`).

use core::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize};

use nacre_core::cores::BootCell;

use super::user::Context;

/// A cache line at least, as a core writes its own often.
#[repr(align(64))]
pub struct Local {
    pub ticks: AtomicU64,
    /// The program it runs, and its stack to come back to (`user`).
    pub current: AtomicPtr<Context>,
    pub kernel_sp: AtomicU64,
    /// The FPU state its registers hold, by token (`user`).
    pub fpu: AtomicU64,
    /// The top of its stack for exceptions; 0 for core 0, whose is in the
    /// linker script.
    pub exception_stack: AtomicU64,
    /// GICv3: its redistributor and affinity.
    pub redistributor: AtomicUsize,
    pub affinity: AtomicUsize,
    /// GICv2: its CPU interface, as a bit in the target lists.
    pub interface: AtomicUsize,
}

impl Local {
    pub const fn new() -> Self {
        Local {
            ticks: AtomicU64::new(0),
            current: AtomicPtr::new(core::ptr::null_mut()),
            kernel_sp: AtomicU64::new(0),
            fpu: AtomicU64::new(u64::MAX),
            exception_stack: AtomicU64::new(0),
            redistributor: AtomicUsize::new(0),
            affinity: AtomicUsize::new(0),
            interface: AtomicUsize::new(0),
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
