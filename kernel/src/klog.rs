//! The kernel's own lines, kept in a ring that the shell reads
//! (`nacre_klog`; docs/terminal.md, "The kernel's log"). Only in a kernel with
//! the shell: any other keeps nothing.
//!
//! What a program writes is not kept, nor anything typed.
//!
//! Writing takes no lock and waits for nothing, so it may be done wherever the
//! kernel prints: early boot, an interrupt, any core, a panic.

/// Slots of the ring, and so bytes of log kept: two bytes of memory each, and
/// a page for the header. The test's ring is one that boot fills.
#[cfg(all(any(feature = "shell", feature = "ring-report"), not(feature = "log-wrap-test")))]
const SLOTS: usize = if cfg!(feature = "rt-report") { 32 * 1024 } else { 16 * 1024 };
#[cfg(feature = "log-wrap-test")]
const SLOTS: usize = 512;

#[cfg(any(feature = "shell", feature = "ring-report"))]
static RING: nacre_klog::Ring<SLOTS> = nacre_klog::Ring::new();

/// Keeps `text`, a part of the kernel's log.
pub fn keep(_text: &str) {
    #[cfg(feature = "shell")]
    RING.push(_text.as_bytes());
}

/// The kernels `nvme-save` and `rt-report`: the ring holds the lines of the
/// report and nothing else, a whole line at a time (`arch::nvmesave`).
#[cfg(feature = "ring-report")]
pub fn keep_line(line: &[u8]) {
    RING.push(line);
    RING.push(b"\n");
}

/// Where the ring is in the kernel's address space, and how many pages it is,
/// for the object a program maps it by. Whole pages with nothing else in them.
#[cfg(any(feature = "shell", feature = "ring-report"))]
pub fn pages() -> (usize, usize) {
    RING.publish();
    ((&raw const RING) as usize, size_of_val(&RING) / crate::mm::PAGE)
}
