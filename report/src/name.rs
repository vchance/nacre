//! A report's name, and the names tried after it.

/// The most bytes of a name: 8, a dot and 3.
pub const MAX_NAME: usize = 12;

/// Bases a computer's firmware reads as its settings when it starts.
const STARTUP: [&str; 2] = ["CONFIG", "CMDLINE"];

/// An 8.3 name that a new file can have, in capitals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Name {
    bytes: [u8; MAX_NAME],
    len: u8,
}

impl Name {
    /// `text` as a name, or `None`: an 8.3 name ending in `.TXT` that is not
    /// `CONFIG.TXT` or `CMDLINE.TXT`.
    pub fn new(text: &[u8]) -> Option<Name> {
        let text = core::str::from_utf8(text).ok()?;
        let (base, extension) = text.split_once('.')?;
        // Only a text file that no computer runs or reads when it starts.
        if !extension.eq_ignore_ascii_case("TXT") || STARTUP.iter().any(|name| base.eq_ignore_ascii_case(name)) {
            return None;
        }
        if text.len() > MAX_NAME || !nacre_fat::new_name_ok(text) {
            return None;
        }
        let mut bytes = [0; MAX_NAME];
        for (to, from) in bytes.iter_mut().zip(text.bytes()) {
            *to = from.to_ascii_uppercase();
        }
        Some(Name { bytes, len: text.len() as u8 })
    }

    /// The name. Letters, digits and at most one dot, so fit for a log.
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..usize::from(self.len)]).unwrap_or("")
    }

    /// The name as a directory entry holds it.
    pub(crate) fn short(&self) -> [u8; 11] {
        let mut short = [b' '; 11];
        let (base, extension) = self.as_str().split_once('.').unwrap_or((self.as_str(), ""));
        short[..base.len()].copy_from_slice(base.as_bytes());
        short[8..8 + extension.len()].copy_from_slice(extension.as_bytes());
        short
    }

    /// The `n`th name to try: the name itself, then the name with a number
    /// after it, its base cut short to leave room. `None` where that is not a
    /// name a new file can have.
    pub fn numbered(&self, n: u32) -> Option<Name> {
        if n == 0 {
            return Some(*self);
        }
        let mut digits = [0; 10];
        let mut at = digits.len();
        let mut left = n;
        while left != 0 {
            at -= 1;
            digits[at] = b'0' + (left % 10) as u8;
            left /= 10;
        }
        let digits = &digits[at..];
        let text = self.as_str().as_bytes();
        let dot = text.iter().position(|&b| b == b'.')?;
        let keep = dot.min(8usize.checked_sub(digits.len())?);
        let mut out = [0; MAX_NAME + 8];
        let mut len = 0;
        for part in [&text[..keep], digits, &text[dot..]] {
            out[len..len + part.len()].copy_from_slice(part);
            len += part.len();
        }
        Name::new(&out[..len])
    }
}
