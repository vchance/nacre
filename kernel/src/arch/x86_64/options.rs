//! The kernel's boot options (`docs/iommu.md` section 11.5): text compiled into
//! the image from `NACRE_BOOT_OPTIONS`, or in its place the text of the
//! file `\EFI\BOOT\NACRE.CFG` on the volume the kernel was loaded from, read
//! through the firmware's file system before boot services end. The kernel
//! has no command line: it is started as the removable-media default
//! (`BOOTX64.EFI`), which firmware gives no arguments.
//!
//! **The file is not signed, so it is not opened while the firmware checks
//! signatures**, or when it cannot be told whether it does
//! (`docs/design-signed-boot.md` 2.4). The compiled-in text is part of what was
//! signed.
//!
//! Without the file and the variable there are no options. Nothing here can
//! stop a boot: a file that is not there is no file, and one that is there and
//! cannot be opened or read turns sharing off, since it may have said so. What
//! the text means is `iommu::config`'s.

use core::ffi::c_void;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

use nacre_core::secureboot::{State, Unreadable};

use crate::arch::Console;
use crate::raw_cell::RawCell;

use super::efi::{BootServices, Guid, Status};

/// The most text kept. A longer file is cut here, and its last word may then
/// be cut too, which the parser counts as a word it did not understand.
const MOST: usize = 1024;

/// One byte more than is kept, to see that a file goes on.
static TEXT: RawCell<[u8; MOST + 1]> = RawCell::new([0; MOST + 1]);
static LENGTH: AtomicUsize = AtomicUsize::new(0);
/// The file is longer than `MOST`: what follows was not read.
static CUT: AtomicBool = AtomicBool::new(false);
/// The file is there and could not be opened or read.
static UNREAD: AtomicBool = AtomicBool::new(false);
/// Whether there was a file, whose text then stands in place of `BUILT_IN`.
static FILE_OPENED: AtomicBool = AtomicBool::new(false);

/// The options this image was built with.
const BUILT_IN: &str = match option_env!("NACRE_BOOT_OPTIONS") {
    Some(text) => text,
    None => "",
};
const _: () = assert!(BUILT_IN.len() <= MOST, "NACRE_BOOT_OPTIONS is too long");

/// Says in the image whether any options were compiled in, however they are
/// spelled: `scripts/laptop-stick.py` checks it.
#[cfg(feature = "full")]
const BUILT_IN_MARK: &str = match option_env!("NACRE_BOOT_OPTIONS") {
    Some(_) => "nacre-built-in-options: set;",
    None => "nacre-built-in-options: none;",
};

/// What `collect` was told of Secure Boot; until then, nothing is known.
static STATE: RawCell<State> = RawCell::new(State::Unreadable(Unreadable::NoService));

/// The options' text; empty if there are none.
pub fn bytes() -> &'static [u8] {
    if !FILE_OPENED.load(Relaxed) {
        return BUILT_IN.as_bytes();
    }
    let length = LENGTH.load(Relaxed).min(MOST);
    // SAFETY: written only by `collect`, on the one core that runs before
    // boot services end, and never after; `length` bytes of it are text.
    unsafe { &(&*TEXT.get())[..length] }
}

/// [`bytes`] as the root task of `full` is given it: with the image's own
/// `nvme=off` even where a file stands in its place, and a word for a file
/// that was not opened, cut or unread (`iommu::config::root_text`). Called
/// once, while one core runs.
#[cfg(feature = "full")]
pub fn root_bytes() -> &'static [u8] {
    // Kept in the image for whoever checks it; nothing reads it here.
    core::hint::black_box(BUILT_IN_MARK);
    static GIVEN: RawCell<[u8; MOST + 128]> = RawCell::new([0; MOST + 128]);
    // SAFETY: written only by `collect`, before boot services ended.
    let state = unsafe { &*STATE.get() };
    let file = iommu::config::File {
        not_opened: !state.allows_unsigned(),
        cut: CUT.load(Relaxed),
        unread: UNREAD.load(Relaxed),
    };
    // SAFETY: the caller is the one that starts the root task, once, before
    // any program runs; nothing else touches `GIVEN`.
    unsafe {
        let given = &mut *GIVEN.get();
        let length = iommu::config::root_text(bytes(), built_in(), file, given);
        &given[..length]
    }
}

/// The text compiled into the image, whether or not a file stands in its place.
pub fn built_in() -> &'static [u8] {
    BUILT_IN.as_bytes()
}

/// Whether the options are a file that was cut short, or not read.
pub fn cut() -> bool {
    CUT.load(Relaxed)
}

/// Says at boot what Secure Boot is, and where the options came from.
pub fn report() {
    // SAFETY: written only by `collect`, before boot services ended.
    let state = unsafe { &*STATE.get() };
    let _ = writeln!(Console, "secure boot: {state}");
    if !state.allows_unsigned() {
        let why = if *state == State::On { "is on" } else { "cannot be read" };
        let _ = writeln!(Console, "options: NACRE.CFG ignored, not opened: Secure Boot {why}");
    }
    if UNREAD.load(Relaxed) {
        let _ = writeln!(Console, "options: NACRE.CFG could not be read: shared groups are off");
    }
    if FILE_OPENED.load(Relaxed) {
        let _ = writeln!(Console, "options: {} bytes from NACRE.CFG", LENGTH.load(Relaxed));
        if cut() && !UNREAD.load(Relaxed) {
            let _ = writeln!(
                Console,
                "options: NACRE.CFG is longer than that and was cut: shared groups are off"
            );
        }
    } else if !BUILT_IN.is_empty() {
        let _ = writeln!(Console, "options: {} bytes from the image", BUILT_IN.len());
    }
}

const LOADED_IMAGE: Guid = Guid(
    0x5b1b_31a1,
    0x9562,
    0x11d2,
    [0x8e, 0x3f, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b],
);
const SIMPLE_FILE_SYSTEM: Guid = Guid(
    0x964e_5b22,
    0x6459,
    0x11d2,
    [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b],
);

/// `EFI_LOADED_IMAGE_PROTOCOL`, as far as the device the image came from.
#[repr(C)]
struct LoadedImage {
    revision: u32,
    parent: *mut c_void,
    system_table: *mut c_void,
    device: *mut c_void,
}

/// `EFI_SIMPLE_FILE_SYSTEM_PROTOCOL`.
#[repr(C)]
struct FileSystem {
    revision: u64,
    open_volume: unsafe extern "efiapi" fn(*mut FileSystem, *mut *mut File) -> Status,
}

/// `EFI_FILE_PROTOCOL`, as far as reading.
#[repr(C)]
struct File {
    revision: u64,
    open: unsafe extern "efiapi" fn(*mut File, *mut *mut File, *const u16, u64, u64) -> Status,
    close: unsafe extern "efiapi" fn(*mut File) -> Status,
    delete: usize,
    read: unsafe extern "efiapi" fn(*mut File, *mut usize, *mut c_void) -> Status,
}

const READ: u64 = 1;
/// `EFI_NOT_FOUND`: there is no such file.
const NOT_FOUND: Status = 1 << 63 | 14;
/// `EFI_UNSUPPORTED`: the handle has no such protocol.
const UNSUPPORTED: Status = 1 << 63 | 3;

/// There may be a file, and what it says is unknown.
fn unread() {
    CUT.store(true, Relaxed);
    UNREAD.store(true, Relaxed);
}

/// `\EFI\BOOT\NACRE.CFG`, in UCS-2 with its terminator.
const PATH: [u16; 21] = {
    let text = b"\\EFI\\BOOT\\NACRE.CFG\0";
    let mut path = [0u16; 21];
    let mut i = 0;
    while i < text.len() {
        path[i] = text[i] as u16;
        i += 1;
    }
    path
};
const _: () = assert!(b"\\EFI\\BOOT\\NACRE.CFG\0".len() == 20 && PATH[19] == 0);

/// Reads the options file, if the firmware has one for us and `state` allows
/// a file nobody signed.
///
/// # Safety
/// `image` and `services` must be the ones the firmware passed in, and boot
/// services must not have ended.
pub(super) unsafe fn collect(image: *mut c_void, services: *mut BootServices, state: State) {
    // SAFETY: one core runs, and nothing reads it until boot services end.
    unsafe { *STATE.get() = state };
    if !state.allows_unsigned() {
        return;
    }
    // SAFETY: the caller's table and handle are the firmware's; each call is
    // made as the UEFI specification gives it (sections 9.1, 13.4 and 13.5),
    // each returned pointer is used only after its call succeeded and gave
    // one, and the buffer is ours, `MOST` bytes long, with one core running.
    unsafe {
        let mut loaded: *mut c_void = core::ptr::null_mut();
        let status = ((*services).handle_protocol)(image, &LOADED_IMAGE, &mut loaded);
        // The firmware owes every image this protocol: without it, where the
        // image came from is unknown.
        if status != 0 || loaded.is_null() {
            unread();
            return;
        }
        let device = (*loaded.cast::<LoadedImage>()).device;
        // An image that was not loaded from a device, or from one with no
        // file system (the network, memory as with QEMU's `-kernel`), has no
        // file beside it: that is a boot, not a failure.
        if device.is_null() {
            return;
        }
        let mut system: *mut c_void = core::ptr::null_mut();
        let status = ((*services).handle_protocol)(device, &SIMPLE_FILE_SYSTEM, &mut system);
        if status == UNSUPPORTED {
            return;
        }
        if status != 0 || system.is_null() {
            unread();
            return;
        }
        let system = system.cast::<FileSystem>();
        let mut root: *mut File = core::ptr::null_mut();
        // A volume that is there and does not open may hold the file.
        if ((*system).open_volume)(system, &mut root) != 0 || root.is_null() {
            unread();
            return;
        }
        let mut file: *mut File = core::ptr::null_mut();
        let status = ((*root).open)(root, &mut file, PATH.as_ptr(), READ, 0);
        if status != 0 && status != NOT_FOUND {
            unread();
        }
        if status == 0 && !file.is_null() {
            FILE_OPENED.store(true, Relaxed);
            let mut size = MOST + 1;
            if ((*file).read)(file, &mut size, TEXT.get().cast()) == 0 {
                CUT.store(size > MOST, Relaxed);
                LENGTH.store(size.min(MOST), Relaxed);
            } else {
                unread();
            }
            ((*file).close)(file);
        }
        ((*root).close)(root);
    }
}
