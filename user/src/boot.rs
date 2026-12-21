//! The boot information the kernel gives the root task (`abi::boot`), which the
//! root task passes on to the shell: the images, mapped, by name.

use abi::boot::{ENTRY_WORDS, HEADER_WORDS, INFO_SLOT, MAGIC, MAX_IMAGES, SCREEN_WORD};

use crate::{Error, map};

/// Where the boot information is mapped, and where the images are: 448 GiB
/// into program memory, each in a region of its own of 1 GiB. An image is one
/// memory object of whatever size (it was at most 2 MiB while an object was);
/// the region is addresses set aside, 17 GiB for the 17 images the
/// information lists at most.
const INFO: usize = 0x4000_9000_0000;
const IMAGES: usize = 0x4070_0000_0000;
const REGION: usize = 1 << 30;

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
        };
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
                Ok(()) => true,
                Err(Error::NoCapability) => false,
                Err(error) => return Err(error),
            };
            // SAFETY: the two name words are part of the page above, which
            // stays mapped.
            let name = unsafe {
                core::slice::from_raw_parts((INFO + entry * 8) as *const u8, abi::NAME_BYTES)
            };
            let name = name.split(|&b| b == 0).next().unwrap_or(&[]);
            let image = if mapped {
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
    /// kernel has none by that name.
    pub fn image(&self, name: &str) -> &'static [u8] {
        self.images[..self.count]
            .iter()
            .find(|(n, ..)| *n == name.as_bytes())
            .map_or(&[], |&(_, image, _)| image)
    }

    /// The name and slot of each image, in the order listed.
    pub fn entries(&self) -> impl Iterator<Item = (&'static str, u64)> + '_ {
        self.images[..self.count]
            .iter()
            .map(|&(name, _, slot)| (core::str::from_utf8(name).unwrap_or("?"), slot))
    }
}
