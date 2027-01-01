//! Random numbers from the generator the shell lends a program (`start::kind::ENTROPY`, read only; docs/design-posix.md 4.2,
//! docs/plan-rust-std.md 3). Real numbers or none: `fill_bytes` of a program with no handle, or of a generator that is not
//! seeded, panics with a sentence that says so, as `std` does where a system cannot give them, and never gives weak bytes.
//! `hashmap_random_keys` keeps what `std` does for a system with no source (the addresses of a stack and a heap value) when
//! it has no handle or no seeded generator, so that a `HashMap` does not end a program that worked before: those keys only slow
//! down an attacker's chosen collisions and are no secret.

use crate::ptr;
use crate::sys::pal::{rt, start, sys};

/// Why there are no bytes.
enum Lack {
    /// The program has no start block, or no handle of the kind.
    NoHandle,
    /// The generator is not seeded.
    NotSeeded,
    /// The handle does not answer as a generator (not a capability, no right, gone).
    Broken(rt::Error),
}

fn lacks(error: rt::Error) -> Lack {
    if error == rt::Error::NotReady { Lack::NotSeeded } else { Lack::Broken(error) }
}

/// `bytes` filled from the generator.
fn draw(bytes: &mut [u8]) -> Result<(), Lack> {
    let block = sys::started().ok_or(Lack::NoHandle)?;
    let entropy = block.handles().find(|h| h.kind == start::kind::ENTROPY).ok_or(Lack::NoHandle)?.slot;
    // An empty buffer still asks once, so that the capability is checked.
    let mut asked = false;
    for chunk in bytes.chunks_mut(crate::sys::pal::abi::entropy::BYTES) {
        asked = true;
        chunk.copy_from_slice(&rt::entropy_read(entropy).map_err(lacks)?[..chunk.len()]);
    }
    if !asked {
        rt::entropy_read(entropy).map_err(lacks)?;
    }
    Ok(())
}

pub fn fill_bytes(bytes: &mut [u8]) {
    match draw(bytes) {
        Ok(()) => {}
        Err(Lack::NoHandle) => panic!("no random numbers: this program was not given the generator (it has no `entropy` handle in its start block)"),
        Err(Lack::NotSeeded) => panic!("no random numbers: the generator is not seeded, and weak numbers are not given"),
        Err(Lack::Broken(error)) => panic!("no random numbers: the `entropy` handle does not answer as a generator ({error:?})"),
    }
}

pub fn hashmap_random_keys() -> (u64, u64) {
    let mut buf = [0u8; 16];
    if draw(&mut buf).is_ok() {
        let k1 = u64::from_ne_bytes(buf[..8].try_into().unwrap());
        let k2 = u64::from_ne_bytes(buf[8..].try_into().unwrap());
        return (k1, k2);
    }
    // No handle or no seeded generator: what `std` does for a system with no source.
    let stack = 0u8;
    let heap = Box::new(0u8);
    (ptr::from_ref(&stack).addr() as u64, ptr::from_ref(&*heap).addr() as u64)
}
