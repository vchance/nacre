//! What the disk's file service is given so that its commits carry a time (`docs/design-time.md` 3): the clock to read, and
//! the identifier of this boot, which is random and the same for every start of the service in it. Both are made once, while
//! this program holds the clock and the generator, and kept for the starts after a supervised instance ends.

use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use abi::boot::{CLOCK_SLOT, ENTROPY_SLOT};
use user::files::wiring;
use user::rights::READ;
use user::spawn::Give;
use user::{allocate, delete, derive, println};

use crate::{give, spots::BOOT_ID_AT};

/// This program's slots of the two; 0 for one that was not made (slot 0 holds the boot information).
static CLOCK: AtomicU64 = AtomicU64::new(0);
static BOOT: AtomicU64 = AtomicU64::new(0);

/// Without them the service works as it did: no times.
pub fn prepare() {
    match derive(CLOCK_SLOT as u64, READ, 0) {
        Ok(clock) => CLOCK.store(clock, Relaxed),
        Err(_) => println!("root: the file service gets no clock"),
    }
    match boot_page() {
        Ok(page) => BOOT.store(page, Relaxed),
        Err(what) => println!("root: the file service gets no boot identifier: {what}"),
    }
}

/// A page that begins with 16 random bytes, as a capability to read it. No secret, so a generator that is not seeded will do.
fn boot_page() -> Result<u64, &'static str> {
    let mut id = [0u8; 16];
    user::entropy::fill_weak(ENTROPY_SLOT as u64, &mut id).map_err(|_| "no random bytes")?;
    let memory = allocate(1).map_err(|_| "no page")?;
    let page = (|| {
        let at = BOOT_ID_AT.at(4096);
        user::map(memory, at).map_err(|_| "could not map the page")?;
        // SAFETY: the page was just mapped for writing, and nothing else has it.
        unsafe { core::ptr::copy_nonoverlapping(id.as_ptr(), at.get() as *mut u8, id.len()) };
        derive(memory, READ, 0).map_err(|_| "no capability to read it")
    })();
    // The copy to read has the page; this one would let it be written, and deleting it unmaps it.
    let _ = delete(memory);
    page
}

/// The two among what a start of the service is given, appended to `gives` from `count`; the new count.
pub fn give_to(gives: &mut [Give], mut count: usize) -> usize {
    for (held, slot, rights) in [(CLOCK.load(Relaxed), wiring::CLOCK, READ), (BOOT.load(Relaxed), wiring::BOOT_ID, READ)] {
        if held != 0 {
            gives[count] = give(held, slot, rights, 0);
            count += 1;
        }
    }
    count
}
