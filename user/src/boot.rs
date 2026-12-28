//! The boot information the kernel gives the root task (`abi::boot`), which the
//! root task passes on to the shell: the images, mapped, by name.

use crate::mapping::Spot;
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

use abi::boot::{ENTRY_WORDS, HEADER_WORDS, INFO_SLOT, MAGIC, MAX_IMAGES, SCREEN_WORD};

use crate::{Error, delete, map, slots};

/// Where the boot information is mapped, and where the images are, among this
/// program's windows (`mapping.rs`), each image in a region of its own of 1 GiB. An image is one
/// memory object of whatever size (it was at most 2 MiB while an object was);
/// the region is addresses set aside, 24 GiB for the 24 images the
/// information lists at most.
const INFO: Spot = crate::spot!(0x9000_0000, 4096);
const IMAGES: Spot = crate::spot!(0xa_0000_0000, MAX_IMAGES * REGION);
const REGION: usize = 1 << 30;
const _: () = assert!(MAX_IMAGES <= 32, "the images given up are one word");

/// The part of the screen a console program may be given: the physical
/// address of its memory, its size in pixels, pixels per line and how a pixel
/// keeps its colour (`font::Layout::code`).
#[derive(Clone, Copy)]
pub struct Screen {
    pub base: usize,
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub layout: u8,
}

impl Screen {
    /// The pages of its memory.
    pub fn pages(&self) -> usize {
        (self.height * self.stride * 4).div_ceil(4096)
    }
}

/// What the kernel handed over.
pub struct Boot {
    /// The address of kernel code, for the intruder to try to read.
    pub kernel: u64,
    pub screen: Option<Screen>,
    /// The information itself, which stays mapped: the entries are read there,
    /// for a table of them here would be on the first stack, once a copy.
    info: &'static [u64],
    count: usize,
    /// Bit `i`: the image of entry `i` is mapped.
    mapped: u32,
    /// Where the kernel's log is mapped and how long it is, if listed and
    /// given.
    log: Option<(usize, usize)>,
    /// Bit `i`: entry `i` was given up (`forget`).
    gone: AtomicU32,
}

impl Boot {
    /// Maps the information in slot `INFO_SLOT` and the images it lists, which
    /// are in the slots it says. Once only.
    pub fn read() -> Result<Boot, Error> {
        map(INFO_SLOT as u64, INFO.at(4096))?;
        // SAFETY: the page was just mapped read-only, and nothing writes it
        // while this program holds it.
        let info = unsafe { core::slice::from_raw_parts(INFO.here() as *const u64, 4096 / 8) };
        if info[0] != MAGIC || info[2] > MAX_IMAGES as u64 {
            return Err(Error::Invalid);
        }
        let mut boot = Boot {
            kernel: info[1],
            screen: (info[SCREEN_WORD] != 0).then(|| Screen {
                base: info[SCREEN_WORD] as usize,
                width: info[SCREEN_WORD + 1] as usize,
                height: info[SCREEN_WORD + 2] as usize,
                stride: (info[SCREEN_WORD + 3] & 0xffff_ffff) as usize,
                layout: (info[SCREEN_WORD + 3] >> 32) as u8,
            }),
            info,
            count: info[2] as usize,
            mapped: 0,
            log: None,
            gone: AtomicU32::new(0),
        };
        // What the kernel filled, the library cannot know of: without this its
        // count of free slots says too many.
        slots::reserve(INFO_SLOT as u64);
        for i in 0..boot.count {
            let entry = HEADER_WORDS + i * ENTRY_WORDS;
            let (length, slot) = (info[entry + 2] as usize, info[entry + 3]);
            if length > REGION {
                return Err(Error::Invalid);
            }
            let window = IMAGES.part(i * REGION, length);
            let at = window.get();
            // A program that was not given the image, as the shell is not given
            // the ones it does not run, has it as empty.
            let mapped = match map(slot, window) {
                Ok(()) => {
                    slots::reserve(slot);
                    true
                }
                Err(Error::NoCapability) => false,
                Err(error) => return Err(error),
            };
            // `log` is no image: the kernel goes on writing it, so no slice
            // of bytes is made of it. [`Boot::log`] reads it.
            if boot.name(i) == b"log" {
                if mapped {
                    boot.log = Some((at, length));
                }
            } else if mapped {
                boot.mapped |= 1 << i;
            }
        }
        Ok(boot)
    }

    /// The image of the program `name`; empty, which no loader accepts, if the
    /// kernel has none by that name or it was given up.
    pub fn image(&self, name: &str) -> &'static [u8] {
        self.listed()
            .find(|&i| self.name(i) == name.as_bytes())
            .map_or(&[], |i| self.bytes(i))
    }

    /// Whether this program was given the kernel's log and has not given it up.
    pub fn has_log(&self) -> bool {
        self.log.is_some() && self.listed().any(|i| self.name(i) == b"log")
    }

    /// The kernel's log (`docs/terminal.md`), if `has_log`. The borrow is
    /// exclusive, so that it cannot be forgotten, and so unmapped, while the
    /// view is held.
    pub fn log(&mut self) -> Option<nacre_klog::View<'_>> {
        use nacre_klog::{HEADER, Header, View};
        let (at, length) = self.log?;
        if !self.has_log() {
            return None;
        }
        // SAFETY: the pages are mapped read-only at `at`, which is page
        // aligned, while the entry is listed, and the exclusive borrow of
        // `self` keeps `forget` from being called while the view lives. The
        // kernel writes them; all of the header is atomics.
        let header = unsafe { &*(at as *const Header) };
        let most = length.saturating_sub(HEADER) / 2;
        let count = (header.slots.load(Relaxed) as usize).min(most);
        // SAFETY: `count` slots from `HEADER` lie within the `length` mapped
        // bytes, and are atomics.
        let slots = unsafe { core::slice::from_raw_parts((at + HEADER) as *const core::sync::atomic::AtomicU16, count) };
        (count != 0).then(|| View::new(header, slots))
    }

    /// The name and slot of each image that was not given up, in the order
    /// listed.
    pub fn entries(&self) -> impl Iterator<Item = (&'static str, u64)> + '_ {
        self.listed()
            .map(|i| (core::str::from_utf8(self.name(i)).unwrap_or("?"), self.slot(i)))
    }

    /// Deletes the capability to the image `name`, which unmaps it and frees
    /// its slot. From here `image` has it as empty and `entries` leaves it out:
    /// the address is no longer mapped, and the slot may hold something else.
    /// A slice taken from `image` before must not be read again.
    pub fn forget(&self, name: &str) -> Result<(), Error> {
        for i in self.listed() {
            if self.name(i) == name.as_bytes() {
                delete(self.slot(i))?;
                self.gone.fetch_or(1 << i, Relaxed);
            }
        }
        Ok(())
    }

    /// The entries that were not given up when this was called, by number.
    fn listed(&self) -> impl Iterator<Item = usize> + use<> {
        let gone = self.gone.load(Relaxed);
        (0..self.count).filter(move |i| gone & 1 << i == 0)
    }

    /// The words of entry `i`, which is below `count`.
    fn entry(&self, i: usize) -> &'static [u64] {
        &self.info[HEADER_WORDS + i * ENTRY_WORDS..][..ENTRY_WORDS]
    }

    fn name(&self, i: usize) -> &'static [u8] {
        let words = &self.entry(i)[..abi::NAME_BYTES / 8];
        // SAFETY: the name's words, as bytes, in a page that stays mapped and
        // that nothing writes.
        let name = unsafe { core::slice::from_raw_parts(words.as_ptr().cast::<u8>(), abi::NAME_BYTES) };
        name.split(|&b| b == 0).next().unwrap_or(&[])
    }

    fn slot(&self, i: usize) -> u64 {
        self.entry(i)[3]
    }

    /// The image of entry `i`; empty if this program was not given it, or if
    /// it is no image.
    fn bytes(&self, i: usize) -> &'static [u8] {
        if self.mapped & 1 << i == 0 {
            return &[];
        }
        // SAFETY: `read` mapped the image read-only at this address, for at
        // least the length listed, and nothing writes it. Until it is given
        // up, which `forget` warns of and `listed` leaves out.
        unsafe { core::slice::from_raw_parts((IMAGES.here() + i * REGION) as *const u8, self.entry(i)[2] as usize) }
    }
}

/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[crate::mapping::Spot] = &[INFO, IMAGES];
