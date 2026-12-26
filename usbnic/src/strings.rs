//! The two string descriptors an adapter's start reads (`USB2` 9.6.7).

/// The descriptor type of a string.
const STRING: u8 = 3;

/// The descriptor's bytes after its two-byte head: as many as `bLength` says,
/// if that many arrived.
fn body(bytes: &[u8]) -> Option<&[u8]> {
    let length = usize::from(*bytes.first()?);
    if bytes.get(1) != Some(&STRING) {
        return None;
    }
    bytes.get(2..length)
}

/// The first language the device has strings in, from string 0.
pub fn language(bytes: &[u8]) -> Option<u16> {
    let body = body(bytes)?;
    Some(u16::from_le_bytes([*body.first()?, *body.get(1)?]))
}

/// The MAC address from the string that `iMACAddress` names: twelve UTF-16
/// hex digits, the first byte first (`ECM` 5.4). Lower case is taken as well,
/// though the document has upper case. An address of zeros or of a group
/// (bit 0 of the first byte) is no station's and is refused.
pub fn mac(bytes: &[u8]) -> Option<[u8; 6]> {
    let body = body(bytes)?;
    if body.len() != 24 {
        return None;
    }
    let mut mac = [0u8; 6];
    for (number, unit) in body.chunks_exact(2).enumerate() {
        if unit[1] != 0 {
            return None;
        }
        let digit = char::from(unit[0]).to_digit(16)?;
        mac[number / 2] = mac[number / 2] << 4 | digit as u8;
    }
    (mac != [0; 6] && mac[0] & 1 == 0).then_some(mac)
}
