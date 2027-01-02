//! What the clearing stick (`docs/design-nvme.md` section 15) does around the
//! zeroing: it looks at what the window holds, has a person type a line before
//! the first write, and makes an empty volume in the window afterwards. Every
//! command goes through [`Controller`], and so through the gate.

use core::sync::atomic::{Ordering, fence};

use nacre_files::open::{Holds, Opened, holds, may_format, open_pool};
use nacre_fs::device::{BLOCK, BlockDevice, DeviceError, DeviceInfo};
use nacre_fs::format::{LABEL_MAGIC, VERSION};
use nacre_fs::{FormatOptions, Fs, Retention, Stamp};
use nacre_nvme::gate::Gate;
use nacre_nvme::zero::{Consent, EARLIER_MAGIC, Size, holds_label};
use nacre_nvme::{Controller, Error, Namespace};
use user::terminal::{Client, Input};
use user::{clock, println};

use super::{CONSOLE, ENTROPY, Machine, PAGE, ZEROS_AT, ZEROS_IOVA, ZEROS_PAGES, end_stuck, text};

/// The first line of the question, in the binary in one piece: what
/// `scripts/laptop-stick.py` knows a stick that asks by.
const ERASES: &str = "nvz: THIS STICK ERASES ONE PARTITION OF THIS COMPUTER'S DRIVE.";
/// How often a line that is not the one asked for may be typed.
const TRIES: usize = 3;
/// How long a line is waited for.
const PATIENCE_NS: u64 = 600 * 1_000_000_000;

/// From here on, what this program prints goes to the console it was lent, the
/// large part of the screen, and no longer to the kernel's five lines: the
/// person has to read it. False, with nothing changed, if the console takes no
/// text.
pub fn speak_to_the_person() -> bool {
    fn out(bytes: &[u8]) -> bool {
        Client { endpoint: CONSOLE }.write(bytes).is_ok()
    }
    if !out(b"\n") {
        return false;
    }
    user::set_sink(out);
    // Without this capability every `println` takes the other way.
    user::delete(abi::PRINT_SLOT as u64).is_ok()
}

/// Sixteen bytes that tell the new volume from every other. No secret, so a
/// generator that is not seeded will do.
pub fn identifier() -> Result<[u8; 16], &'static str> {
    let mut id = [0u8; 16];
    user::entropy::fill_weak(ENTROPY, &mut id).map_err(|_| "no random bytes for the new volume's identifier")?;
    if id == [0; 16] { Err("the generator gave zeros") } else { Ok(id) }
}

/// The window as the file system sees it: blocks of 4096 bytes from the
/// window's first. What goes to and from the drive goes through the memory at
/// [`ZEROS_AT`], which is mapped for the device.
pub struct Window<'a> {
    pub controller: &'a mut Controller<Machine>,
    pub gate: Gate,
}

impl Window<'_> {
    /// The drive's block where block `block` of the window is, for `bytes`
    /// bytes that lie inside the window.
    fn lba(&self, block: u64, bytes: usize) -> Result<u64, DeviceError> {
        let end = block.checked_add((bytes / BLOCK) as u64).ok_or(DeviceError::Range)?;
        if !bytes.is_multiple_of(BLOCK) || end > self.info().blocks {
            return Err(DeviceError::Range);
        }
        Ok(self.gate.first + block * (BLOCK as u64 / u64::from(self.gate.block_bytes)))
    }
}

/// A command that failed: a drive that does not stop ends this program, as
/// everywhere in the driver.
fn failed(why: Error) -> DeviceError {
    if why.reason("").is_none() {
        end_stuck();
    }
    DeviceError::Gone
}

const BUFFER: usize = ZEROS_PAGES * PAGE;

impl BlockDevice for Window<'_> {
    fn info(&self) -> DeviceInfo {
        DeviceInfo {
            blocks: self.gate.count / (BLOCK as u64 / u64::from(self.gate.block_bytes)),
            atomic_bytes: self.gate.block_bytes,
            volatile_cache: true,
            flush: true,
            fua: false,
            read_only: false,
        }
    }

    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        self.lba(block, buffer.len())?;
        for (at, part) in (block..).step_by(BUFFER / BLOCK).zip(buffer.chunks_mut(BUFFER)) {
            let lba = self.lba(at, part.len())?;
            self.controller.read(lba, part.len() as u64, ZEROS_IOVA).map_err(failed)?;
            fence(Ordering::Acquire);
            // SAFETY: `BUFFER` bytes are mapped at `ZEROS_AT` for as long as
            // the program runs, `part` is no longer and is not among them, and
            // the read that filled them has completed.
            unsafe { core::ptr::copy_nonoverlapping(ZEROS_AT.here() as *const u8, part.as_mut_ptr(), part.len()) };
        }
        Ok(())
    }

    fn write(&mut self, block: u64, data: &[u8], _fua: bool) -> Result<(), DeviceError> {
        self.lba(block, data.len())?;
        for (at, part) in (block..).step_by(BUFFER / BLOCK).zip(data.chunks(BUFFER)) {
            let lba = self.lba(at, part.len())?;
            // SAFETY: as in `read`, the other way; no command is in flight.
            unsafe { core::ptr::copy_nonoverlapping(part.as_ptr(), ZEROS_AT.here() as *mut u8, part.len()) };
            fence(Ordering::SeqCst);
            self.controller.write(lba, part.len() as u64, ZEROS_IOVA).map_err(failed)?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        self.controller.flush().map_err(failed)
    }
}

/// What the window holds, in words for the person; an error if it holds a
/// volume of the present format, or something of one, which this stick never
/// erases. Reads only.
pub fn look(window: &mut Window<'_>) -> Result<&'static str, &'static str> {
    let last = window.info().blocks.checked_sub(1).ok_or("the window is smaller than one pool block")?;
    let mut block = [0u8; BLOCK];
    let (mut labelled, mut earlier, mut zero) = (false, false, true);
    for (name, at) in [("first", 0), ("last", last)] {
        window.read(at, &mut block).map_err(|_| "the window's label blocks could not be read")?;
        if holds_label(&block, &LABEL_MAGIC) {
            println!("nvz: the {name} block of the window holds a Pearl label");
            labelled = true;
        }
        earlier |= holds_label(&block, &EARLIER_MAGIC);
        zero &= block.iter().all(|&b| b == 0);
    }
    let held = holds(window);
    if !labelled && held == Holds::Nothing {
        println!("nvz: no Pearl label at either end of the window");
        return Ok(if earlier {
            "a Nacre volume of an earlier format, which this Nacre cannot read: every file on it is erased"
        } else if zero {
            "zeros at both ends: no volume"
        } else {
            "data that is no Nacre volume: all of it is erased"
        });
    }
    // Power lost while this stick made the volume: labels, and no state yet.
    if held == Holds::Traces && may_format(true, window).is_ok() {
        return Ok("a Nacre volume whose making was cut short: it holds no files");
    }
    if held == Holds::Unread {
        return Err("the places where a volume says what it is could not all be read; nothing was written");
    }
    println!("nvz: if this stick has just made that volume, its work is done: start the everyday stick");
    Err("the window holds a formatted pool; nothing was written")
}

/// Says what is about to be erased and waits for the line that allows it.
pub fn ask(window: &Gate, namespace: &Namespace, held: &str) -> Result<(), &'static str> {
    let drive = &namespace.drive;
    let size = Size(window.count.saturating_mul(u64::from(window.block_bytes)));
    let consent = Consent(size);
    println!("nvz:");
    println!("{}", core::hint::black_box(ERASES));
    println!("nvz:   the drive:      {}, {}", text(&namespace.controller.model), Size(drive.blocks.saturating_mul(u64::from(drive.block_bytes))));
    println!("nvz:   the partition:  the Nacre partition, {size}, blocks {} to {}", window.first, window.first + window.count - 1);
    println!("nvz:   it holds:       {held}");
    println!("nvz: No other partition is written. Afterwards it is a new, empty Nacre volume.");
    let console = Client { endpoint: CONSOLE };
    for _ in 0..TRIES {
        println!("nvz: To erase it, type exactly this line and press Enter:  {consent}");
        println!("nvz: Anything else erases nothing, and so does switching the computer off now.");
        let mut line = [0u8; 64];
        let mut length = 0;
        let until = clock().saturating_add(PATIENCE_NS);
        'line: loop {
            match console.read_until(until) {
                Ok(Input::Data(piece)) => {
                    for &byte in piece.as_bytes() {
                        if byte == b'\n' {
                            break 'line;
                        }
                        // A line that is too long is no line of ours.
                        if let Some(place) = line.get_mut(length) {
                            *place = byte;
                        }
                        length = length.saturating_add(1);
                    }
                }
                Ok(_) => return Err("the question was ended with a key; nothing was written"),
                Err(_) => return Err("no line was typed in ten minutes; nothing was written"),
            }
        }
        if line.get(..length).is_some_and(|typed| consent.given(typed)) {
            println!("nvz: erasing: leave the computer on until it says safe to power off");
            return Ok(());
        }
        println!("nvz: that is not the line; nothing was written");
    }
    Err("the line was not typed; nothing was written")
}

/// Makes an empty volume in the window, which was just read back as zeros, and
/// opens it to see that it is one. As the file service makes one
/// (`user/src/bin/files.rs`), but for the time, which nothing here knows.
#[inline(never)]
pub fn make_volume(window: &mut Window<'_>, pool: [u8; 16]) -> Result<(), &'static str> {
    let stamp = Stamp { boot: pool, monotonic: clock(), wall: None };
    let options = FormatOptions { pool, name: "ram".into(), retention: Retention::DEFAULT, stamp };
    Fs::format(&mut *window, options).map(drop).map_err(|_| "the new volume could not be made; run this stick again")?;
    let (fs, how) = open_pool(&mut *window, None).map_err(|_| "the new volume does not open; run this stick again")?;
    if how != Opened::Existing {
        return Err("the new volume opens, and not as it should");
    }
    println!("nvz: a new, empty Nacre volume of format version {VERSION} was made and opened: {} blocks of {BLOCK} bytes", fs.info().blocks);
    Ok(())
}
