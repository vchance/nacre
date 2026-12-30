//! The kernel `nvme-save`'s part of the NVMe report (`docs/design-usb.md`
//! 10.8): the lines that belong to it are kept in the ring the root task has
//! read-only (`klog`), as they pass the console: the `nvme` driver's, which
//! start with `nvr: `, and the kernel's and programs' about PCI functions and
//! the IOMMU, which are the ones the report stick keeps. In `rt-report` it is
//! the lines that start with `rtr: `, and nothing else. The root task makes
//! the file's text of them; the kernel writes nothing.

use core::sync::atomic::{AtomicBool, Ordering::{AcqRel, Acquire, Release}};

use crate::raw_cell::RawCell;

/// The most bytes of a line that are kept. The kernel's line for a device of
/// eight functions that share a group is under 600; `nacre_report` takes as much.
const LINE_MOST: usize = 1024;

static BUSY: AtomicBool = AtomicBool::new(false);
/// A byte was dropped, or a line cut, and the ring has not been told.
static LOST: AtomicBool = AtomicBool::new(false);
/// The line so far, and its length; one more than `LINE_MOST` once it was cut.
static LINE: RawCell<([u8; LINE_MOST], usize)> = RawCell::new(([0; LINE_MOST], 0));

fn contains(line: &[u8], word: &[u8]) -> bool {
    line.windows(word.len()).any(|w| w == word)
}

/// Every byte the console writes, from any core. A byte that arrives while
/// another core is in here is dropped, as in the report stick's kernel: it
/// never blocks a core that is printing a fault. A dropped byte, or a kept
/// line that was cut, puts `nvr-lost` in the ring, and the report says it is
/// not whole.
pub fn tee(byte: u8) {
    if BUSY.swap(true, Acquire) {
        LOST.store(true, Release);
        return;
    }
    // SAFETY: `BUSY` is held.
    let (line, used) = unsafe { &mut *LINE.get() };
    match byte {
        b'\r' => {}
        b'\n' => {
            let whole = &line[..(*used).min(LINE_MOST)];
            let cut = *used > LINE_MOST;
            #[cfg(feature = "rt-report")]
            crate::rtholds::control(whole);
            let kept = if cfg!(feature = "rt-report") {
                whole.starts_with(b"rtr: ")
            } else {
                whole.starts_with(b"nvr: ") || contains(whole, b"pci ") || contains(whole, b"iommu")
            };
            if kept {
                if cut {
                    LOST.store(true, Release);
                }
                if LOST.swap(false, AcqRel) {
                    crate::klog::keep_line(b"nvr-lost");
                }
                crate::klog::keep_line(whole);
            }
            *used = 0;
        }
        _ if *used < LINE_MOST => {
            line[*used] = byte;
            *used += 1;
        }
        _ => *used = LINE_MOST + 1,
    }
    BUSY.store(false, Release);
}
