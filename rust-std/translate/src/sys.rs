//! The `unsafe` of `translate` but for Wasmtime's hooks (hooks.rs): what `std` has no safe way to do, each with why.
//!
//! - A system call, to use the two objects below and to map the heap's memory: `std` offers none.
//! - Mapping the input and the output, memory objects the parent handed over.

use core::arch::asm;

/// The input and the output are mapped somewhere in the 512 MiB from here, in program memory (from 0x4000_0000_0000,
/// 512 GiB of it). A parent places image, stack and heap below 384 GiB and starts the mapping windows below 448 GiB
/// (`loader::place`); what a program then puts in its windows is near their start.
const INPUT_AT: usize = 0x4000_0000_0000 + (500 << 30);
const OUTPUT_AT: usize = 0x4000_0000_0000 + (502 << 30);

/// A page's offset below 512 MiB, as random as where `address` is. The translator is started without the generator
/// (`console::shell::is_given_the_generator`), and what it needs here is a spread, not a secret. `which` gives each use other bits of it.
pub fn shift_by(address: *const u8, which: u32) -> usize {
    let page = address as u64 >> 12;
    let mixed = (page ^ u64::from(which)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    ((mixed >> 47) as usize) << 12
}

/// [`shift_by`] where something on the heap is.
fn shift(which: u32) -> usize {
    let on_the_heap = Box::new(0u8);
    shift_by(&raw const *on_the_heap, which)
}
/// The most bytes of input: what the shell hands over of files.
const MOST: usize = 4 << 20;
/// The most bytes of output: the most a translation is. The object handed over may hold fewer ([`Output::room`]).
pub const OUTPUT_MOST: usize = crate::translation_most::TRANSLATION_MOST;

/// One system call: its status.
///
/// # Safety
/// The call must change no memory that something here relies on.
unsafe fn syscall(number: u64, a: u64, b: u64, c: u64) -> u64 {
    let status: u64;
    // SAFETY: the caller's; the kernel changes only the registers named.
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") number => status,
            inlateout("rdi") a => _,
            inlateout("rsi") b => _,
            inlateout("rdx") c => _,
            inlateout("r10") 0u64 => _,
            inlateout("r8") 0u64 => _,
            inlateout("r9") 0u64 => _,
            inlateout("r12") 0u64 => _,
            inlateout("r13") 0u64 => _,
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }
    status
}

/// Why an object handed over could not be used.
pub struct Unusable {
    /// Memory was what was missing: a mapping's page tables come out of the program's budget.
    pub memory: bool,
    pub why: &'static str,
}

/// Maps the object in `slot` at `at`, where nothing is; `why` says which it was.
fn map(slot: u64, at: usize, why: &'static str) -> Result<(), Unusable> {
    // SAFETY: maps at an address where, as the caller says, nothing is.
    match unsafe { syscall(abi::call::MAP, slot, at as u64, 0) } {
        abi::status::OK => Ok(()),
        status => Err(Unusable { memory: status == abi::status::NO_MEMORY, why }),
    }
}

/// Maps the input handed over in `slot`: its bytes, which nothing writes.
pub fn map_input(slot: u64) -> Result<&'static [u8], Unusable> {
    let at = INPUT_AT + shift(1);
    // Once, as `main` calls it, so nothing is there.
    map(slot, at, "the input could not be mapped")?;
    // SAFETY: the parent made the object with its length in the first eight bytes and the file after it, and the
    // capability has no right to write, so nothing changes it. The parent is trusted for the length; it is held to the
    // most a file handed over has.
    unsafe {
        let length = (at as *const u64).read() as usize;
        if length > MOST {
            return Err(Unusable { memory: false, why: "the input is larger than 4 MiB, which is the most a file handed over has" });
        }
        Ok(core::slice::from_raw_parts((at + 8) as *const u8, length))
    }
}

/// The output handed over, mapped.
pub struct Output {
    at: usize,
}

/// Maps the output handed over in `slot`. Done before the compiler runs: its page tables are paid then, and not out of
/// what the compiler has left.
pub fn map_output(slot: u64) -> Result<Output, Unusable> {
    let at = OUTPUT_AT + shift(3);
    // Once, as `main` calls it, so nothing is there.
    map(slot, at, "the output could not be mapped")?;
    OUTPUT_MAPPED.store(at, core::sync::atomic::Ordering::Relaxed);
    Ok(Output { at })
}

/// Where the output was mapped, 0 before it was.
static OUTPUT_MAPPED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Puts `text`, of what went wrong, in the output in the place of a result, for the parent to say: it has no console of its own to
/// say it on. Only with an exit code that is not 0 does the parent take it for words (and it cleans them). Nothing if the output was not
/// mapped yet. At most [`SAID_MOST`] bytes.
pub fn say(text: &str) {
    let at = OUTPUT_MAPPED.load(core::sync::atomic::Ordering::Relaxed);
    if at != 0 {
        let text = &text.as_bytes()[..text.len().min(SAID_MOST)];
        // SAFETY: as in `Output::write`: the object is mapped at `at` with the right to write, its first eight bytes hold its size, and the
        // bytes go after them; at most `SAID_MOST` of them, far less than any output holds.
        unsafe {
            core::ptr::copy_nonoverlapping(text.as_ptr(), (at + 8) as *mut u8, text.len());
            (at as *mut u64).write_volatile(text.len() as u64);
        }
    }
}

/// The most bytes of words put in the output.
pub const SAID_MOST: usize = 2000;

impl Output {
    /// The most bytes this output takes: what its object holds, and no more than [`OUTPUT_MOST`]. To be asked before anything is
    /// written or said into it, as its first eight bytes are its size only until then.
    pub fn room(&self) -> usize {
        // SAFETY: the object is mapped at `at`, and the parent wrote its size, header included, into its first eight bytes.
        unsafe { (self.at as *const u64).read().saturating_sub(8).min(OUTPUT_MOST as u64) as usize }
    }

    /// Writes `bytes`, their length last: the shell makes the file when the program ends with code 0. `bytes` are no more
    /// than [`Self::room`].
    pub fn write(self, bytes: &[u8]) -> Result<(), &'static str> {
        let at = self.at;
        // SAFETY: the parent made the object and wrote its size, header included, into its first eight bytes; it is
        // mapped with the right to write, and read by the parent only when this program has ended or its console is
        // elsewhere, and then as it finds it. The room is held to the most an output has.
        unsafe {
            let room = (at as *const u64).read().saturating_sub(8).min(OUTPUT_MOST as u64) as usize;
            if bytes.len() > room {
                return Err("the output has no room for the result");
            }
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), (at + 8) as *mut u8, bytes.len());
            (at as *mut u64).write_volatile(bytes.len() as u64);
        }
        Ok(())
    }
}

/// Whether the program's budget pays for `bytes` more, now: asked by making an object of that size and giving it back.
pub fn memory_for(bytes: usize) -> bool {
    let Some(slot) = new_object(bytes.div_ceil(4096)) else { return false };
    // SAFETY: the object is mapped nowhere.
    unsafe { syscall(abi::call::DELETE, slot, 0, 0) };
    true
}

/// A new memory object of `pages` pages mapped at `at`, where nothing is: whether the budget paid for it and its tables.
pub fn map_new(pages: usize, at: usize) -> bool {
    let Some(slot) = new_object(pages) else { return false };
    // SAFETY: maps new memory at an address where, as the caller says, nothing is.
    if unsafe { syscall(abi::call::MAP, slot, at as u64, 0) } == abi::status::OK {
        return true;
    }
    // SAFETY: the object is mapped nowhere.
    unsafe { syscall(abi::call::DELETE, slot, 0, 0) };
    false
}

/// A new memory object of `pages` pages, if the budget pays for it: its slot.
fn new_object(pages: usize) -> Option<u64> {
    // A free place in the table. What the parent gave is at its start; the heap keeps one slot for each time it grows,
    // some dozen, and this one allocator's being `translate`'s, `std`'s heap takes none from the end. One that is taken is
    // passed over.
    for slot in (16..abi::PRINT_SLOT as u64).filter(|&slot| slot != abi::BUDGET_SLOT as u64) {
        // SAFETY: makes a memory object and maps nothing.
        match unsafe { syscall(abi::call::ALLOCATE, abi::BUDGET_SLOT as u64, pages as u64, slot) } {
            abi::status::OK => return Some(slot),
            abi::status::OCCUPIED => {}
            _ => return None,
        }
    }
    None
}
