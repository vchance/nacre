//! The random number generator and the wall clock at boot and at the end
//! (`docs/entropy-and-time.md`): the portable part. What the machine has
//! comes from `arch`.
#![forbid(unsafe_code)]

use core::fmt::Write;

use nacre_core::entropy::{CoreRng, Sources, wipe};
use nacre_core::sync::SpinLock;
use nacre_core::wallclock::source;

use crate::arch;
use crate::percore;
use crate::process::Scheduler;

/// Gives each core its generator, mixes in everything the machine has, and
/// starts the wall clock from the machine's. Core 0, once, after the timer
/// and the cores have started.
pub fn init(scheduler: &Scheduler, cores: usize) {
    let entropy = scheduler.entropy();
    entropy.install(percore::slice(cores, |_| SpinLock::new(CoreRng::new())));
    let cpu = arch::probe_entropy();
    if let Some(seed) = arch::boot_entropy(entropy) {
        let _ = writeln!(arch::Console, "entropy: {seed} was refused: every byte of it has one value");
    }
    let sources = Sources(entropy.quality());
    if entropy.seeded() {
        let _ = writeln!(arch::Console, "entropy: seeded from {sources}; CPU source: {cpu}");
    } else {
        let _ = writeln!(
            arch::Console,
            "entropy: NOT SEEDED, only {sources}; CPU source: {cpu}. Reads are refused unless they allow weak output"
        );
    }
    let clock = scheduler.wall_clock();
    match arch::boot_time() {
        Some((from, wall, monotonic, standing)) if clock.start(from, wall, monotonic, standing) => {
            // What the clock rests on follows the name (`arch::boot_time_note`):
            // on a PC, "confirmed" only if the firmware gave a time zone.
            let name = match from {
                source::FIRMWARE => "the firmware",
                source::CMOS => "the CMOS clock",
                _ => "a PL031",
            };
            let _ = writeln!(
                arch::Console,
                "wall clock: {} s since 1970 UTC at boot, from {name}{}",
                (wall - monotonic.min(wall)) / 1_000_000_000,
                arch::boot_time_note()
            );
        }
        Some(_) => {
            let _ = writeln!(arch::Console, "wall clock: the machine's clock is not set; none until a program sets it");
        }
        None => {
            let _ = writeln!(arch::Console, "wall clock: none until a program sets it");
        }
    }
}

/// 32 bytes for the root task and their quality word (`abi::boot::SEED_SLOT`),
/// as the bytes of the page it is given, handed to `keep`, which copies them
/// to where they will live. Weak if the generator is not seeded. The copy
/// made here is wiped before this returns.
pub fn boot_seed<T>(scheduler: &Scheduler, keep: impl FnOnce(&[u8; abi::boot::SEED_WORDS * 8]) -> T) -> T {
    let mut page = [0; abi::boot::SEED_WORDS * 8];
    let mut bytes = [0; 32];
    let read = scheduler.entropy().read_into(arch::core_id(), arch::now_ns(), true, arch::fresh_entropy, &mut bytes);
    if let Ok(quality) = read {
        page[..32].copy_from_slice(&bytes);
        page[32..].copy_from_slice(&quality.to_le_bytes());
    }
    let kept = keep(&page);
    wipe(&mut bytes);
    wipe(&mut page);
    kept
}

/// Says what was counted (`docs/metrics.md`).
pub fn report(scheduler: &Scheduler) {
    let totals = scheduler.entropy().totals();
    let _ = writeln!(
        arch::Console,
        "entropy: {} reads ({} weak), {} refused, {} reseeds, {} keys made, {} inputs mixed for {} bits, {} CPU source failures",
        totals.reads,
        totals.weak,
        totals.refused,
        totals.reseeds,
        totals.rekeys,
        totals.mixed,
        totals.credited,
        arch::entropy_failures(),
    );
    let clock = scheduler.wall_clock();
    let _ = writeln!(arch::Console, "wall clock: {} reads, set {} times", clock.reads(), clock.steps());
}
