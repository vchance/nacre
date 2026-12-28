//! The boot information the kernel gives the root task (`abi::boot`), which the
//! root task passes on to the shell: the images, mapped, by name.

use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

use abi::boot::{ENTRY_WORDS, HEADER_WORDS, INFO_SLOT, MAGIC, MAX_IMAGES, SCREEN_WORD};

use crate::{Error, delete, map, slots};

/// Where the boot information is mapped, and where the images are: 448 GiB
/// into program memory, each in a region of its own of 1 GiB. An image is one
/// memory object of whatever size (it was at most 2 MiB while an object was);
/// the region is addresses set aside, 24 GiB for the 24 images the
/// information lists at most.
const INFO: usize = 0x4000_9000_0000;
const IMAGES: usize = 0x4070_0000_0000;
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
    images: [(&'static [u8], &'static [u8], u64); MAX_IMAGES],
    count: usize,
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
        map(INFO_SLOT as u64, INFO)?;
        // SAFETY: the page was just mapped read-only, and nothing writes it
        // while this program holds it.
        let info = unsafe { core::slice::from_raw_parts(INFO as *const u64, 4096 / 8) };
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
            images: [(&[], &[], 0); MAX_IMAGES],
            count: info[2] as usize,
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
            let at = IMAGES + i * REGION;
            // A program that was not given the image, as the shell is not given
            // the ones it does not run, has it as empty.
            let mapped = match map(slot, at) {
                Ok(()) => {
                    slots::reserve(slot);
                    true
                }
                Err(Error::NoCapability) => false,
                Err(error) => return Err(error),
            };
            // SAFETY: the two name words are part of the page above, which
            // stays mapped.
            let name = unsafe {
                core::slice::from_raw_parts((INFO + entry * 8) as *const u8, abi::NAME_BYTES)
            };
            let name = name.split(|&b| b == 0).next().unwrap_or(&[]);
            // `log` is no image: the kernel goes on writing it, so no slice
            // of bytes is made of it. [`Boot::log`] reads it.
            let live = name == b"log";
            if live && mapped {
                boot.log = Some((at, length));
            }
            let image = if mapped && !live {
                // SAFETY: the image was just mapped read-only for at least
                // `length` bytes, and nothing writes it.
                unsafe { core::slice::from_raw_parts(at as *const u8, length) }
            } else {
                &[]
            };
            boot.images[i] = (name, image, slot);
        }
        Ok(boot)
    }

    /// The image of the program `name`; empty, which no loader accepts, if the
    /// kernel has none by that name or it was given up.
    pub fn image(&self, name: &str) -> &'static [u8] {
        self.listed()
            .find(|(n, ..)| *n == name.as_bytes())
            .map_or(&[], |&(_, image, _)| image)
    }

    /// Whether this program was given the kernel's log and has not given it up.
    pub fn has_log(&self) -> bool {
        self.log.is_some() && self.listed().any(|(name, ..)| *name == b"log")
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
            .map(|&(name, _, slot)| (core::str::from_utf8(name).unwrap_or("?"), slot))
    }

    /// Deletes the capability to the image `name`, which unmaps it and frees
    /// its slot. From here `image` has it as empty and `entries` leaves it out:
    /// the address is no longer mapped, and the slot may hold something else.
    /// A slice taken from `image` before must not be read again.
    pub fn forget(&self, name: &str) -> Result<(), Error> {
        let gone = self.gone.load(Relaxed);
        for (i, &(n, _, slot)) in self.images[..self.count].iter().enumerate() {
            if n == name.as_bytes() && gone & 1 << i == 0 {
                delete(slot)?;
                self.gone.fetch_or(1 << i, Relaxed);
            }
        }
        Ok(())
    }

    fn listed(&self) -> impl Iterator<Item = &(&'static [u8], &'static [u8], u64)> {
        let gone = self.gone.load(Relaxed);
        self.images[..self.count]
            .iter()
            .enumerate()
            .filter(move |(i, _)| gone & 1 << i == 0)
            .map(|(_, entry)| entry)
    }
}
