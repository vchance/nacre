//! Checked reads and writes at offsets. The only place that touches slices.

use crate::Error;

pub fn u8_at(data: &[u8], at: usize) -> Result<u8, Error> {
    data.get(at).copied().ok_or(Error::Truncated)
}

pub fn u16_at(data: &[u8], at: usize) -> Result<u16, Error> {
    let end = at.checked_add(2).ok_or(Error::Truncated)?;
    match data.get(at..end) {
        Some(&[a, b]) => Ok(u16::from_be_bytes([a, b])),
        _ => Err(Error::Truncated),
    }
}

pub fn array_at<const N: usize>(data: &[u8], at: usize) -> Result<[u8; N], Error> {
    let end = at.checked_add(N).ok_or(Error::Truncated)?;
    data.get(at..end).and_then(|s| s.try_into().ok()).ok_or(Error::Truncated)
}

pub fn slice(data: &[u8], from: usize, to: usize) -> Result<&[u8], Error> {
    data.get(from..to).ok_or(Error::Truncated)
}

pub fn put(buf: &mut [u8], at: usize, bytes: &[u8]) -> Result<(), Error> {
    let end = at.checked_add(bytes.len()).ok_or(Error::BufferTooSmall)?;
    buf.get_mut(at..end).ok_or(Error::BufferTooSmall)?.copy_from_slice(bytes);
    Ok(())
}

pub fn put_u16(buf: &mut [u8], at: usize, value: u16) -> Result<(), Error> {
    put(buf, at, &value.to_be_bytes())
}

pub fn put_u8(buf: &mut [u8], at: usize, value: u8) -> Result<(), Error> {
    put(buf, at, &[value])
}
