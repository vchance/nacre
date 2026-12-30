//! Floating point and SIMD state. Programs may use x87, SSE and AVX; the kernel
//! itself never does (its target is soft-float), so its code leaves the
//! registers as the last program set them and only the switches between
//! programs need to save and restore them: `run` brackets each stretch of a
//! program's execution with `restore` and `save`.
//!
//! XSAVE is used where the CPU has it, with XSAVEOPT where that too exists, so
//! unused components cost nothing; otherwise FXSAVE, which covers x87 and SSE.

use core::arch::asm;
use core::arch::x86_64::{__cpuid, __cpuid_count};
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};

const FXSAVE: u8 = 1;
const XSAVE: u8 = 2;
const XSAVEOPT: u8 = 3;

/// How state is saved, once `enable` has run on core 0.
static MODE: AtomicU8 = AtomicU8::new(0);
/// The XCR0 components saved, with XSAVE.
static MASK: AtomicU64 = AtomicU64::new(0);
/// The CPU restores the x87 pointers only with an exception pending, so
/// `restore` clears them itself. Set by `enable` on core 0.
static CLEAR_POINTERS: AtomicBool = AtomicBool::new(false);
/// What `restore` loads to set the x87 data pointer: kernel memory, mapped for
/// good, with nothing in it to keep from anyone.
static NOTHING: u32 = 0;

/// The x87, SSE and AVX components: all of XCR0 the kernel turns on.
const X87: u64 = 1;
const SSE: u64 = 2;
const AVX: u64 = 4;

/// Room for the legacy area, header and AVX's upper halves: 832 bytes.
const SIZE: usize = 1024;

/// A program's saved state, in the CPU's own format, which wants 64-byte
/// alignment.
#[repr(C, align(64))]
#[derive(Clone)]
pub struct State([u8; SIZE]);

impl State {
    /// The state of a fresh program: the CPU's initial one, with all
    /// floating-point exceptions masked and round to nearest, as a program's
    /// runtime expects.
    pub fn new() -> Self {
        let mut state = State([0; SIZE]);
        // FCW, then MXCSR. XRSTOR reads MXCSR whatever the header says, and a
        // zero one would unmask every SIMD exception. The header (XSTATE_BV
        // and XCOMP_BV) stays zero: every component starts in its initial state.
        state.0[0..2].copy_from_slice(&0x037f_u16.to_le_bytes());
        state.0[24..28].copy_from_slice(&0x1f80_u32.to_le_bytes());
        state
    }

    /// Stores the registers here.
    pub fn save(&mut self) {
        let (low, high) = mask();
        let at = self.0.as_mut_ptr();
        // SAFETY: `at` is 64-byte aligned and `SIZE` covers the area `enable`
        // checked the CPU needs; the instructions were enabled by `enable`.
        unsafe {
            match MODE.load(Relaxed) {
                XSAVEOPT => {
                    asm!("xsaveopt64 [{}]", in(reg) at, in("eax") low, in("edx") high, options(nostack))
                }
                XSAVE => {
                    asm!("xsave64 [{}]", in(reg) at, in("eax") low, in("edx") high, options(nostack))
                }
                _ => asm!("fxsave64 [{}]", in(reg) at, options(nostack)),
            }
        }
    }

    /// Loads the registers from here.
    pub fn restore(&self) {
        let (low, high) = mask();
        let at = self.0.as_ptr();
        // SAFETY: as `save`; the area was made by `new` or `save`, so its
        // header is valid.
        unsafe {
            // The last x87 instruction's address, operand address and opcode
            // would stay the program's that ran here before (Linux's
            // X86_BUG_FXSAVE_LEAK). FNCLEX first, which checks for nothing: no
            // exception is then pending, whatever that program left, so
            // neither EMMS nor FILD raises one here. EMMS empties the stack,
            // so FILD of an integer cannot overflow it or be inexact. The
            // restore below puts back everything these three changed.
            if CLEAR_POINTERS.load(Relaxed) {
                asm!("fnclex", "emms", "fild dword ptr [{}]", in(reg) &raw const NOTHING, options(nostack, readonly));
            }
            match MODE.load(Relaxed) {
                XSAVEOPT | XSAVE => {
                    asm!("xrstor64 [{}]", in(reg) at, in("eax") low, in("edx") high, options(nostack, readonly))
                }
                _ => asm!("fxrstor64 [{}]", in(reg) at, options(nostack, readonly)),
            }
        }
    }
}

fn mask() -> (u32, u32) {
    let mask = MASK.load(Relaxed);
    (mask as u32, (mask >> 32) as u32)
}

/// What `restore` does about the x87 pointers, for the boot's log.
pub fn pointers() -> &'static str {
    if CLEAR_POINTERS.load(Relaxed) {
        "cleared by the kernel"
    } else {
        "restored by the CPU"
    }
}

/// Whether this is an AMD or Hygon CPU without XSaveErPtr (CPUID
/// 8000_0008h EBX bit 2): FXSAVE, XSAVE and their restores then leave the x87
/// pointers alone unless an exception is pending (AMD APM volume 2, 11.4.4).
fn keeps_pointers() -> bool {
    let vendor = __cpuid(0);
    let id = (vendor.ebx, vendor.edx, vendor.ecx);
    // "AuthenticAMD" and "HygonGenuine".
    let amd = id == (0x6874_7541, 0x6974_6e65, 0x444d_4163) || id == (0x6f67_7948, 0x6e65_476e, 0x656e_6975);
    amd && !(__cpuid(0x8000_0000).eax >= 0x8000_0008 && __cpuid(0x8000_0008).ebx & 1 << 2 != 0)
}

/// Turns on SSE, and AVX where there is XSAVE for it, on this core; the first
/// core to run also picks how state is saved. Call once per core, before any
/// program runs.
pub fn enable() {
    // SAFETY: CPUID, then the control register bits and XCR0 values it
    // reports; every x86-64 CPU has FXSR and SSE2.
    unsafe {
        let features = __cpuid(1);
        assert!(features.edx & (1 << 24) != 0, "no FXSAVE");
        let xsave = features.ecx & (1 << 26) != 0;
        // Once, by core 0, for all: no core has a mode yet.
        if MODE.load(Relaxed) == 0 {
            CLEAR_POINTERS.store(keeps_pointers(), Relaxed);
        }
        // NE on, so that an x87 exception is #MF in the program that raised it.
        // MP on, EM and TS off: floating-point instructions run, never trap.
        // OSFXSR and OSXMMEXCPT: SSE, and its exceptions as #XM. OSXSAVE:
        // XSETBV and XSAVE.
        let (mut cr0, mut cr4): (u64, u64);
        asm!("mov {}, cr0", "mov {}, cr4", out(reg) cr0, out(reg) cr4, options(nomem, nostack));
        cr0 = cr0 & !(1 << 2 | 1 << 3) | 1 << 1 | 1 << 5;
        cr4 |= 1 << 9 | 1 << 10 | u64::from(xsave) << 18;
        // Whatever the firmware left: no WRFSBASE or WRGSBASE (FSGSBASE, bit
        // 16) and no RDPKRU or WRPKRU (PKE, bit 22), whose state no switch
        // saves; no RDPMC (PCE, bit 8). The other cores start with core 0's
        // CR4.
        cr4 &= !(1 << 8 | 1 << 16 | 1 << 22);
        asm!("mov cr0, {}", "mov cr4, {}", in(reg) cr0, in(reg) cr4, options(nomem, nostack));
        if !xsave {
            MODE.store(FXSAVE, Relaxed);
            return;
        }
        let supported = u64::from(__cpuid_count(0xd, 0).eax);
        let mut xcr0 = X87 | SSE;
        if features.ecx & (1 << 28) != 0 && supported & AVX != 0 {
            xcr0 |= AVX;
        }
        asm!("xsetbv", in("ecx") 0, in("eax") xcr0 as u32, in("edx") 0, options(nomem, nostack));
        // With the components just turned on.
        assert!(
            __cpuid_count(0xd, 0).ebx as usize <= SIZE,
            "XSAVE area too big"
        );
        MASK.store(xcr0, Relaxed);
        let optimized = __cpuid_count(0xd, 1).eax & 1 != 0;
        MODE.store(if optimized { XSAVEOPT } else { XSAVE }, Relaxed);
    }
}
