//! A domain's name, for the kernel's log lines. No authority comes with it.

use core::fmt;

use abi::NAME_BYTES;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Name {
    bytes: [u8; NAME_BYTES],
    length: usize,
}

impl Name {
    /// The boot code's name for a domain, cut to `NAME_BYTES`.
    pub fn new(name: &str) -> Name {
        Name::from_words(abi::pack_name(name))
    }

    /// The name `DOMAIN_CREATE` was given (`abi::pack_name`). A program chooses
    /// it and the kernel prints it, so only letters, digits, `_` and `-` are
    /// taken, and nothing after the first zero; anything else is `child`, so
    /// that no name can fake another line or another field of one.
    pub fn from_words(words: [u64; 2]) -> Name {
        let mut bytes = [0; NAME_BYTES];
        bytes[..8].copy_from_slice(&words[0].to_le_bytes());
        bytes[8..].copy_from_slice(&words[1].to_le_bytes());
        let length = bytes.iter().position(|&b| b == 0).unwrap_or(NAME_BYTES);
        let plain = |&b: &u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
        if length > 0 && bytes[..length].iter().all(plain) && bytes[length..].iter().all(|&b| b == 0)
        {
            Name { bytes, length }
        } else {
            let mut bytes = [0; NAME_BYTES];
            bytes[..5].copy_from_slice(b"child");
            Name { bytes, length: 5 }
        }
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        // Only ASCII gets in.
        f.write_str(core::str::from_utf8(&self.bytes[..self.length]).unwrap_or("child"))
    }
}
