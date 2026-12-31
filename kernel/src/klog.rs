//! The kernel's own lines, kept in a ring that the shell reads
//! (`nacre_klog`; docs/terminal.md, "The kernel's log"). Only in a kernel with
//! the shell: any other keeps nothing.
//!
//! What a program writes is not kept, nor anything typed.
//!
//! Writing takes no lock and waits for nothing, so it may be done wherever the
//! kernel prints: early boot, an interrupt, any core, a panic.

use core::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// Slots of the ring, and so bytes of log kept: two bytes of memory each, and
/// a page for the header. The test's ring is one that boot fills.
#[cfg(not(feature = "log-wrap-test"))]
const SLOTS: usize = if cfg!(feature = "rt-report") { 32 * 1024 } else { 16 * 1024 };
#[cfg(feature = "log-wrap-test")]
const SLOTS: usize = 512;

static RING: nacre_klog::Ring<SLOTS> = nacre_klog::Ring::new();

/// Keeps `text`, a part of the kernel's log.
pub fn keep(_text: &str) {
    // The report kernels' ring holds their report and nothing else.
    #[cfg(not(feature = "ring-report"))]
    {
        RING.push(_text.as_bytes());
        #[cfg(feature = "shell")]
        if let Some(&last) = _text.as_bytes().last() {
            BETWEEN.store(last == b'\n', core::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Whether this kernel may write its lines later (`docs/design-log-ring.md`).
/// Not one with `log-sync`, which is for finding hangs, nor one whose lines
/// are copied as they are written to a report, or whose ring is too small to
/// wait in.
pub const DEFERRABLE: bool = !cfg!(any(
    feature = "log-sync",
    feature = "log-wrap-test",
    feature = "ring-report",
    feature = "nvme-report",
    feature = "usb-report",
    feature = "storage-bench",
    feature = "bench"
));

static DEFERRED: AtomicBool = AtomicBool::new(false);

/// Whether a line is only kept, to be written later.
pub fn deferred() -> bool {
    DEFERRED.load(Relaxed)
}

pub fn set_deferred(deferred: bool) {
    DEFERRED.store(deferred, Relaxed);
}

/// Bytes ever logged.
pub fn head() -> u64 {
    RING.view().head()
}

/// The place of the oldest byte still kept.
pub fn oldest() -> u64 {
    RING.view().oldest()
}

/// The byte at `place`, if it is kept.
pub fn byte(place: u64) -> Option<u8> {
    RING.view().get(place)
}

/// Whether the log's last line has ended.
#[cfg(feature = "shell")]
static BETWEEN: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);

/// Whether a line of its own may be kept now without cutting another's.
#[cfg(target_arch = "x86_64")]
pub fn between_lines() -> bool {
    #[cfg(feature = "shell")]
    return BETWEEN.load(core::sync::atomic::Ordering::Relaxed);
    #[cfg(not(feature = "shell"))]
    false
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
