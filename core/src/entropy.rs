//! The kernel's random number generator (`docs/entropy-and-time.md`).
//!
//! The construction is the one Linux has used since 5.17, cut down:
//!
//! - **A pool.** Everything any source gives is hashed into one running
//!   BLAKE2s state (RFC 7693), each input with its source and length in front
//!   so that no two sequences of inputs hash alike. Mixing can only add: an
//!   input an attacker chose leaves the pool as hard to guess as it was.
//! - **Extraction** (`Shared::extract`). `seed` is the hash of the pool. The
//!   pool starts again as a BLAKE2s keyed with `BLAKE2s(key = seed, 0)`, and
//!   the base key becomes `BLAKE2s(key = seed, 1 ‖ old base key)`. So what
//!   came before cannot be computed from what is kept (the seed is wiped),
//!   and a reseed from a pool the attacker knows leaves the base key as
//!   unknown as it was.
//! - **Output by fast key erasure** (Bernstein, 2017). A core has a ChaCha20
//!   key (RFC 8439) of its own. A read computes one block with it: the first
//!   32 bytes replace the key, the other 32 are the output. A key that gave
//!   output no longer exists when the output is handed over, so reading the
//!   kernel's memory later reveals nothing already given out.
//! - **Per core.** A core's key is made from the base key, by the same step,
//!   when the core first reads and whenever the base key has changed since
//!   (`generation`). That is the only time a read takes the shared lock; every
//!   other read takes only the lock of its own core's state, which no other
//!   core takes on that path.
//!
//! **Seeded.** Each source says how many bits it vouches for. The generator is
//! seeded once `SEED_BITS` have been credited, and stays so. Until then a read
//! is refused unless the caller allows weak output; it never waits.
//!
//! **Wiping** (`docs/entropy-and-time.md` section 3; review decision 3). Key
//! material that is no longer needed is overwritten, in two ways, because the
//! first alone does not reach everything:
//!
//! - *Named objects* (the ChaCha20 state, the BLAKE2s working words and
//!   chaining value, seeds, blocks, output buffers) are zeroed with volatile
//!   writes (`wipe`, `wipe_words`, `wipe_registers`), which the compiler must
//!   keep. They are never inlined, so each call is a call in the image.
//! - *What the compiler made of them*: a value it kept in registers and
//!   spilled, or copied when it moved, is in stack memory no source line
//!   names. So the three ways in (`mix`, `reseed`, `read_into`) each do their
//!   work in a function that is never inlined, and then call `scrub_stack`,
//!   which overwrites the stack that function and everything under it used.
//!
//! `scripts/check-wipe.py` checks the linked kernel image for both, and says
//! what it cannot check. The only `unsafe` here is the volatile writes.

use crate::cores::BootCell;
use crate::sync::SpinLock;
use crate::sync::atomic::AtomicU64;
use crate::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use core::mem::MaybeUninit;
use core::sync::atomic::{Ordering::SeqCst, compiler_fence};

pub use abi::entropy::{BYTES, SEED_BITS, quality};

const KEY: usize = 32;

/// Overwrites key material that is no longer needed with zeroes, by writes
/// the compiler may not remove or merge away. Never inlined: the image has
/// this function and a call to it for each use, which
/// `scripts/check-wipe.py` counts.
#[inline(never)]
pub fn wipe(bytes: &mut [u8]) {
    for byte in bytes.iter_mut() {
        // SAFETY: `byte` is an exclusive reference to an initialised `u8`,
        // so the pointer is valid and aligned for one write. Volatile, so
        // that the store is made though nothing reads the value after it.
        unsafe { core::ptr::write_volatile(byte, 0) };
    }
    compiler_fence(SeqCst);
}

/// `wipe` for 32-bit words: the working state of ChaCha20 and BLAKE2s.
#[inline(never)]
pub fn wipe_words(words: &mut [u32]) {
    for word in words.iter_mut() {
        // SAFETY: as in `wipe`: an exclusive reference to an initialised
        // `u32`, written once, volatile so that the store is kept.
        unsafe { core::ptr::write_volatile(word, 0) };
    }
    compiler_fence(SeqCst);
}

/// `wipe` for 64-bit words: a system call's result words that held output.
#[inline(never)]
pub fn wipe_registers(words: &mut [u64]) {
    for word in words.iter_mut() {
        // SAFETY: as in `wipe`: an exclusive reference to an initialised
        // `u64`, written once, volatile so that the store is kept.
        unsafe { core::ptr::write_volatile(word, 0) };
    }
    compiler_fence(SeqCst);
}

/// Whether an Intel CPU of this family, model and stepping (the "display" ones, with the extended bits joined) lets a program on another core see
/// what `RDRAND` and `RDSEED` returned, unless its microcode stops that: Special Register Buffer Data Sampling (CVE-2020-0543), and Shared Buffers
/// Data Sampling (CVE-2022-21123, CVE-2022-21125), which has the same remedy.
///
/// The CPUs Linux marks `SRBDS` or `MMIO_SBDS` in `cpu_vuln_blacklist`, arch/x86/kernel/cpu/common.c, with the numbers of
/// arch/x86/include/asm/intel-family.h (v6.12, read 2026-12-29). Linux spares some of them while transactional memory is off; that is not done here.
pub fn cpu_values_exposed(family: u32, model: u32, stepping: u32) -> bool {
    family == 6
        && match model {
            // Ivy Bridge, Haswell, Broadwell, Skylake, Kaby Lake and what was made from it (Coffee, Whiskey and Amber Lake).
            0x3a | 0x3c | 0x45 | 0x46 | 0x47 | 0x3d | 0x4e | 0x5e | 0x8e | 0x9e => true,
            // Ice Lake (laptops), Comet Lake, Lakefield, Elkhart Lake, Jasper Lake.
            0x7e | 0xa5 | 0x8a | 0x96 | 0x9c => true,
            // Comet Lake (laptops), but not its first stepping.
            0xa6 => stepping != 0,
            _ => false,
        }
}

/// Whether every byte of `bytes` has the same value (or there are none): a
/// boot seed like that is no seed. A firmware that answered success without
/// filling its buffer, a seed somebody zeroed in place, and a consumed
/// `kaslr-seed` all look like this; a real seed of 8 bytes or more does with
/// a chance of 2^-56 or less. The check cannot tell a seed that is a counter,
/// or the same at every boot: those are trusted with the firmware
/// (`docs/entropy-and-time.md` section 3).
pub fn all_one_value(bytes: &[u8]) -> bool {
    bytes.iter().all(|&byte| byte == bytes[0])
}

/// How much stack `scrub_stack` overwrites, in bytes. More than the deepest
/// chain of calls under any function it is called after uses in a release
/// kernel, which `scripts/check-wipe.py` measures in the linked image and
/// fails on if it is not so. Under a page, so that no target probes the stack
/// for it.
pub const SCRUB_BYTES: usize = 3072;

/// Overwrites the stack just below the caller's frame: `SCRUB_BYTES` of it.
///
/// Called by a function after a call it made has returned, this function's
/// frame lies where that call's frame, and the frames of everything under it,
/// lay: both start at the caller's stack pointer. So the registers the
/// compiler spilled there and the copies it made there, which `wipe` cannot
/// name, are overwritten: by zeroes, or at the top of the frame by this
/// function's return address and saved registers. It reaches `SCRUB_BYTES`
/// down and no further, and it does not reach the caller's own frame, which
/// is why the callers here keep their secrets in a function that is never
/// inlined and scrub after it. Registers are not cleared: what a call left in
/// them stays until they are used again.
#[inline(never)]
pub fn scrub_stack() {
    let mut area = MaybeUninit::<[u64; SCRUB_BYTES / 8]>::uninit();
    let start = area.as_mut_ptr().cast::<u64>();
    for index in 0..SCRUB_BYTES / 8 {
        // SAFETY: `start` points to the `SCRUB_BYTES / 8` words of `area`,
        // which is this frame's own, and `index` is within them; a `u64`
        // needs no initialising to be written. Volatile, so that the stores
        // are made though nothing reads them.
        unsafe { core::ptr::write_volatile(start.add(index), 0) };
    }
    compiler_fence(SeqCst);
}

/// One block of ChaCha20 (RFC 8439, section 2.3): 64 bytes of key stream for
/// `key`, the block counter `counter` and the 96-bit `nonce`, written to
/// `out`. The working state, which holds the key and from which the block
/// follows, is wiped before it returns; the block is the caller's to wipe.
///
/// Never inlined, and it calls nothing but `wipe_words`: its frame is then a
/// leaf of known size under whoever scrubs the stack after it.
#[inline(never)]
pub fn chacha20_block(key: &[u8; KEY], counter: u32, nonce: [u32; 3], out: &mut [u8; 64]) {
    let mut initial = [0u32; 16];
    // "expand 32-byte k".
    initial[..4].copy_from_slice(&[0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574]);
    for (word, bytes) in initial[4..12].iter_mut().zip(key.chunks_exact(4)) {
        *word = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    }
    initial[12] = counter;
    initial[13..].copy_from_slice(&nonce);
    let mut x = initial;
    fn quarter(x: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
        x[a] = x[a].wrapping_add(x[b]);
        x[d] = (x[d] ^ x[a]).rotate_left(16);
        x[c] = x[c].wrapping_add(x[d]);
        x[b] = (x[b] ^ x[c]).rotate_left(12);
        x[a] = x[a].wrapping_add(x[b]);
        x[d] = (x[d] ^ x[a]).rotate_left(8);
        x[c] = x[c].wrapping_add(x[d]);
        x[b] = (x[b] ^ x[c]).rotate_left(7);
    }
    for _ in 0..10 {
        quarter(&mut x, 0, 4, 8, 12);
        quarter(&mut x, 1, 5, 9, 13);
        quarter(&mut x, 2, 6, 10, 14);
        quarter(&mut x, 3, 7, 11, 15);
        quarter(&mut x, 0, 5, 10, 15);
        quarter(&mut x, 1, 6, 11, 12);
        quarter(&mut x, 2, 7, 8, 13);
        quarter(&mut x, 3, 4, 9, 14);
    }
    // By reference: an array iterated by value is a copy nothing wipes.
    for ((bytes, word), start) in out.chunks_exact_mut(4).zip(x.iter()).zip(initial.iter()) {
        bytes.copy_from_slice(&word.wrapping_add(*start).to_le_bytes());
    }
    wipe_words(&mut x);
    wipe_words(&mut initial);
}

const IV: [u32; 8] = [
    0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a, 0x510e_527f, 0x9b05_688c, 0x1f83_d9ab,
    0x5be0_cd19,
];

const SIGMA: [[usize; 16]; 10] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
];

/// BLAKE2s with a 32-byte digest (RFC 7693), optionally keyed. Its chaining
/// value and the block it is filling are wiped when it is dropped.
#[derive(Clone)]
pub struct Blake2s {
    h: [u32; 8],
    /// Bytes compressed so far, and with the last block, hashed.
    count: u64,
    /// The block being filled: it is compressed only when more follows, as
    /// the last block is compressed differently.
    block: [u8; 64],
    filled: usize,
}

impl Blake2s {
    /// Unkeyed.
    pub const fn new() -> Self {
        let mut h = IV;
        // The parameter block: digest length 32, no key, fanout and depth 1.
        h[0] ^= 0x0101_0020;
        Blake2s { h, count: 0, block: [0; 64], filled: 0 }
    }

    /// Keyed with 32 bytes: the key, padded to a block, is hashed first.
    pub fn keyed(key: &[u8; KEY]) -> Self {
        let mut h = IV;
        h[0] ^= 0x0101_2020;
        let mut block = [0; 64];
        block[..KEY].copy_from_slice(key);
        Blake2s { h, count: 0, block, filled: 64 }
    }

    /// Never inlined, and it calls nothing but `wipe_words`, as
    /// `chacha20_block`: `m` is the block being hashed, which is a seed or a
    /// key when the hash is keyed, and `v` is made from the chaining value.
    #[inline(never)]
    fn compress(&mut self, last: bool) {
        let mut m = [0u32; 16];
        for (word, bytes) in m.iter_mut().zip(self.block.chunks_exact(4)) {
            *word = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        }
        let mut v = [0u32; 16];
        v[..8].copy_from_slice(&self.h);
        v[8..].copy_from_slice(&IV);
        v[12] ^= self.count as u32;
        v[13] ^= (self.count >> 32) as u32;
        if last {
            v[14] = !v[14];
        }
        fn g(v: &mut [u32; 16], [a, b, c, d]: [usize; 4], x: u32, y: u32) {
            v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
            v[d] = (v[d] ^ v[a]).rotate_right(16);
            v[c] = v[c].wrapping_add(v[d]);
            v[b] = (v[b] ^ v[c]).rotate_right(12);
            v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
            v[d] = (v[d] ^ v[a]).rotate_right(8);
            v[c] = v[c].wrapping_add(v[d]);
            v[b] = (v[b] ^ v[c]).rotate_right(7);
        }
        const MIX: [[usize; 4]; 8] = [
            [0, 4, 8, 12], [1, 5, 9, 13], [2, 6, 10, 14], [3, 7, 11, 15],
            [0, 5, 10, 15], [1, 6, 11, 12], [2, 7, 8, 13], [3, 4, 9, 14],
        ];
        for s in &SIGMA {
            for (i, at) in MIX.into_iter().enumerate() {
                g(&mut v, at, m[s[2 * i]], m[s[2 * i + 1]]);
            }
        }
        for i in 0..8 {
            self.h[i] ^= v[i] ^ v[i + 8];
        }
        wipe_words(&mut m);
        wipe_words(&mut v);
    }

    pub fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            if self.filled == 64 {
                self.count += 64;
                self.compress(false);
                self.filled = 0;
            }
            let take = data.len().min(64 - self.filled);
            self.block[self.filled..self.filled + take].copy_from_slice(&data[..take]);
            self.filled += take;
            data = &data[take..];
        }
    }

    /// The digest, written to `out`, which is the caller's to wipe if it is
    /// a secret. What is left of the hasher is wiped as it is dropped.
    pub fn finalize_into(mut self, out: &mut [u8; KEY]) {
        self.count += self.filled as u64;
        self.block[self.filled..].fill(0);
        self.compress(true);
        for (bytes, word) in out.chunks_exact_mut(4).zip(self.h.iter()) {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
    }

    /// The digest by value, for tests and digests that are not secret: the
    /// value returned is a copy that nothing wipes.
    pub fn finalize(self) -> [u8; KEY] {
        let mut out = [0; KEY];
        self.finalize_into(&mut out);
        out
    }
}

impl Drop for Blake2s {
    fn drop(&mut self) {
        wipe_words(&mut self.h);
        wipe(&mut self.block);
    }
}

impl Default for Blake2s {
    fn default() -> Self {
        Self::new()
    }
}

/// `BLAKE2s(key, data)`, written to `out`.
fn keyed_hash(key: &[u8; KEY], parts: &[&[u8]], out: &mut [u8; KEY]) {
    let mut hash = Blake2s::keyed(key);
    for part in parts {
        hash.update(part);
    }
    hash.finalize_into(out);
}

/// What every core shares, under one lock: taken to mix, to reseed, and by a
/// core whose key is older than the base key.
struct Shared {
    pool: Blake2s,
    /// The key the cores' keys are made from; replaced each time one is.
    base: [u8; KEY],
    /// Bits credited to the pool towards a seed, at most `SEED_BITS`. It
    /// only rises until it is a seed: an extraction short of one (the first
    /// weak key) leaves it, as what was credited is still in the pool, which
    /// is keyed from what it held. The extraction that has a seed's worth
    /// starts the count again.
    credit: u64,
    /// Whether the base key has ever been extracted from the pool.
    extracted: bool,
}

impl Shared {
    /// Moves what the pool holds into the base key: see the module comment.
    fn extract(&mut self) {
        let pool = core::mem::replace(&mut self.pool, Blake2s::new());
        let (mut seed, mut next, mut base) = ([0; KEY], [0; KEY], [0; KEY]);
        pool.finalize_into(&mut seed);
        keyed_hash(&seed, &[&[0]], &mut next);
        self.pool = Blake2s::keyed(&next);
        keyed_hash(&seed, &[&[1], &self.base], &mut base);
        self.base = base;
        if self.credit >= SEED_BITS {
            self.credit = 0;
        }
        self.extracted = true;
        wipe(&mut seed);
        wipe(&mut next);
        wipe(&mut base);
    }
}

/// A core's generator, and what it counts (`docs/metrics.md`: one writer a
/// slot; here the writer holds the slot's lock, which a reader of the totals
/// takes too).
pub struct CoreRng {
    key: [u8; KEY],
    /// The generation of the base key this key came from; 0 for none.
    generation: u64,
    /// Reads answered with bytes, of which `weak` before seeding.
    reads: u64,
    weak: u64,
    /// Reads refused for want of a seed.
    refused: u64,
    /// Times the key was made again from the base key.
    rekeys: u64,
}

impl CoreRng {
    pub const fn new() -> Self {
        CoreRng { key: [0; KEY], generation: 0, reads: 0, weak: 0, refused: 0, rekeys: 0 }
    }
}

impl Default for CoreRng {
    fn default() -> Self {
        Self::new()
    }
}

/// What has been counted, summed over the cores.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub reads: u64,
    pub weak: u64,
    pub refused: u64,
    pub rekeys: u64,
    pub reseeds: u64,
    /// Inputs mixed in, and the bits credited for them.
    pub mixed: u64,
    pub credited: u64,
}

/// The first reseeds come sooner, while a machine that has just started may
/// still be gathering what it has: no sooner than this after the last.
pub const RESEED_FIRST_NS: u64 = 5_000_000_000;
/// The base key is extracted again from the pool this long after the last
/// time, on the next read: what was mixed in since then starts to count, and
/// a base key that leaked stops being of use.
pub const RESEED_NS: u64 = 60_000_000_000;

/// How many cores a fake has generators for.
#[cfg(any(test, feature = "fake"))]
const FAKE_CORES: usize = crate::metrics::FAKE_CORES;

/// The generator. Part of `Scheduler`, so each test has its own.
pub struct Entropy {
    shared: SpinLock<Shared>,
    /// Counts the extractions: a core whose key came from an earlier one
    /// makes its key again. Changed with `shared` held.
    generation: AtomicU64,
    /// `abi::entropy::quality` bits: sources seen, and `SEEDED`.
    ///
    /// `SEEDED` is published after the generation of the extraction that
    /// seeds, with `Release`, and `read` loads this word with `Acquire`
    /// before it loads the generation. So a reader that sees `SEEDED` sees
    /// that generation or a later one, finds its own key older, and makes it
    /// again from the seeded base key: no key from before seeding answers a
    /// read as seeded.
    quality: AtomicU64,
    /// The time on the monotonic clock from which a read reseeds first.
    due: AtomicU64,
    reseeds: AtomicU64,
    mixed: AtomicU64,
    credited: AtomicU64,
    /// One a core, given at boot.
    installed: BootCell<&'static [SpinLock<CoreRng>]>,
    #[cfg(any(test, feature = "fake"))]
    own: std::sync::OnceLock<std::boxed::Box<[SpinLock<CoreRng>]>>,
}

macro_rules! entropy_new {
    () => {
        Entropy {
            shared: SpinLock::new(Shared {
                pool: Blake2s::new(),
                base: [0; KEY],
                credit: 0,
                extracted: false,
            }),
            generation: AtomicU64::new(0),
            quality: AtomicU64::new(0),
            due: AtomicU64::new(0),
            reseeds: AtomicU64::new(0),
            mixed: AtomicU64::new(0),
            credited: AtomicU64::new(0),
            installed: BootCell::new(),
            #[cfg(any(test, feature = "fake"))]
            own: std::sync::OnceLock::new(),
        }
    };
}

impl Entropy {
    /// Nothing mixed in, not seeded, no core's generator until `install`.
    #[cfg(not(loom))]
    pub const fn new() -> Self {
        entropy_new!()
    }

    #[cfg(loom)]
    pub fn new() -> Self {
        entropy_new!()
    }

    /// Gives each core its generator. Once, at boot.
    pub fn install(&self, cores: &'static [SpinLock<CoreRng>]) {
        self.installed.set(cores);
    }

    fn cores(&self) -> &[SpinLock<CoreRng>] {
        match self.installed.get() {
            Some(cores) => cores,
            #[cfg(any(test, feature = "fake"))]
            None => self
                .own
                .get_or_init(|| (0..FAKE_CORES).map(|_| SpinLock::new(CoreRng::new())).collect()),
            #[cfg(not(any(test, feature = "fake")))]
            None => &[],
        }
    }

    /// Hashes `bytes` into the pool as coming from `source` (one bit of
    /// `quality`), which vouches for `credit` bits of entropy in them: 0 for
    /// a source that is not trusted, and never more than eight a byte. The
    /// credit that seeds the generator extracts the pool at once.
    pub fn mix(&self, source: u64, bytes: &[u8], credit: u64) {
        self.mix_unscrubbed(source, bytes, credit);
        scrub_stack();
    }

    /// `mix`, leaving on the stack what the hash left there. Never inlined:
    /// see `scrub_stack`.
    #[inline(never)]
    fn mix_unscrubbed(&self, source: u64, bytes: &[u8], credit: u64) {
        let credit = credit.min(8 * bytes.len() as u64);
        let mut shared = self.shared.lock();
        // The source and the length first, so that inputs cannot run together.
        shared.pool.update(&(source as u32).to_le_bytes());
        shared.pool.update(&(bytes.len() as u32).to_le_bytes());
        shared.pool.update(bytes);
        shared.credit = (shared.credit + credit).min(SEED_BITS);
        self.quality.fetch_or(source, Relaxed);
        self.mixed.store(self.mixed.load(Relaxed) + 1, Relaxed);
        self.credited.store(self.credited.load(Relaxed) + credit, Relaxed);
        if shared.credit >= SEED_BITS && self.quality.load(Relaxed) & quality::SEEDED == 0 {
            self.extract(&mut shared);
        }
    }

    /// Extracts the pool into the base key, with `shared` held. Seeds the
    /// generator if the pool had the credit.
    fn extract(&self, shared: &mut Shared) {
        let seeds = shared.credit >= SEED_BITS;
        shared.extract();
        // The generation first, `SEEDED` after it: see `quality`. The other
        // way round, a core that took a key before seeding could see
        // `SEEDED`, find its generation current, and answer from that key.
        self.generation.store(self.generation.load(Relaxed) + 1, Release);
        if seeds {
            self.quality.fetch_or(quality::SEEDED, Release);
        }
        self.reseeds.store(self.reseeds.load(Relaxed) + 1, Relaxed);
    }

    /// Mixes in the time `now` (uncredited) and, once the generator is
    /// seeded, extracts the pool: every core's next read uses a key made from
    /// the new base key.
    ///
    /// Before seeding it only mixes. An extraction then would renew nothing
    /// worth renewing, and it would let a reader of weak output search, piece
    /// by piece, whatever small credit went in between two extractions, so
    /// that pieces which add up to `SEED_BITS` would not be a seed. So the
    /// pool is left to gather until the credit is whole (`mix` extracts it
    /// then), as Linux does no timed reseed before its generator is ready.
    /// The one extraction before seeding is the first weak key's, in `read`.
    pub fn reseed(&self, now: u64) {
        self.reseed_unscrubbed(now);
        scrub_stack();
    }

    /// `reseed`, leaving on the stack what the extraction left there. Never
    /// inlined: see `scrub_stack`.
    #[inline(never)]
    fn reseed_unscrubbed(&self, now: u64) {
        self.mix_unscrubbed(quality::TIMING, &now.to_le_bytes(), 0);
        let mut shared = self.shared.lock();
        // `SEEDED` is set only with `shared` held, so this cannot be stale.
        if self.quality.load(Relaxed) & quality::SEEDED != 0 {
            self.extract(&mut shared);
        }
    }

    /// The quality word: the sources mixed in so far, and whether seeded.
    pub fn quality(&self) -> u64 {
        self.quality.load(Acquire)
    }

    pub fn seeded(&self) -> bool {
        self.quality() & quality::SEEDED != 0
    }

    /// 32 bytes, written to `out`, for a caller on core `core` at time `now`
    /// on the monotonic clock, and the quality word; or the quality word
    /// alone, with `out` untouched, if the generator is not seeded and the
    /// caller did not `allow_weak`.
    ///
    /// If a reseed is due, this read does it, after calling `fresh` to mix in
    /// what the machine can give now. `fresh` runs with no lock held. Only
    /// one core does a reseed that is due; the others read on with the keys
    /// they have.
    ///
    /// `out` is the only copy of the bytes this leaves: the block they came
    /// from is wiped, and the stack the work used is scrubbed. The caller
    /// wipes `out` when it has passed the bytes on.
    pub fn read_into(
        &self,
        core: usize,
        now: u64,
        allow_weak: bool,
        fresh: impl FnOnce(&Entropy),
        out: &mut [u8; BYTES],
    ) -> Result<u64, u64> {
        let answer = self.read_unscrubbed(core, now, allow_weak, fresh, out);
        scrub_stack();
        answer
    }

    /// `read_into` with the bytes by value, for tests: the value returned is
    /// a copy that nothing wipes.
    #[cfg(any(test, feature = "fake"))]
    pub fn read(
        &self,
        core: usize,
        now: u64,
        allow_weak: bool,
        fresh: impl FnOnce(&Entropy),
    ) -> Result<([u8; BYTES], u64), u64> {
        let mut out = [0; BYTES];
        self.read_into(core, now, allow_weak, fresh, &mut out).map(|quality| (out, quality))
    }

    /// `read_into`, leaving on the stack what the work left there. Never
    /// inlined: see `scrub_stack`.
    #[inline(never)]
    fn read_unscrubbed(
        &self,
        core: usize,
        now: u64,
        allow_weak: bool,
        fresh: impl FnOnce(&Entropy),
        out: &mut [u8; BYTES],
    ) -> Result<u64, u64> {
        let due = self.due.load(Relaxed);
        if now >= due {
            let next = now.saturating_add(now.clamp(RESEED_FIRST_NS, RESEED_NS));
            if self.due.compare_exchange(due, next, Relaxed, Relaxed).is_ok() {
                fresh(self);
                self.reseed_unscrubbed(now);
            }
        }
        // `Acquire`, and before the generation is loaded below: see `quality`.
        let quality = self.quality();
        let cores = self.cores();
        // No generators before `install`: nothing to give.
        let Some(rng) = cores.get(core % cores.len().max(1)) else {
            return Err(quality);
        };
        let mut rng = rng.lock();
        if quality & quality::SEEDED == 0 {
            if !allow_weak {
                rng.refused += 1;
                return Err(quality);
            }
            rng.weak += 1;
        }
        let mut block = [0; 64];
        if rng.generation != self.generation.load(Relaxed) || rng.generation == 0 {
            let mut shared = self.shared.lock();
            if !shared.extracted {
                self.extract(&mut shared);
            }
            // The base key gives this core's key and is replaced, so no two
            // cores, and no two times, get the same one.
            chacha20_block(&shared.base, 0, [core as u32, 0, 0], &mut block);
            shared.base.copy_from_slice(&block[..KEY]);
            rng.key.copy_from_slice(&block[KEY..]);
            rng.generation = self.generation.load(Relaxed);
            rng.rekeys += 1;
        }
        chacha20_block(&rng.key, 0, [0; 3], &mut block);
        rng.key.copy_from_slice(&block[..KEY]);
        rng.reads += 1;
        out.copy_from_slice(&block[KEY..]);
        wipe(&mut block);
        Ok(quality)
    }

    /// Core `core`'s key, for the tests of key erasure.
    #[cfg(all(test, not(loom)))]
    pub(crate) fn key_of(&self, core: usize) -> [u8; KEY] {
        self.cores()[core].lock().key
    }

    /// What has been counted so far.
    pub fn totals(&self) -> Totals {
        let mut totals = Totals {
            reseeds: self.reseeds.load(Relaxed),
            mixed: self.mixed.load(Relaxed),
            credited: self.credited.load(Relaxed),
            ..Totals::default()
        };
        for core in self.cores() {
            let rng = core.lock();
            totals.reads += rng.reads;
            totals.weak += rng.weak;
            totals.refused += rng.refused;
            totals.rekeys += rng.rekeys;
        }
        totals
    }
}

impl Default for Entropy {
    fn default() -> Self {
        Self::new()
    }
}

/// The names of the sources in a quality word, for the log.
pub struct Sources(pub u64);

impl core::fmt::Display for Sources {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        const NAMES: [(u64, &str); 7] = [
            (quality::CPU_SEED, "CPU seed instruction"),
            (quality::CPU_GENERATOR, "CPU generator instruction"),
            (quality::FIRMWARE, "firmware"),
            (quality::DEVICE_TREE, "device-tree seed"),
            (quality::DRIVER, "driver"),
            (quality::UNCREDITED, "uncredited input"),
            (quality::TIMING, "timing"),
        ];
        let mut first = true;
        for (bit, name) in NAMES {
            if self.0 & bit != 0 {
                write!(f, "{}{name}", if first { "" } else { ", " })?;
                first = false;
            }
        }
        if first {
            f.write_str("nothing")?;
        }
        Ok(())
    }
}
