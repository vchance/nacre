//! The block device the store is driven through, and three of them for the
//! host: memory, memory that records and injects faults, and a file.
//!
//! The contract is `docs/filesystem.md` section 4.3, made synchronous: a call
//! that returns is a request that completed. The store relies on nothing else.
//! In particular it never needs two writes to reach the device in order: the
//! only ordering it uses is "everything written before a completed `flush`
//! is durable", and a write with `fua` is durable when it returns. Between two
//! flushes it never writes the same block twice, so a device may keep any
//! subset of those writes, whole or torn, in any order (`FaultDevice` holds it
//! to that).

use alloc::collections::BTreeSet;
use alloc::vec;
use alloc::vec::Vec;

/// Bytes in a block: the unit of every address.
pub const BLOCK: usize = 4096;
/// Bytes in a sector: the smallest unit a write can tear at.
pub const SECTOR: usize = 512;

/// The most extents one `write_many` or `read_many` carries (the block
/// service's `nacre_blk::MAX_EXTENTS`; `files` asserts they agree).
pub const BATCH_EXTENTS: usize = 64;
/// The default for [`BlockDevice::batch_bytes`]: 512 KiB, the session buffer
/// of the block service less its list page, rounded.
pub const BATCH_BYTES: usize = 508 << 10;

/// What a device says about itself (the `INFO` answer of the block service,
/// as far as the core uses it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Size in blocks.
    pub blocks: u64,
    /// The unit a power cut may tear a write at, in bytes. Reported, not
    /// relied on.
    pub atomic_bytes: u32,
    /// The device has a volatile write cache.
    pub volatile_cache: bool,
    /// `flush` works.
    pub flush: bool,
    /// A write with `fua` is durable when it returns.
    pub fua: bool,
    /// Writes are refused.
    pub read_only: bool,
}

/// Why a request failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceError {
    /// The medium failed at this block.
    Medium(u64),
    /// The request did not complete in time.
    Timeout,
    /// The device is gone.
    Gone,
    /// The request leaves the device or is not whole blocks.
    Range,
    /// The device takes no writes.
    ReadOnly,
}

/// A device of numbered 4096-byte blocks.
pub trait BlockDevice {
    /// What the device is.
    fn info(&self) -> DeviceInfo;
    /// Reads whole blocks starting at `block`.
    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError>;
    /// Writes whole blocks starting at `block`. With `fua` (only if the
    /// device has it) the data is durable on return.
    fn write(&mut self, block: u64, data: &[u8], fua: bool) -> Result<(), DeviceError>;
    /// Makes every write that has returned durable.
    fn flush(&mut self) -> Result<(), DeviceError>;
    /// Writes several extents of whole blocks, each `(first block, data)`, in
    /// one request where the device can. The extents are pairwise disjoint (the
    /// store asserts it before it asks). They may reach the device in any order
    /// and, if the call fails, any subset of them has: the call is one write
    /// request to the store's rules, a request whose effect is unknown until a
    /// completed `flush`, and a failure is a failed write, never a partial
    /// success. With `fua`, as for `write`.
    fn write_many(&mut self, extents: &[(u64, &[u8])], fua: bool) -> Result<(), DeviceError> {
        for (block, data) in extents {
            self.write(*block, data, fua)?;
        }
        Ok(())
    }
    /// Reads several extents of whole blocks, each `(first block, buffer)`. On
    /// failure, what the buffers hold is unspecified.
    fn read_many(&mut self, extents: &mut [(u64, &mut [u8])]) -> Result<(), DeviceError> {
        for (block, buffer) in extents.iter_mut() {
            self.read(*block, buffer)?;
        }
        Ok(())
    }
    /// What one request of the device holds: how many bytes of writes the store
    /// holds back before it hands them to [`BlockDevice::write_many`], and the
    /// most it asks [`BlockDevice::read_many`] for at once.
    fn batch_bytes(&self) -> usize {
        BATCH_BYTES
    }
    /// The device's driver is gone and may be replaced (`docs/restart-w2.md`):
    /// a failure of the pool that follows is not the pool's own, and the
    /// service waits for a new device instead of opening the pool again on this
    /// one. Never for a medium error or a device that retired itself.
    fn lost(&self) -> bool {
        false
    }
    /// Where the device begins on its drive, in bytes, if it is a partition
    /// and that is known. Only said to people.
    fn place(&self) -> Option<u64> {
        None
    }
}

impl<D: BlockDevice + ?Sized> BlockDevice for &mut D {
    fn info(&self) -> DeviceInfo {
        (**self).info()
    }
    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        (**self).read(block, buffer)
    }
    fn write(&mut self, block: u64, data: &[u8], fua: bool) -> Result<(), DeviceError> {
        (**self).write(block, data, fua)
    }
    fn flush(&mut self) -> Result<(), DeviceError> {
        (**self).flush()
    }
    fn write_many(&mut self, extents: &[(u64, &[u8])], fua: bool) -> Result<(), DeviceError> {
        (**self).write_many(extents, fua)
    }
    fn read_many(&mut self, extents: &mut [(u64, &mut [u8])]) -> Result<(), DeviceError> {
        (**self).read_many(extents)
    }
    fn batch_bytes(&self) -> usize {
        (**self).batch_bytes()
    }
    fn lost(&self) -> bool {
        (**self).lost()
    }
}

fn span(blocks: u64, block: u64, length: usize) -> Result<core::ops::Range<usize>, DeviceError> {
    if length % BLOCK != 0 {
        return Err(DeviceError::Range);
    }
    let count = (length / BLOCK) as u64;
    let end = block.checked_add(count).ok_or(DeviceError::Range)?;
    if end > blocks {
        return Err(DeviceError::Range);
    }
    Ok(block as usize * BLOCK..end as usize * BLOCK)
}

/// Counts of what a device was asked to do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeviceCounts {
    /// Read requests.
    pub reads: u64,
    /// Write requests.
    pub writes: u64,
    /// Flush requests.
    pub flushes: u64,
    /// Bytes read.
    pub bytes_read: u64,
    /// Bytes written.
    pub bytes_written: u64,
}

/// A device in memory. Nothing is ever lost.
#[derive(Clone)]
pub struct MemDevice {
    image: Vec<u8>,
    info: DeviceInfo,
    /// What it was asked to do.
    pub counts: DeviceCounts,
}

impl MemDevice {
    /// A zeroed device of `blocks` blocks.
    pub fn new(blocks: u64) -> Self {
        Self::from_image(vec![0; blocks as usize * BLOCK])
    }

    /// A device holding `image`, cut to whole blocks.
    pub fn from_image(mut image: Vec<u8>) -> Self {
        image.truncate(image.len() / BLOCK * BLOCK);
        let info = DeviceInfo {
            blocks: (image.len() / BLOCK) as u64,
            atomic_bytes: SECTOR as u32,
            volatile_cache: true,
            flush: true,
            fua: true,
            read_only: false,
        };
        Self {
            image,
            info,
            counts: DeviceCounts::default(),
        }
    }

    /// The same device, refusing writes.
    pub fn read_only(mut self) -> Self {
        self.info.read_only = true;
        self
    }

    /// The bytes.
    pub fn image(&self) -> &[u8] {
        &self.image
    }

    /// The bytes, to damage them.
    pub fn image_mut(&mut self) -> &mut [u8] {
        &mut self.image
    }

    /// The bytes, taken.
    pub fn into_image(self) -> Vec<u8> {
        self.image
    }
}

impl BlockDevice for MemDevice {
    fn info(&self) -> DeviceInfo {
        self.info
    }

    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        let range = span(self.info.blocks, block, buffer.len())?;
        buffer.copy_from_slice(&self.image[range]);
        self.counts.reads += 1;
        self.counts.bytes_read += buffer.len() as u64;
        Ok(())
    }

    fn write(&mut self, block: u64, data: &[u8], _fua: bool) -> Result<(), DeviceError> {
        if self.info.read_only {
            return Err(DeviceError::ReadOnly);
        }
        let range = span(self.info.blocks, block, data.len())?;
        self.image[range].copy_from_slice(data);
        self.counts.writes += 1;
        self.counts.bytes_written += data.len() as u64;
        Ok(())
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        self.counts.flushes += 1;
        Ok(())
    }
}

/// One request a `FaultDevice` completed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// A write of whole blocks.
    Write {
        /// First block.
        block: u64,
        /// What was written.
        data: Vec<u8>,
        /// Whether it was forced to the medium.
        fua: bool,
    },
    /// A flush.
    Flush,
}

/// What a power cut did to one write that no flush had covered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fate {
    /// It reached the medium whole.
    Kept,
    /// It did not reach the medium.
    Lost,
    /// Its first sectors reached the medium; the rest hold what was there.
    Prefix(usize),
    /// Its last sectors reached the medium; the rest hold what was there.
    Suffix(usize),
    /// Each sector holds the old bytes, the new bytes or noise, by this seed.
    Mixed(u64),
}

/// A device in memory that records every request, can be told to fail, and
/// checks the store's side of the contract. Its log, replayed up to any point
/// with any fate for the writes no flush covered, gives every disk a power
/// cut could have left (`crash_image`).
#[derive(Clone)]
pub struct FaultDevice {
    base: Vec<u8>,
    image: Vec<u8>,
    info: DeviceInfo,
    log: Vec<Event>,
    unflushed: BTreeSet<u64>,
    /// Writes to a block already written since the last flush: the store must
    /// never make one.
    pub overlaps: u64,
    /// What it was asked to do.
    pub counts: DeviceCounts,
    /// Requests of each kind still to succeed before every later one of that
    /// kind fails: a device that stops.
    pub fail_writes_after: Option<u64>,
    /// As `fail_writes_after`, for flushes.
    pub fail_flushes_after: Option<u64>,
    /// As `fail_writes_after`, for reads.
    pub fail_reads_after: Option<u64>,
    /// Reads to fail, one each, after which reads succeed again. Unlike
    /// `fail_reads_after`, the device recovers.
    pub fail_reads: u64,
    /// In which order the extents of a `write_many` reach the log.
    pub batch_order: BatchOrder,
    /// `write_many` calls, and the extents they carried.
    pub batches: (u64, u64),
}

/// The order a batch's extents complete in, which a device is free to choose
/// (`BlockDevice::write_many`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchOrder {
    /// As given.
    InOrder,
    /// Last first.
    Reversed,
    /// Starting at the extent this many places along, wrapping.
    Rotated(usize),
    /// By this seed.
    Shuffled(u64),
}

impl BatchOrder {
    /// The indices `0..n` in this order.
    pub fn of(self, n: usize) -> Vec<usize> {
        let mut order: Vec<usize> = (0..n).collect();
        match self {
            BatchOrder::InOrder => {}
            BatchOrder::Reversed => order.reverse(),
            BatchOrder::Rotated(by) => {
                if n > 0 {
                    order.rotate_left(by % n);
                }
            }
            BatchOrder::Shuffled(seed) => {
                let mut state = seed;
                for i in (1..n).rev() {
                    order.swap(i, (noise(&mut state) % (i as u64 + 1)) as usize);
                }
            }
        }
        order
    }
}

impl FaultDevice {
    /// A zeroed device.
    pub fn new(blocks: u64) -> Self {
        Self::from_image(vec![0; blocks as usize * BLOCK])
    }

    /// A device that holds `image` durably.
    pub fn from_image(image: Vec<u8>) -> Self {
        let inner = MemDevice::from_image(image);
        Self {
            base: inner.image.clone(),
            info: inner.info,
            image: inner.image,
            log: Vec::new(),
            unflushed: BTreeSet::new(),
            overlaps: 0,
            counts: DeviceCounts::default(),
            fail_writes_after: None,
            fail_flushes_after: None,
            fail_reads_after: None,
            fail_reads: 0,
            batch_order: BatchOrder::InOrder,
            batches: (0, 0),
        }
    }

    /// The same device, completing each batch's extents in `order`.
    pub fn with_batch_order(mut self, order: BatchOrder) -> Self {
        self.batch_order = order;
        self
    }

    /// The same device, with or without `FUA`.
    pub fn with_fua(mut self, fua: bool) -> Self {
        self.info.fua = fua;
        self
    }

    /// What the device held before the first logged request.
    pub fn base(&self) -> &[u8] {
        &self.base
    }

    /// Every write and flush that completed, in order.
    pub fn log(&self) -> &[Event] {
        &self.log
    }

    /// What a reader sees now.
    pub fn image(&self) -> &[u8] {
        &self.image
    }

    /// What a reader sees now, to damage it.
    pub fn image_mut(&mut self) -> &mut [u8] {
        &mut self.image
    }

    fn spend(budget: &mut Option<u64>) -> Result<(), DeviceError> {
        match budget {
            Some(0) => Err(DeviceError::Gone),
            Some(left) => {
                *left -= 1;
                Ok(())
            }
            None => Ok(()),
        }
    }
}

impl BlockDevice for FaultDevice {
    fn info(&self) -> DeviceInfo {
        self.info
    }

    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        let range = span(self.info.blocks, block, buffer.len())?;
        if self.fail_reads > 0 {
            self.fail_reads -= 1;
            return Err(DeviceError::Gone);
        }
        Self::spend(&mut self.fail_reads_after)?;
        buffer.copy_from_slice(&self.image[range]);
        self.counts.reads += 1;
        self.counts.bytes_read += buffer.len() as u64;
        Ok(())
    }

    fn write(&mut self, block: u64, data: &[u8], fua: bool) -> Result<(), DeviceError> {
        if self.info.read_only {
            return Err(DeviceError::ReadOnly);
        }
        let range = span(self.info.blocks, block, data.len())?;
        Self::spend(&mut self.fail_writes_after)?;
        for b in block..block + (data.len() / BLOCK) as u64 {
            if !self.unflushed.insert(b) {
                self.overlaps += 1;
            }
        }
        self.image[range].copy_from_slice(data);
        self.counts.writes += 1;
        self.counts.bytes_written += data.len() as u64;
        self.log.push(Event::Write {
            block,
            data: data.to_vec(),
            fua: fua && self.info.fua,
        });
        Ok(())
    }

    fn write_many(&mut self, extents: &[(u64, &[u8])], fua: bool) -> Result<(), DeviceError> {
        self.batches.0 += 1;
        self.batches.1 += extents.len() as u64;
        // Each extent is a write of its own to the log, in the order the device
        // chose; a failure part of the way leaves the ones before it.
        for at in self.batch_order.of(extents.len()) {
            let (block, data) = extents[at];
            self.write(block, data, fua)?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        Self::spend(&mut self.fail_flushes_after)?;
        self.unflushed.clear();
        self.counts.flushes += 1;
        self.log.push(Event::Flush);
        Ok(())
    }
}

/// The writes among the first `upto` requests of `log` that a power cut at
/// that moment may have lost: those no later flush covered and that were not
/// forced. Indices into `log`.
pub fn unflushed(log: &[Event], upto: usize) -> Vec<usize> {
    let upto = upto.min(log.len());
    let covered = log[..upto]
        .iter()
        .rposition(|event| *event == Event::Flush)
        .map_or(0, |at| at + 1);
    (covered..upto)
        .filter(|&at| matches!(log[at], Event::Write { fua: false, .. }))
        .collect()
}

fn noise(state: &mut u64) -> u64 {
    // splitmix64
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn apply(image: &mut [u8], block: u64, data: &[u8], fate: Fate) {
    let start = block as usize * BLOCK;
    let Some(target) = image.get_mut(start..start + data.len()) else {
        return;
    };
    let sectors = data.len() / SECTOR;
    match fate {
        Fate::Kept => target.copy_from_slice(data),
        Fate::Lost => {}
        Fate::Prefix(count) => {
            let bytes = count.min(sectors) * SECTOR;
            target[..bytes].copy_from_slice(&data[..bytes]);
        }
        Fate::Suffix(count) => {
            let bytes = (sectors - count.min(sectors)) * SECTOR;
            target[bytes..].copy_from_slice(&data[bytes..]);
        }
        Fate::Mixed(seed) => {
            let mut state = seed;
            for sector in 0..sectors {
                let range = sector * SECTOR..(sector + 1) * SECTOR;
                match noise(&mut state) % 3 {
                    0 => {}
                    1 => target[range.clone()].copy_from_slice(&data[range]),
                    _ => {
                        for byte in &mut target[range] {
                            *byte = noise(&mut state) as u8;
                        }
                    }
                }
            }
        }
    }
}

/// The disk a power cut leaves after the first `upto` requests of `log`
/// completed, starting from `base`. `fate` is asked about every write that no
/// flush covered (see `unflushed`) and, if request `upto` is a write, about
/// that one too: it was in flight.
pub fn crash_image(base: &[u8], log: &[Event], upto: usize, fate: &mut dyn FnMut(usize) -> Fate) -> Vec<u8> {
    let upto = upto.min(log.len());
    let mut image = base.to_vec();
    let pending = unflushed(log, upto);
    for (at, event) in log[..upto].iter().enumerate() {
        if let Event::Write { block, data, .. } = event {
            let how = if pending.binary_search(&at).is_ok() { fate(at) } else { Fate::Kept };
            apply(&mut image, *block, data, how);
        }
    }
    if let Some(Event::Write { block, data, .. }) = log.get(upto) {
        apply(&mut image, *block, data, fate(upto));
    }
    image
}

/// A device in a file of the host.
#[cfg(feature = "std")]
pub struct FileDevice {
    file: std::fs::File,
    /// Bytes from the start of the file to the device's block 0.
    offset: u64,
    blocks: u64,
    read_only: bool,
    /// A raw character device (a raw disk of macOS), which does not take a flush of the file.
    raw: bool,
}

/// Whether a failed flush only says that a raw disk does not take the call
/// (`ENOTTY`, or `ENOTSUP`): that passes. Any other error, an I/O error or a
/// disk that is gone, does not.
#[cfg(feature = "std")]
pub fn flush_not_taken(raw: bool, error: &std::io::Error) -> bool {
    raw && matches!(error.raw_os_error(), Some(25) | Some(45))
}

/// Whether `file` is a character device.
#[cfg(feature = "std")]
fn is_raw(file: &std::fs::File) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        file.metadata().is_ok_and(|m| m.file_type().is_char_device())
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        false
    }
}

#[cfg(feature = "std")]
impl FileDevice {
    /// Opens an image file. Its size, cut to whole blocks, is the device.
    pub fn open(path: &std::path::Path, read_only: bool) -> std::io::Result<Self> {
        let file = std::fs::OpenOptions::new().read(true).write(!read_only).open(path)?;
        let blocks = file.metadata()?.len() / BLOCK as u64;
        let raw = is_raw(&file);
        Ok(Self { file, offset: 0, blocks, read_only, raw })
    }

    /// Makes (or cuts to nothing and remakes) an image file of `blocks` zeroed
    /// blocks.
    pub fn create(path: &std::path::Path, blocks: u64) -> std::io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        file.set_len(blocks * BLOCK as u64)?;
        Ok(Self {
            raw: is_raw(&file),
            file,
            offset: 0,
            blocks,
            read_only: false,
        })
    }

    /// `blocks` blocks of an open file, from `offset` bytes on: a partition of
    /// a disk, or a pool inside an image. The window is where blocks 0 to
    /// `blocks - 1` are; nothing outside it is read or written.
    pub fn window(file: std::fs::File, offset: u64, blocks: u64, read_only: bool) -> Self {
        let raw = is_raw(&file);
        Self { file, offset, blocks, read_only, raw }
    }
}

#[cfg(feature = "std")]
impl BlockDevice for FileDevice {
    fn info(&self) -> DeviceInfo {
        DeviceInfo {
            blocks: self.blocks,
            atomic_bytes: SECTOR as u32,
            volatile_cache: true,
            flush: true,
            fua: false,
            read_only: self.read_only,
        }
    }

    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        use std::io::{Read, Seek, SeekFrom};
        span(self.blocks, block, buffer.len())?;
        self.file
            .seek(SeekFrom::Start(self.offset + block * BLOCK as u64))
            .and_then(|_| self.file.read_exact(buffer))
            .map_err(|_| DeviceError::Medium(block))
    }

    fn write(&mut self, block: u64, data: &[u8], _fua: bool) -> Result<(), DeviceError> {
        use std::io::{Seek, SeekFrom, Write};
        if self.read_only {
            return Err(DeviceError::ReadOnly);
        }
        span(self.blocks, block, data.len())?;
        self.file
            .seek(SeekFrom::Start(self.offset + block * BLOCK as u64))
            .and_then(|_| self.file.write_all(data))
            .map_err(|_| DeviceError::Medium(block))
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        match self.file.sync_data() {
            Ok(()) => Ok(()),
            // A raw disk does not take the call; what is read from it is from the disk.
            Err(e) if flush_not_taken(self.raw, &e) => Ok(()),
            Err(_) => Err(DeviceError::Gone),
        }
    }
}
