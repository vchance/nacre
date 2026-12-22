//! Writing one file of results to the USB stick the kernel was loaded from,
//! through the firmware's file system, while boot services run. For the
//! measuring build (`laptop`) and the hardware report (`hwreport`).
//!
//! **Which disk.** The only file system asked for is that of the device the
//! firmware says this image was loaded from (`EFI_LOADED_IMAGE_PROTOCOL`), and
//! it is written only if that device's path goes through USB. No other handle
//! is looked up, so an internal disk is never written, even by a copy of this
//! kernel put on one.

use core::ffi::c_void;

use crate::raw_cell::RawCell;

use super::efi::{BootServices, Guid, Status};

const LOADED_IMAGE: Guid = Guid(0x5b1b_31a1, 0x9562, 0x11d2, [0x8e, 0x3f, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b]);
const DEVICE_PATH: Guid = Guid(0x0957_6e91, 0x6d3f, 0x11d2, [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b]);
const SIMPLE_FILE_SYSTEM: Guid = Guid(0x964e_5b22, 0x6459, 0x11d2, [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b]);

#[repr(C)]
struct LoadedImage {
    revision: u32,
    parent: *mut c_void,
    system_table: *mut c_void,
    device: *mut c_void,
}

#[repr(C)]
struct FileSystem {
    revision: u64,
    open_volume: unsafe extern "efiapi" fn(*mut FileSystem, *mut *mut File) -> Status,
}

#[repr(C)]
struct File {
    revision: u64,
    open: unsafe extern "efiapi" fn(*mut File, *mut *mut File, *const u16, u64, u64) -> Status,
    close: unsafe extern "efiapi" fn(*mut File) -> Status,
    delete: unsafe extern "efiapi" fn(*mut File) -> Status,
    read: unsafe extern "efiapi" fn(*mut File, *mut usize, *mut u8) -> Status,
    write: unsafe extern "efiapi" fn(*mut File, *mut usize, *const u8) -> Status,
    get_position: usize,
    set_position: usize,
    get_info: usize,
    set_info: usize,
    flush: unsafe extern "efiapi" fn(*mut File) -> Status,
}

const NOT_FOUND: Status = 1 << 63 | 14;
const READ: u64 = 1;
#[cfg(feature = "storage-bench")]
const READ_WRITE: u64 = 3;
const CREATE: u64 = 1 << 63 | 0b11;

/// What a file written is read back into, and so the most one may hold.
pub const MOST: usize = 64 * 1024;
static BACK: RawCell<[u8; MOST]> = RawCell::new([0; MOST]);

/// Whether the device path of `device` has a USB node.
///
/// # Safety
/// `services` must be live and `device` a handle of the firmware's.
unsafe fn over_usb(services: *mut BootServices, device: *mut c_void) -> bool {
    // SAFETY: a device path is a list of nodes, each giving its length, ended
    // by one of type 0x7f (UEFI, "Device Path Protocol").
    unsafe {
        let mut path: *mut c_void = core::ptr::null_mut();
        if ((*services).handle_protocol)(device, &DEVICE_PATH, &mut path) != 0 || path.is_null() {
            return false;
        }
        let mut node = path.cast::<u8>().cast_const();
        for _ in 0..64 {
            let (kind, sub) = (node.read(), node.add(1).read());
            let length = usize::from(node.add(2).read()) | usize::from(node.add(3).read()) << 8;
            if kind == 0x7f || length < 4 {
                break;
            }
            // Messaging, USB.
            if kind == 3 && sub == 5 {
                return true;
            }
            node = node.add(length);
        }
        false
    }
}

/// The device this image was loaded from, if it is reached over USB.
///
/// # Safety
/// `image` and `services` must be the firmware's, with boot services live.
pub unsafe fn usb_device(image: *mut c_void, services: *mut BootServices) -> Result<*mut c_void, &'static str> {
    // SAFETY: each call is made as the UEFI specification gives it, and each
    // pointer is used only after its call succeeded and gave one.
    unsafe {
        let mut loaded: *mut c_void = core::ptr::null_mut();
        if ((*services).handle_protocol)(image, &LOADED_IMAGE, &mut loaded) != 0 || loaded.is_null() {
            return Err("the firmware does not say where this was loaded from");
        }
        let device = (*loaded.cast::<LoadedImage>()).device;
        if device.is_null() || !over_usb(services, device) {
            return Err("this was not loaded from a USB device, and nothing else is written");
        }
        Ok(device)
    }
}

/// Writes `text` to a new file `<prefix><rev>.TXT` (or `-2`, `-3`, ...) in the
/// root of the volume the image was loaded from, and reads it back. `path` is
/// left holding the name.
///
/// # Safety
/// `image` and `services` must be the firmware's, with boot services live.
pub unsafe fn write_file(
    image: *mut c_void,
    services: *mut BootServices,
    prefix: &[u8],
    revision: &str,
    text: &[u8],
    path: &mut [u16; 40],
) -> Result<(), &'static str> {
    // SAFETY: the caller's promise, and each call below is made as the UEFI
    // specification gives it, each pointer used only after its call succeeded
    // and gave one.
    unsafe {
        let device = usb_device(image, services)?;
        let mut system: *mut c_void = core::ptr::null_mut();
        if ((*services).handle_protocol)(device, &SIMPLE_FILE_SYSTEM, &mut system) != 0 || system.is_null() {
            return Err("no file system on the stick");
        }
        let system = system.cast::<FileSystem>();
        let mut root: *mut File = core::ptr::null_mut();
        if ((*system).open_volume)(system, &mut root) != 0 || root.is_null() {
            return Err("the stick's volume does not open");
        }
        for number in 1..=9u8 {
            *path = [0; 40];
            let suffix = [b'-', b'0' + number];
            let parts: [&[u8]; 4] = [
                prefix,
                revision.as_bytes(),
                if number == 1 { b"" } else { &suffix },
                b".TXT",
            ];
            for (to, from) in path.iter_mut().zip(parts.iter().copied().flatten()).take(39) {
                *to = u16::from(*from);
            }
            let mut file: *mut File = core::ptr::null_mut();
            let found = ((*root).open)(root, &mut file, path.as_ptr(), READ, 0);
            if found == 0 {
                ((*file).close)(file);
                continue;
            }
            if found != NOT_FOUND {
                return Err("the stick cannot be read");
            }
            if ((*root).open)(root, &mut file, path.as_ptr(), CREATE, 0) != 0 {
                return Err("the file cannot be made: is the stick write-protected or full?");
            }
            let mut size = text.len();
            let written = ((*file).write)(file, &mut size, text.as_ptr()) == 0 && size == text.len();
            let flushed = ((*file).flush)(file) == 0;
            ((*file).close)(file);
            if !written || !flushed {
                return Err("writing the file failed");
            }
            let back = &mut *BACK.get();
            let mut size = back.len();
            if ((*root).open)(root, &mut file, path.as_ptr(), READ, 0) != 0 {
                return Err("the file written does not open");
            }
            let read = ((*file).read)(file, &mut size, back.as_mut_ptr()) == 0;
            ((*file).close)(file);
            ((*root).close)(root);
            return if read && &back[..size] == text {
                Ok(())
            } else {
                Err("the file written does not read back")
            };
        }
        Err("there are nine files of this revision already")
    }
}

/// The root of the volume of the USB device the image was loaded from.
///
/// # Safety
/// `image` and `services` must be the firmware's, with boot services live.
#[cfg(feature = "storage-bench")]
unsafe fn root(image: *mut c_void, services: *mut BootServices) -> Result<*mut File, &'static str> {
    // SAFETY: the caller's promise, and each call is made as the UEFI
    // specification gives it, each pointer used only after its call succeeded.
    unsafe {
        let device = usb_device(image, services)?;
        let mut system: *mut c_void = core::ptr::null_mut();
        if ((*services).handle_protocol)(device, &SIMPLE_FILE_SYSTEM, &mut system) != 0 || system.is_null() {
            return Err("no file system on the stick");
        }
        let system = system.cast::<FileSystem>();
        let mut root: *mut File = core::ptr::null_mut();
        if ((*system).open_volume)(system, &mut root) != 0 || root.is_null() {
            return Err("the stick's volume does not open");
        }
        Ok(root)
    }
}

#[cfg(feature = "storage-bench")]
fn wide(name: &[u8]) -> [u16; 40] {
    let mut out = [0u16; 40];
    for (to, from) in out.iter_mut().zip(name.iter().take(39)) {
        *to = u16::from(*from);
    }
    out
}

/// What a marker file on the stick is asked to do.
#[cfg(feature = "storage-bench")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Marker {
    /// Say whether it is there.
    Look,
    /// Make it, empty, if it is not there; says whether it was.
    Make,
    /// Delete it if it is there; says whether it was.
    Remove,
}

/// A marker file `name` (8.3 or long, ASCII) in the root of the stick the image
/// was loaded from: whether it was there before. Touches no other file.
///
/// # Safety
/// `image` and `services` must be the firmware's, with boot services live.
#[cfg(feature = "storage-bench")]
pub unsafe fn marker(image: *mut c_void, services: *mut BootServices, name: &[u8], what: Marker) -> Result<bool, &'static str> {
    // SAFETY: the caller's promise, and as in `write_file`.
    unsafe {
        let root = root(image, services)?;
        let path = wide(name);
        let mut file: *mut File = core::ptr::null_mut();
        let found = ((*root).open)(root, &mut file, path.as_ptr(), if what == Marker::Remove { READ_WRITE } else { READ }, 0);
        let answer = if found == 0 {
            if what == Marker::Remove {
                // Deleting closes the handle.
                if ((*file).delete)(file) != 0 {
                    ((*root).close)(root);
                    return Err("the marker file cannot be deleted");
                }
            } else {
                ((*file).close)(file);
            }
            true
        } else if found == NOT_FOUND {
            if what == Marker::Make {
                if ((*root).open)(root, &mut file, path.as_ptr(), CREATE, 0) != 0 {
                    ((*root).close)(root);
                    return Err("the marker file cannot be made: is the stick write-protected or full?");
                }
                let flushed = ((*file).flush)(file) == 0;
                ((*file).close)(file);
                if !flushed {
                    ((*root).close)(root);
                    return Err("the marker file cannot be flushed");
                }
            }
            false
        } else {
            ((*root).close)(root);
            return Err("the stick cannot be read");
        };
        ((*root).close)(root);
        Ok(answer)
    }
}
