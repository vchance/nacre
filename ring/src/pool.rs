//! Buffer pools: memory both sides map, separate from the rings. A descriptor
//! names (pool, offset, length); the name is checked against the pool's size
//! after the descriptor has been copied out, so the peer cannot change it
//! between the check and the use.
//!
//! There is one pool, number 0, for now. The checks already take the pool
//! number, so a second pool changes only where this looks the region up.

use crate::{Descriptor, ProtocolError, Region};

pub struct Pool {
    region: Region,
}

/// Bytes handed to a sink at a time when streaming.
const CHUNK: usize = 64;

impl Pool {
    pub fn new(region: Region) -> Pool {
        Pool { region }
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
        if d.pool != 0 || end > self.region.len() {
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
