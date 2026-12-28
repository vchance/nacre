//! The program `scripts/third-party.py build-check` builds for the three bare targets with the
//! repository's release profile, then reads the machine code of. It is made of our own
//! libraries and calls what the `tls` program will call: every known-answer test of the
//! provider (which runs SHA-2, HMAC, HKDF, AES-GCM, ChaCha20-Poly1305, X25519, ECDH and ECDSA
//! on P-256 and P-384, RSA PKCS#1 and PSS), and a whole `nacre_tls::get` with the real
//! authorities (rustls, webpki, webpki-roots) against a transport that has nothing at the
//! other end. It is never run here: T2 runs the same calls inside a boot.
#![no_std]
#![no_main]
// A program that is never run has nothing to wait for, and nothing to wake it.
#![allow(clippy::empty_loop)]
// The three bare targets are built with the portable backends (docs/third-party.md); a
// program built without them is a program with vector code in it, and that is refused here
// as it is in the provider.
#![allow(unexpected_cfgs)]
#[cfg(all(
    target_os = "none",
    not(all(
        poly1305_backend = "soft",
        aes_backend = "soft",
        polyval_backend = "soft",
        chacha20_backend = "soft",
        sha2_backend = "soft",
        curve25519_dalek_backend = "serial"
    ))
))]
compile_error!(
    "the portable-backend cfgs of tls/.cargo/config.toml are not all set (a RUSTFLAGS in the environment replaces them): \
     the build would have vector code in it"
);
extern crate alloc;

use alloc::sync::Arc;
use core::alloc::{GlobalAlloc, Layout};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

use nacre_tls::{Clock, Config, Io, IoError, Limits};

const ARENA: usize = 1 << 22;

struct Bump;
static NEXT: AtomicUsize = AtomicUsize::new(0);
static mut HEAP: [u8; ARENA] = [0; ARENA];

// SAFETY: one thread (the program never starts another), and every block handed out
// is a disjoint part of HEAP that is never given out again, as `alloc` requires.
unsafe impl GlobalAlloc for Bump {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let start = NEXT.load(Relaxed).next_multiple_of(l.align());
        if start + l.size() > ARENA {
            return core::ptr::null_mut();
        }
        NEXT.store(start + l.size(), Relaxed);
        // SAFETY: start + size is inside HEAP, checked above.
        unsafe { (&raw mut HEAP as *mut u8).add(start) }
    }
    unsafe fn dealloc(&self, _: *mut u8, _: Layout) {}
}
#[global_allocator]
static HEAP_ALLOC: Bump = Bump;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    loop {}
}

static SEED: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);

/// Not random numbers: this program is never run on a network.
fn fill(buf: &mut [u8]) -> bool {
    for b in buf {
        let mut x = SEED.load(Relaxed);
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        SEED.store(x, Relaxed);
        *b = x as u8;
    }
    true
}

struct Fixed;
impl Clock for Fixed {
    fn unix_time(&self) -> Option<u64> {
        Some(1_900_000_000)
    }
    fn source(&self) -> &str {
        "link"
    }
}

/// A transport with nothing at the other end.
struct Dead(u64);
impl Io for Dead {
    fn now_ms(&mut self) -> u64 {
        self.0 += 1;
        self.0
    }
    fn read(&mut self, _: &mut [u8], _: u64) -> Result<usize, IoError> {
        Err(IoError::Failed)
    }
    fn write_all(&mut self, _: &[u8], _: u64) -> Result<(), IoError> {
        Err(IoError::Failed)
    }
}

#[inline(never)]
fn link_known_answers() -> u32 {
    match nacre_tls::known_answers::run_embedded() {
        Ok(r) => r.cases,
        Err(_) => 0,
    }
}

#[inline(never)]
fn link_fetch() -> u32 {
    let Ok(config) = Config::new(fill, Arc::new(Fixed)) else { return 0 };
    let mut io = Dead(0);
    let mut got = 0u32;
    let r = nacre_tls::get(&config, "example.com", &mut io, b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n", &Limits::DEFAULT, &mut |b| {
        got += b.len() as u32;
        true
    });
    got + r.is_err() as u32
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let n = link_known_answers() + link_fetch();
    core::hint::black_box(n);
    loop {}
}
