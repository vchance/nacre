//! A program that calls what the `tls` program will call, and nothing else
//! (docs/third-party.md, "build-check"): ChaCha20-Poly1305, AES-GCM, X25519, ECDSA
//! verification on P-256 and P-384, RSA verification, and SHA-2. It is linked for
//! the three bare targets with the repository's release profile, so that machine
//! code is made of the crates; `scripts/third-party.py build-check` then looks at
//! that code. It is never run: the known-answer tests of each primitive are
//! T1's, and run again inside a boot on the same build.
//!
//! The inputs are not valid keys or signatures and the results are only used to
//! make the calls stay in the program: what the calls do is not the question.
#![no_std]
#![no_main]
extern crate alloc;

use aead::{Aead, KeyInit};
use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};
use core::hint::black_box;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use digest::Digest;
use signature::{Verifier, hazmat::PrehashVerifier};

const ARENA: usize = 1 << 21;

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

fn aead_calls(sink: &mut u8) {
    let key = black_box([7u8; 32]);
    let nonce = black_box([9u8; 12]);
    let c = chacha20poly1305::ChaCha20Poly1305::new_from_slice(&key).unwrap();
    let ct = c.encrypt((&nonce).into(), black_box(&b"hello"[..])).unwrap();
    *sink ^= c.decrypt((&nonce).into(), &ct[..]).unwrap()[0];
    let g = aes_gcm::Aes256Gcm::new_from_slice(&key).unwrap();
    let ct = g.encrypt((&nonce).into(), black_box(&b"hello"[..])).unwrap();
    *sink ^= g.decrypt((&nonce).into(), &ct[..]).unwrap()[0];
    let g = aes_gcm::Aes128Gcm::new_from_slice(&key[..16]).unwrap();
    *sink ^= g.encrypt((&nonce).into(), black_box(&b"hello"[..])).unwrap()[0];
}

fn x25519_calls(sink: &mut u8) {
    let secret = x25519_dalek::StaticSecret::from(black_box([5u8; 32]));
    let public = x25519_dalek::PublicKey::from(&secret);
    *sink ^= secret.diffie_hellman(&public).as_bytes()[0];
}

fn ecdsa_calls(sink: &mut u8) {
    let key = black_box([4u8; 65]);
    let sig = black_box([0x30u8, 6, 2, 1, 1, 2, 1, 1]);
    let digest = black_box([1u8; 32]);
    if let (Ok(k), Ok(s)) = (p256::ecdsa::VerifyingKey::from_sec1_bytes(&key), p256::ecdsa::DerSignature::from_bytes(&sig)) {
        *sink ^= k.verify_prehash(&digest, &s).is_ok() as u8;
    }
    let key = black_box([4u8; 97]);
    let digest = black_box([1u8; 48]);
    if let (Ok(k), Ok(s)) = (p384::ecdsa::VerifyingKey::from_sec1_bytes(&key), p384::ecdsa::DerSignature::from_bytes(&sig)) {
        *sink ^= k.verify_prehash(&digest, &s).is_ok() as u8;
    }
}

fn rsa_calls(sink: &mut u8) {
    use rsa::pkcs1::DecodeRsaPublicKey;
    let der = black_box([0x30u8, 3, 2, 1, 1]);
    let sig = black_box([1u8; 256]);
    if let Ok(public) = rsa::PublicKey::from_pkcs1_der(&der) {
        let v = rsa::pkcs1v15::VerifyingKey::<sha2::Sha256>::new(public);
        if let Ok(s) = rsa::pkcs1v15::Signature::try_from(&sig[..]) {
            *sink ^= v.verify(black_box(b"message"), &s).is_ok() as u8;
        }
    }
}

fn sha_calls(sink: &mut u8) {
    let m = black_box([3u8; 100]);
    *sink ^= sha2::Sha256::digest(m)[0] ^ sha2::Sha384::digest(m)[0] ^ sha2::Sha512::digest(m)[0];
}

fn roots(sink: &mut u8) {
    *sink ^= webpki_roots::TLS_SERVER_ROOTS.len() as u8;
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let mut sink = 0u8;
    aead_calls(&mut sink);
    x25519_calls(&mut sink);
    ecdsa_calls(&mut sink);
    rsa_calls(&mut sink);
    sha_calls(&mut sink);
    roots(&mut sink);
    let _: Vec<u8> = black_box(Vec::new());
    NEXT.store(sink as usize, Relaxed);
    loop {}
}
