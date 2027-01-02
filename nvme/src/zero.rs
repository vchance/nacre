//! The one-time zeroing of the window (`docs/design-nvme.md` decision 5 and
//! section 15), for the `nvme-zero` stick: write zeros over every block of the
//! window in commands of at most the controller's largest transfer, through
//! [`Controller::write`] (so the gate judges every command), flush, read all
//! of it back and check it is zero.
//!
//! It never starts when the window already holds a Pearl pool: a label at
//! either end of it ([`holds_label`]) refuses it, so a formatted pool is not
//! wiped by the wrong stick. Zeroing again an already zero window is harmless,
//! so no flag is kept. Nor does it start by booting alone: a person types the
//! line that [`Consent`] names.

use crate::controller::{Controller, Error as DriveError, Hw};
use crate::gate::Gate;

/// What the driver's buffer must do. It is the DMA memory the commands use.
pub trait Buffer {
    /// Where the controller reaches the buffer.
    fn iova(&self) -> u64;
    /// How many bytes it holds.
    fn bytes(&self) -> u64;
    /// Makes its first `bytes` bytes zero.
    fn zero(&mut self, bytes: u64);
    /// Makes its first `bytes` bytes [`PATTERN`], before a read, so that a
    /// read that transfers nothing leaves bytes that are not zero.
    fn fill(&mut self, bytes: u64);
    /// Whether its first `bytes` bytes, as the last read left them, are zero.
    fn is_zero(&mut self, bytes: u64) -> bool;
}

/// What the buffer holds before each read-back: not zero.
pub const PATTERN: u8 = 0xa5;

/// Why the window was not zeroed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The drive or the gate failed a command.
    Drive(DriveError),
    /// The read-back found a byte that is not zero, in the chunk starting here.
    NotZero(u64),
    /// The buffer or the transfer size cannot hold one block.
    Chunk,
    /// The build has no gate.
    NoGate,
}

impl From<DriveError> for Error {
    fn from(error: DriveError) -> Self {
        Error::Drive(error)
    }
}

/// Whether a block of the window starts a Pearl label (`magic` is the label's
/// first eight bytes).
pub fn holds_label(block: &[u8], magic: &[u8; 8]) -> bool {
    block.get(..8).is_some_and(|start| start == magic)
}

/// What the label of a volume from before format version 3 starts with. Nothing
/// reads such a volume any more: it is known here only so that the person who
/// is asked can be told what the window holds.
pub const EARLIER_MAGIC: [u8; 8] = *b"NacreFS\0";

/// A number of bytes as the question shows it: GiB or MiB with one decimal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size(pub u64);

impl core::fmt::Display for Size {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let (unit, name) = if self.0 >= 1 << 30 { (1u128 << 30, "GiB") } else { (1u128 << 20, "MiB") };
        let tenths = (u128::from(self.0) * 10 + unit / 2) / unit;
        write!(f, "{}.{} {name}", tenths / 10, tenths % 10)
    }
}

/// The line that lets the window be erased: its size as shown, and `ERASE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Consent(pub Size);

impl core::fmt::Display for Consent {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{} ERASE", self.0)
    }
}

impl Consent {
    /// Whether `typed`, a line without its end, is exactly this one: no blank
    /// more, no letter in another case.
    pub fn given(&self, typed: &[u8]) -> bool {
        struct Rest<'a>(&'a [u8]);
        impl core::fmt::Write for Rest<'_> {
            fn write_str(&mut self, s: &str) -> core::fmt::Result {
                self.0 = self.0.strip_prefix(s.as_bytes()).ok_or(core::fmt::Error)?;
                Ok(())
            }
        }
        let mut rest = Rest(typed);
        core::fmt::Write::write_fmt(&mut rest, format_args!("{self}")).is_ok() && rest.0.is_empty()
    }
}

/// The chunks of a window: `(lba, blocks)`, each at most `chunk` blocks, in
/// order, covering exactly `first .. first + count`.
pub fn chunks(first: u64, count: u64, chunk: u64) -> impl Iterator<Item = (u64, u64)> {
    let chunk = chunk.max(1);
    let mut done = 0;
    core::iter::from_fn(move || {
        (done < count).then(|| {
            let blocks = chunk.min(count - done);
            let at = first + done;
            done += blocks;
            (at, blocks)
        })
    })
}

/// Zeroes the window, flushes, and reads it back. `max_transfer` is the
/// controller's largest transfer in bytes. `progress` is told how many blocks
/// are done of how many, once per phase step, `phase` being "zeroed" or
/// "verified".
pub fn zero_window<H: Hw>(
    controller: &mut Controller<H>,
    window: &Gate,
    buffer: &mut impl Buffer,
    max_transfer: u64,
    progress: &mut impl FnMut(&'static str, u64, u64),
) -> Result<(), Error> {
    #[cfg(feature = "write")]
    {
        let block = u64::from(window.block_bytes);
        let blocks_per = max_transfer.min(buffer.bytes()) / block;
        if blocks_per == 0 || window.count == 0 {
            return Err(Error::Chunk);
        }
        if !controller.has_gate() {
            return Err(Error::NoGate);
        }
        buffer.zero(blocks_per * block);
        let mut done = 0;
        for (lba, blocks) in chunks(window.first, window.count, blocks_per) {
            controller.write(lba, blocks * block, buffer.iova())?;
            done += blocks;
            progress("zeroed", done, window.count);
        }
        controller.flush()?;
        let mut done = 0;
        for (lba, blocks) in chunks(window.first, window.count, blocks_per) {
            buffer.fill(blocks * block);
            controller.read(lba, blocks * block, buffer.iova())?;
            if !buffer.is_zero(blocks * block) {
                return Err(Error::NotZero(lba));
            }
            done += blocks;
            progress("verified", done, window.count);
        }
        Ok(())
    }
    #[cfg(not(feature = "write"))]
    {
        let _ = (controller, window, buffer, max_transfer, progress);
        Err(Error::NoGate)
    }
}

#[cfg(all(test, feature = "write"))]
mod tests {
    extern crate alloc;
    use alloc::vec::Vec;

    use super::*;
    use crate::controller::disable;
    use crate::fake::Fake;

    const IOVA: u64 = 0x1000_0000;

    fn gate(first: u64, count: u64) -> Gate {
        let mut serial = [b' '; 20];
        serial[..4].copy_from_slice(b"FAKE");
        Gate { serial, nsid: 1, block_bytes: 512, first, count }
    }

    struct Pool {
        /// What `is_zero` answers, one per call; true after that.
        answers: Vec<bool>,
        zeroed: u64,
        checked: u64,
        bytes: u64,
        /// What the buffer holds.
        memory: Vec<u8>,
        /// Whether a read lands zeros in the buffer, as a drive's does. The
        /// fake controller's reads transfer nothing.
        reads_land: bool,
    }

    impl Pool {
        fn new(bytes: u64) -> Pool {
            Pool { answers: Vec::new(), zeroed: 0, checked: 0, bytes, memory: alloc::vec![PATTERN; bytes as usize], reads_land: true }
        }
    }

    impl Buffer for Pool {
        fn iova(&self) -> u64 {
            0x2000_0000
        }
        fn bytes(&self) -> u64 {
            self.bytes
        }
        fn zero(&mut self, bytes: u64) {
            self.zeroed = bytes;
            self.memory[..bytes as usize].fill(0);
        }
        fn fill(&mut self, bytes: u64) {
            self.memory[..bytes as usize].fill(PATTERN);
        }
        fn is_zero(&mut self, bytes: u64) -> bool {
            self.checked += bytes;
            if self.reads_land {
                self.memory[..bytes as usize].fill(0);
            }
            let zero = self.memory[..bytes as usize].iter().all(|&b| b == 0);
            if self.answers.is_empty() { zero } else { self.answers.remove(0) }
        }
    }

    fn drive(fake: Fake, window: Gate) -> Controller<Fake> {
        let mut fake = fake;
        let cold = disable(&mut fake).unwrap();
        Controller::start(fake, cold, IOVA, Some(window)).unwrap().0
    }

    #[test]
    fn chunks_cover_the_window_exactly() {
        for (first, count, chunk) in [(100, 50, 64), (100, 64, 64), (100, 65, 64), (1, 1, 1), (7, 1000, 3), (5, 10, 0)] {
            let all: Vec<_> = chunks(first, count, chunk).collect();
            let mut at = first;
            for &(lba, blocks) in &all {
                assert_eq!(lba, at);
                assert!(blocks >= 1 && blocks <= chunk.max(1));
                at += blocks;
            }
            assert_eq!(at, first + count);
        }
        assert_eq!(chunks(5, 0, 8).count(), 0);
    }

    #[test]
    fn it_writes_the_window_flushes_and_reads_it_back() {
        // MDTS of the fake is 8 pages: 64 blocks.
        let window = gate(100, 150);
        let mut c = drive(Fake::new(), window);
        c.hw().io.clear();
        let mut pool = Pool::new(1 << 20);
        let mut steps = Vec::new();
        zero_window(&mut c, &window, &mut pool, 8 * 4096, &mut |p, d, t| steps.push((p, d, t))).unwrap();
        assert_eq!(
            c.hw().io,
            [
                (1, 100, 64), (1, 164, 64), (1, 228, 22), (0, 0, 1),
                (2, 100, 64), (2, 164, 64), (2, 228, 22),
            ]
        );
        assert_eq!(pool.zeroed, 64 * 512);
        assert_eq!(pool.checked, 150 * 512);
        assert_eq!(steps.first(), Some(&("zeroed", 64, 150)));
        assert_eq!(steps.last(), Some(&("verified", 150, 150)));
    }

    #[test]
    fn a_buffer_smaller_than_the_transfer_sets_the_chunk() {
        let window = gate(100, 40);
        let mut c = drive(Fake::new(), window);
        c.hw().io.clear();
        let mut pool = Pool::new(16 * 512);
        zero_window(&mut c, &window, &mut pool, 8 * 4096, &mut |_, _, _| {}).unwrap();
        let writes: Vec<_> = c.hw().io.iter().filter(|e| e.0 == 1).map(|e| (e.1, e.2)).collect();
        assert_eq!(writes, [(100, 16), (116, 16), (132, 8)]);
        let mut tiny = Pool::new(100);
        assert_eq!(zero_window(&mut c, &window, &mut tiny, 8 * 4096, &mut |_, _, _| {}), Err(Error::Chunk));
    }

    #[test]
    fn reads_that_transfer_nothing_do_not_verify() {
        // The buffer was zeroed for the writes; a read that lands nothing
        // must not pass for a window that is zero.
        let window = gate(100, 150);
        let mut c = drive(Fake::new(), window);
        let mut pool = Pool::new(1 << 20);
        pool.reads_land = false;
        assert_eq!(
            zero_window(&mut c, &window, &mut pool, 8 * 4096, &mut |_, _, _| {}),
            Err(Error::NotZero(100))
        );
    }

    #[test]
    fn a_byte_that_is_not_zero_on_the_way_back_is_an_error() {
        let window = gate(100, 150);
        let mut c = drive(Fake::new(), window);
        let mut pool = Pool::new(1 << 20);
        pool.answers = [true, false].to_vec();
        assert_eq!(
            zero_window(&mut c, &window, &mut pool, 8 * 4096, &mut |_, _, _| {}),
            Err(Error::NotZero(164))
        );
    }

    #[test]
    fn it_cannot_write_outside_the_window_the_gate_names() {
        // A window the driver is not built with: the gate refuses the first command.
        let built = gate(100, 50);
        let mut c = drive(Fake::new(), built);
        c.hw().io.clear();
        let wider = gate(90, 50);
        let mut pool = Pool::new(1 << 20);
        assert_eq!(
            zero_window(&mut c, &wider, &mut pool, 8 * 4096, &mut |_, _, _| {}),
            Err(Error::Drive(DriveError::Refused))
        );
        assert!(c.hw().io.is_empty());
        // And with no gate at all.
        c.withdraw_gate();
        assert_eq!(zero_window(&mut c, &built, &mut pool, 8 * 4096, &mut |_, _, _| {}), Err(Error::NoGate));
        assert!(c.hw().io.is_empty());
    }

    #[test]
    fn a_failed_write_stops_before_the_flush() {
        let window = gate(100, 150);
        let mut c = drive(Fake::new(), window);
        c.hw().io.clear();
        c.hw().status = 0x281;
        let mut pool = Pool::new(1 << 20);
        assert_eq!(
            zero_window(&mut c, &window, &mut pool, 8 * 4096, &mut |_, _, _| {}),
            Err(Error::Drive(DriveError::Status(0x281)))
        );
        assert_eq!(c.hw().io, [(1, 100, 64)]);
    }

    #[test]
    fn a_size_is_shown_with_one_decimal() {
        use alloc::string::ToString;
        // The laptop's partition, the tests' window, and what rounds.
        for (bytes, shown) in [
            (41_943_040 * 512, "20.0 GiB"),
            (65_536 * 512, "32.0 MiB"),
            (1 << 30, "1.0 GiB"),
            ((1 << 30) - 1, "1024.0 MiB"),
            (21_474_836_480 + 64 * 1_048_576, "20.1 GiB"),
            (0, "0.0 MiB"),
            (u64::MAX, "17179869184.0 GiB"),
        ] {
            assert_eq!(Size(bytes).to_string(), shown);
        }
    }

    #[test]
    fn only_the_whole_line_is_consent() {
        let asked = Consent(Size(20 << 30));
        assert!(asked.given(b"20.0 GiB ERASE"));
        for typed in [
            &b""[..],
            b"ERASE",
            b"yes",
            b"20.0 GiB",
            b"20.0 GiB ERAS",
            b"20.0 GiB erase",
            b"20.0 gib ERASE",
            b"20 GiB ERASE",
            b"20.1 GiB ERASE",
            b"120.0 GiB ERASE",
            b"20.0 GiB ERASE ",
            b" 20.0 GiB ERASE",
            b"20.0 GiB ERASEE",
            b"20.0 GiB ERASE\n",
            b"\xff\xfe",
        ] {
            assert!(!asked.given(typed), "{typed:?}");
        }
    }

    #[test]
    fn a_label_is_the_magic_at_the_start_of_a_block() {
        let magic = *b"PearlLB\0";
        let mut block = [0u8; 4096];
        assert!(!holds_label(&block, &magic));
        block[..8].copy_from_slice(&magic);
        assert!(holds_label(&block, &magic));
        block[7] = 1;
        assert!(!holds_label(&block, &magic));
        assert!(!holds_label(&block[..4], &magic));
    }
}
