//! What AArch64 gives the random number generator and the wall clock
//! (`docs/entropy-and-time.md`): the CPU's registers, the seeds a boot loader
//! leaves in the device tree, and a PL031 clock the tree names.

use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use nacre_core::entropy::{Entropy, quality};
use nacre_core::wallclock::{nanoseconds, source};

use super::{paging, random, timer};

/// The most of the tree's seeds that is kept; the rest is hashed in with it
/// by being wiped unread, which loses nothing a 512-bit seed did not have.
const SEED_WORDS: usize = 8;
/// The device tree's seeds, and how many bytes of them there are.
static SEED: [AtomicU64; SEED_WORDS] = [const { AtomicU64::new(0) }; SEED_WORDS];
static SEED_BYTES: AtomicU64 = AtomicU64::new(0);
/// The PL031's time in seconds since 1970, or 0, and the monotonic clock
/// when it was read.
static RTC_SECONDS: AtomicU64 = AtomicU64::new(0);
static RTC_AT: AtomicU64 = AtomicU64::new(0);

/// Takes what the device tree has before anything else may read it: the
/// seeds of `/chosen`, which are then erased from the tree (the root task is
/// given the tree, and a seed that others can read is no seed), and the time
/// of a PL031. Core 0, once, on the boot tables, which map the first 4 GiB.
pub fn early() {
    let mut bytes = [0u8; SEED_WORDS * 8];
    let mut kept = 0;
    for name in [&b"rng-seed"[..], b"kaslr-seed"] {
        let tree = paging::device_tree();
        let Some(value) = fdt::chosen(tree, name) else {
            continue;
        };
        let offset = value.as_ptr() as usize - tree.as_ptr() as usize;
        let length = value.len();
        let take = length.min(bytes.len() - kept);
        bytes[kept..kept + take].copy_from_slice(&value[..take]);
        kept += take;
        paging::wipe_device_tree(offset, length);
    }
    for (word, chunk) in SEED.iter().zip(bytes.chunks_exact(8)) {
        word.store(u64::from_le_bytes(chunk.try_into().expect("8 bytes")), Relaxed);
    }
    SEED_BYTES.store(kept as u64, Relaxed);
    bytes.fill(0);
    core::hint::black_box(&mut bytes);

    let mut clock = None;
    fdt::devices(paging::device_tree(), &[b"arm,pl031"], |start, _, _| {
        clock = clock.or(Some(start));
    });
    if let Some(base) = clock.filter(|&base| base < 4 << 30) {
        let seconds: u32;
        // SAFETY: the device tree says a PL031 is here, and the boot tables
        // map it. Its data register, at offset 0, is read with a plain
        // 32-bit load, which a hypervisor can emulate, and reading it changes
        // nothing.
        unsafe {
            asm!("ldr {v:w}, [{a}]", v = out(reg) seconds, a = in(reg) super::DIRECT + base, options(nostack, readonly));
        }
        RTC_AT.store(timer::now_ns(), Relaxed);
        RTC_SECONDS.store(u64::from(seconds), Relaxed);
    }
}

/// Finds the CPU's registers; says which, for the log.
pub fn probe_entropy() -> &'static str {
    random::probe()
}

/// Everything the machine has at boot. Core 0, once.
pub fn boot_entropy(entropy: &Entropy) {
    let length = (SEED_BYTES.swap(0, Relaxed) as usize).min(SEED_WORDS * 8);
    let mut bytes = [0u8; SEED_WORDS * 8];
    for (chunk, word) in bytes.chunks_exact_mut(8).zip(&SEED) {
        chunk.copy_from_slice(&word.swap(0, Relaxed).to_le_bytes());
    }
    if length != 0 {
        // Credited in full: whoever wrote the tree is trusted as firmware is
        // (ARCHITECTURE.md section 3). A tree that is a file on the boot
        // medium with a seed written into it once would be the same at every
        // boot; nothing here can tell.
        entropy.mix(quality::DEVICE_TREE, &bytes[..length], 8 * length as u64);
    }
    bytes.fill(0);
    core::hint::black_box(&mut bytes);
    fresh_entropy(entropy);
}

/// What the machine can give at any time, on any core.
pub fn fresh_entropy(entropy: &Entropy) {
    random::fresh(entropy);
    entropy.mix(quality::TIMING, &random::cycles().to_le_bytes(), 0);
}

/// Times a CPU register gave nothing.
pub fn entropy_failures() -> u64 {
    random::failures()
}

/// The wall-clock time at boot: its source, the time in nanoseconds since
/// 1970 UTC, and what the monotonic clock read then.
pub fn boot_time() -> Option<(u64, u64, u64)> {
    let seconds = RTC_SECONDS.load(Relaxed);
    // The register has 32 bits, so this cannot be out of range; checked all
    // the same, as every clock's reading is.
    let wall = nanoseconds(seconds, 0).filter(|_| seconds != 0)?;
    Some((source::PL031, wall, RTC_AT.load(Relaxed)))
}

/// What else there is to say of the boot time, for the log: nothing.
pub fn boot_time_note() -> &'static str {
    ""
}
