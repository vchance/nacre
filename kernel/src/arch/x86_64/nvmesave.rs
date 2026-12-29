//! The kernel `nvme-save`'s part of the NVMe report (`docs/design-usb.md`
//! 10.8): the lines that belong to it are kept in the ring the root task has
//! read-only (`klog`), as they pass the console: the `nvme` driver's, which
//! start with `nvr: `, and the kernel's and programs' about PCI functions and
//! the IOMMU, which are the ones the report stick keeps. The root task makes
//! the file's text of them; the kernel writes nothing.

use core::sync::atomic::{AtomicBool, Ordering::{Acquire, Release}};

use crate::raw_cell::RawCell;

/// The most bytes of a line that are kept.
const LINE_MOST: usize = 240;

static BUSY: AtomicBool = AtomicBool::new(false);
static LINE: RawCell<([u8; LINE_MOST], usize)> = RawCell::new(([0; LINE_MOST], 0));

fn contains(line: &[u8], word: &[u8]) -> bool {
    line.windows(word.len()).any(|w| w == word)
}

/// Every byte the console writes, from any core. A byte that arrives while
/// another core is in here is dropped, as in the report stick's kernel: it can
/// cost a line and never blocks a core that is printing a fault.
pub fn tee(byte: u8) {
    if BUSY.swap(true, Acquire) {
        return;
    }
    // SAFETY: `BUSY` is held.
    let (line, used) = unsafe { &mut *LINE.get() };
    match byte {
        b'\r' => {}
        b'\n' => {
            let whole = &line[..*used];
            if whole.starts_with(b"nvr: ") || contains(whole, b"pci ") || contains(whole, b"iommu") {
                crate::klog::keep_line(whole);
            }
            *used = 0;
        }
        _ if *used < LINE_MOST => {
            line[*used] = byte;
            *used += 1;
        }
        _ => {}
    }
    BUSY.store(false, Release);
}
