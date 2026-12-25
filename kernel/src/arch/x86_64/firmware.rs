//! What the kernel asks the firmware for before it leaves boot services, and
//! cannot ask for after (`docs/entropy-and-time.md`): 32 bytes from the UEFI
//! random number protocol, if the firmware has one, and the time.
//!
//! UEFI's runtime services, `GetTime` among them, may be called after boot
//! services end only through a mapping the firmware is told of, on its own
//! terms; the kernel does not keep one. So the time is read here, once, with
//! the time-stamp counter beside it, and carried forward from that.

use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use nacre_core::entropy::wipe;
use nacre_core::secureboot::{Answers, State, Unreadable, Variable};
use nacre_core::wallclock::{Civil, firmware_time};

use super::efi::{BootServices, Guid, Status, TableHeader};

/// EFI_RNG_PROTOCOL (UEFI 2.4 and later, "Random Number Generator Protocol").
const RNG: Guid = Guid(0x3152_bca5, 0xeade, 0x433d, [0x86, 0x2e, 0xc0, 0x1c, 0xdc, 0x29, 0x1f, 0x44]);

#[repr(C)]
struct RngProtocol {
    get_info: usize,
    /// (this, algorithm: null for the firmware's default, length, bytes).
    get_rng: unsafe extern "efiapi" fn(*mut RngProtocol, *const Guid, usize, *mut u8) -> Status,
}

/// The start of the runtime services table: `GetTime` is its first service,
/// `GetVariable` its seventh.
#[repr(C)]
pub(super) struct RuntimeServices {
    header: TableHeader,
    /// (time, capabilities: may be null).
    get_time: unsafe extern "efiapi" fn(*mut Time, *mut c_void) -> Status,
    unused: [usize; 5],
    /// (name, vendor, attributes, size: in and out, data).
    get_variable: unsafe extern "efiapi" fn(*const u16, *const Guid, *mut u32, *mut usize, *mut u8) -> Status,
}

/// EFI_TIME.
#[repr(C)]
#[derive(Default)]
struct Time {
    year: u16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
    pad1: u8,
    nanosecond: u32,
    /// Minutes: local time is UTC less this. 2047 if the clock has no zone
    /// (`nacre_core::wallclock::UNSPECIFIED_ZONE`).
    time_zone: i16,
    daylight: u8,
    pad2: u8,
}

/// The firmware's random bytes, as four words, and how many bytes they are.
static SEED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static SEED_BYTES: AtomicU64 = AtomicU64::new(0);
/// The firmware's time in nanoseconds since 1970 UTC, or 0, and the
/// time-stamp counter when it was read.
static TIME: AtomicU64 = AtomicU64::new(0);
static TIME_CYCLES: AtomicU64 = AtomicU64::new(0);
/// Whether the firmware gave a time zone with it. Without one the time is the
/// clock's own, taken to be UTC, and vouches for nothing.
static TIME_ZONED: AtomicBool = AtomicBool::new(false);

/// Asks the firmware for random bytes and the time.
///
/// # Safety
/// `services` and `runtime` must be the firmware's live tables, before boot
/// services end.
pub(super) unsafe fn collect(services: *mut BootServices, runtime: *mut RuntimeServices) {
    let mut protocol: *mut c_void = core::ptr::null_mut();
    let mut bytes = [0u8; 32];
    // SAFETY: the caller's table is live, and the arguments are the
    // service's: a GUID, no registration, and where to put the interface.
    let found = unsafe { ((*services).locate_protocol)(&RNG, core::ptr::null_mut(), &mut protocol) };
    if found == 0 && !protocol.is_null() {
        let rng = protocol.cast::<RngProtocol>();
        // SAFETY: the firmware gave this interface for the protocol asked
        // for, and the buffer is `bytes.len()` bytes of ours.
        let status = unsafe { ((*rng).get_rng)(rng, core::ptr::null(), bytes.len(), bytes.as_mut_ptr()) };
        if status == 0 {
            for (word, chunk) in SEED.iter().zip(bytes.chunks_exact(8)) {
                word.store(u64::from_le_bytes(chunk.try_into().expect("8 bytes")), Relaxed);
            }
            SEED_BYTES.store(bytes.len() as u64, Relaxed);
        }
        wipe(&mut bytes);
    }
    if runtime.is_null() {
        return;
    }
    let mut time = Time::default();
    // SAFETY: the caller's table is live; `time` is ours, and the
    // capabilities are optional.
    let status = unsafe { ((*runtime).get_time)(&mut time, core::ptr::null_mut()) };
    let cycles = super::random::cycles();
    if status != 0 {
        return;
    }
    let civil = Civil {
        year: u32::from(time.year),
        month: u32::from(time.month),
        day: u32::from(time.day),
        hour: u32::from(time.hour),
        minute: u32::from(time.minute),
        second: u32::from(time.second),
    };
    // Checked all the way: a firmware that says the year is 2555 or later
    // has no time a `u64` of nanoseconds can hold, and so gave none.
    let Some((wall, zoned)) = firmware_time(civil, time.nanosecond, time.time_zone) else {
        return;
    };
    TIME.store(wall, Relaxed);
    TIME_ZONED.store(zoned, Relaxed);
    TIME_CYCLES.store(cycles, Relaxed);
}

/// `EFI_GLOBAL_VARIABLE`: the vendor of the firmware's own variables.
const GLOBAL: Guid = Guid(0x8be4_df61, 0x93ca, 0x11d2, [0xaa, 0x0d, 0x00, 0xe0, 0x98, 0x03, 0x2b, 0x8c]);

/// What the firmware says of Secure Boot (`docs/design-signed-boot.md` 2.4).
///
/// # Safety
/// `runtime` must be null or the firmware's live table, before boot services
/// end.
pub(super) unsafe fn secure_boot(runtime: *mut RuntimeServices) -> State {
    if runtime.is_null() {
        return State::Unreadable(Unreadable::NoService);
    }
    let read = |name: &str| {
        // UCS-2 with its terminator: the longest name has 12 letters.
        let mut wide = [0u16; 16];
        for (to, from) in wide.iter_mut().zip(name.bytes().take(15)) {
            *to = u16::from(from);
        }
        let (mut attributes, mut size, mut value) = (0u32, 1usize, 0xffu8);
        // SAFETY: the caller's table is live; the name is terminated, and
        // `size` says how long `value` is.
        let status = unsafe { ((*runtime).get_variable)(wide.as_ptr(), &GLOBAL, &mut attributes, &mut size, &mut value) };
        Variable::answered(status as u64, size, attributes, value)
    };
    State::of(&Answers {
        secure_boot: read("SecureBoot"),
        setup_mode: read("SetupMode"),
        audit_mode: read("AuditMode"),
        deployed_mode: read("DeployedMode"),
    })
}

/// The firmware's random bytes, once: they are erased here as they are given.
pub fn take_seed(mut give: impl FnMut(&[u8])) {
    let length = SEED_BYTES.swap(0, Relaxed) as usize;
    let mut bytes = [0u8; 32];
    for (chunk, word) in bytes.chunks_exact_mut(8).zip(&SEED) {
        chunk.copy_from_slice(&word.swap(0, Relaxed).to_le_bytes());
    }
    if length != 0 {
        give(&bytes[..length.min(32)]);
    }
    wipe(&mut bytes);
}

/// The firmware's time, the time-stamp counter when it was read, and whether
/// the firmware gave a time zone, if the firmware gave a time.
pub fn time() -> Option<(u64, u64, bool)> {
    let time = TIME.load(Relaxed);
    (time != 0).then(|| (time, TIME_CYCLES.load(Relaxed), TIME_ZONED.load(Relaxed)))
}
