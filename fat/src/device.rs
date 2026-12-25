//! What a volume is read from and written to.

/// The most bytes one [`Device::read`] or [`Device::write`] is asked to move:
/// one command of a stick (`docs/design-usb.md` 6.2). A device that moves
/// less at once splits the call itself.
pub const MAX_TRANSFER: usize = 64 * 1024;

/// A device did not do what was asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault;

/// A block device, or a range of one.
pub trait Device {
    /// Bytes in a block: 512, 1024, 2048 or 4096.
    fn block_bytes(&self) -> usize;
    /// How many blocks there are.
    fn blocks(&self) -> u64;
    /// Reads whole blocks from `block` on, as many as `into` holds.
    fn read(&mut self, block: u64, into: &mut [u8]) -> Result<(), Fault>;
    /// Writes whole blocks from `block` on. They may stay in a cache, and be
    /// written later in any order, until [`Device::flush`] returns.
    fn write(&mut self, block: u64, from: &[u8]) -> Result<(), Fault>;
    /// Returns when everything written before is on the medium.
    fn flush(&mut self) -> Result<(), Fault>;
}

impl<D: Device + ?Sized> Device for &mut D {
    fn block_bytes(&self) -> usize {
        (**self).block_bytes()
    }
    fn blocks(&self) -> u64 {
        (**self).blocks()
    }
    fn read(&mut self, block: u64, into: &mut [u8]) -> Result<(), Fault> {
        (**self).read(block, into)
    }
    fn write(&mut self, block: u64, from: &[u8]) -> Result<(), Fault> {
        (**self).write(block, from)
    }
    fn flush(&mut self) -> Result<(), Fault> {
        (**self).flush()
    }
}
