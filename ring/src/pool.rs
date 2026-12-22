//! Buffer pools: memory both sides map, separate from the rings. A descriptor
//! names (pool, offset, length); the name is checked against the pool's size
//! after the descriptor has been copied out, so the peer cannot change it
//! between the check and the use.
//!
//! A [`Pool`] is one region and the number descriptors call it by. [`Pools`]
//! holds pools 0 and 1 and looks the region up by the descriptor's number.
//! The network driver's two pools differ in what the device may do to them
//! (it writes the receive pool and only reads the transmit pool), so they
//! are two memory objects (docs/design-network.md section 4.4).

use crate::{Descriptor, ProtocolError, Region};

pub struct Pool {
    number: u32,
    region: Region,
}

/// Pools a [`Pools`] can hold: numbers 0 and 1.
pub const POOLS: usize = 2;

/// Bytes handed to a sink at a time when streaming.
const CHUNK: usize = 64;

impl Pool {
    /// Pool number 0.
    pub fn new(region: Region) -> Pool {
        Pool { number: 0, region }
    }

    /// A pool that descriptors name `number`.
    pub fn numbered(number: u32, region: Region) -> Pool {
        Pool { number, region }
    }

    /// The number descriptors name this pool by.
    pub fn number(&self) -> u32 {
        self.number
    }

    pub fn len(&self) -> usize {
        self.region.len()
    }

    pub fn is_empty(&self) -> bool {
        self.region.is_empty()
    }

    /// Where the descriptor's buffer is, if it is entirely inside the pool.
    fn locate(&self, d: &Descriptor) -> Result<(usize, usize), ProtocolError> {
        let offset = usize::try_from(d.offset).map_err(|_| ProtocolError::Buffer)?;
        let length = usize::try_from(d.length).map_err(|_| ProtocolError::Buffer)?;
        let end = offset.checked_add(length).ok_or(ProtocolError::Buffer)?;
        if d.pool != self.number || end > self.region.len() {
            return Err(ProtocolError::Buffer);
        }
        Ok((offset, length))
    }

    /// Fills the buffer `bytes` at `offset`, for a descriptor to name.
    pub fn write(&self, offset: u64, bytes: &[u8]) -> Result<(), ProtocolError> {
        let offset = usize::try_from(offset).map_err(|_| ProtocolError::Buffer)?;
        self.region.write_bytes(offset, bytes).map_err(|error| match error {
            // A recovered fault is not a descriptor that names the wrong
            // bytes. A short region, or an offset that does not fit, is.
            ProtocolError::Lost => ProtocolError::Lost,
            _ => ProtocolError::Buffer,
        })
    }

    /// Copies the buffer into `out` and returns its length. Use this when the
    /// bytes will be parsed and acted on: the copy cannot change under you.
    pub fn copy_out(&self, d: &Descriptor, out: &mut [u8]) -> Result<usize, ProtocolError> {
        let (offset, length) = self.locate(d)?;
        let out = out.get_mut(..length).ok_or(ProtocolError::OutputTooSmall)?;
        self.region.read_bytes(offset, out)?;
        Ok(length)
    }

    /// Copy-free access, marked as such: hands the buffer to `sink` in chunks,
    /// each byte read exactly once, and returns its length. The peer may still
    /// be changing the buffer, so this is only for a consumer that forwards
    /// the bytes or treats them as opaque, never for one that looks at them
    /// and then acts on what it saw.
    pub fn stream_untrusted(
        &self,
        d: &Descriptor,
        mut sink: impl FnMut(&[u8]),
    ) -> Result<usize, ProtocolError> {
        let (offset, length) = self.locate(d)?;
        let mut chunk = [0; CHUNK];
        let mut done = 0;
        while done < length {
            let n = (length - done).min(CHUNK);
            // `done + n` is at most `length`, so this cannot fail; the checks
            // are there to keep that true if `locate` ever changes.
            let part = chunk.get_mut(..n).ok_or(ProtocolError::Buffer)?;
            self.region.read_bytes(offset + done, part)?;
            sink(part);
            done += n;
        }
        Ok(length)
    }
}

/// Pool 0 and pool 1, either of which may be missing. A descriptor naming a
/// pool that is not there, or any other number, is a [`ProtocolError::Buffer`],
/// the same as a buffer outside its pool.
pub struct Pools {
    pools: [Option<Pool>; POOLS],
}

impl Pools {
    /// Pools 0 and 1 over two regions, which must not overlap.
    pub fn new(zero: Option<Region>, one: Option<Region>) -> Pools {
        Pools {
            pools: [
                zero.map(|region| Pool::numbered(0, region)),
                one.map(|region| Pool::numbered(1, region)),
            ],
        }
    }

    /// The pool a descriptor names, if there is one.
    pub fn get(&self, number: u32) -> Result<&Pool, ProtocolError> {
        let index = usize::try_from(number).map_err(|_| ProtocolError::Buffer)?;
        self.pools
            .get(index)
            .and_then(Option::as_ref)
            .ok_or(ProtocolError::Buffer)
    }

    /// Fills pool `number` at `offset`.
    pub fn write(&self, number: u32, offset: u64, bytes: &[u8]) -> Result<(), ProtocolError> {
        self.get(number)?.write(offset, bytes)
    }

    /// [`Pool::copy_out`] in the pool the descriptor names.
    pub fn copy_out(&self, d: &Descriptor, out: &mut [u8]) -> Result<usize, ProtocolError> {
        self.get(d.pool)?.copy_out(d, out)
    }

    /// [`Pool::stream_untrusted`] in the pool the descriptor names.
    pub fn stream_untrusted(
        &self,
        d: &Descriptor,
        sink: impl FnMut(&[u8]),
    ) -> Result<usize, ProtocolError> {
        self.get(d.pool)?.stream_untrusted(d, sink)
    }
}
