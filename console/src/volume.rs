//! What a volume is called (`docs/design-volumes.md` 4): its label, cleaned,
//! and four digits made from its identity. Everything is pure.
//!
//! A label, a partition's name and every number of an identity come from the
//! medium: any bytes, any values.

use core::fmt;

use nacre_sha256::Sha256;

/// The most characters of the label in a name.
pub const LABEL_MOST: usize = 16;

/// What tells a volume from others. It is the same the next time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Identity {
    /// A Nacre pool: its identifier and the volume's number in it.
    Pool { pool: [u8; 16], number: u32 },
    /// A FAT32 volume.
    Fat {
        serial: u32,
        /// Bytes of a sector.
        sector: u32,
        sectors: u64,
        /// The GPT partition's own GUID.
        guid: Option<[u8; 16]>,
    },
}

impl Identity {
    /// Whether there is anything to tell the volume by. A FAT volume with a
    /// serial of zero and no GUID has nothing: its size alone is not it.
    pub fn known(&self) -> bool {
        !matches!(self, Identity::Fat { serial: 0, guid: None, .. })
    }

    /// The hash the digits are of. **The way it is made is fixed**: a change
    /// would rename every volume.
    pub fn digest(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(b"nacre volume\0");
        match *self {
            Identity::Pool { pool, number } => {
                hash.update(b"pool\0");
                hash.update(&pool);
                hash.update(&number.to_le_bytes());
            }
            Identity::Fat { serial, sector, sectors, guid } => {
                hash.update(b"fat32\0");
                hash.update(&serial.to_le_bytes());
                hash.update(&sector.to_le_bytes());
                hash.update(&sectors.to_le_bytes());
                hash.update(&[u8::from(guid.is_some())]);
                hash.update(&guid.unwrap_or_default());
            }
        }
        hash.finish()
    }
}

/// A label as it may be typed: `A` to `Z`, digits and `-`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Label {
    bytes: [u8; LABEL_MOST],
    length: u8,
}

impl Label {
    pub fn text(&self) -> &str {
        // Only ASCII is put in.
        core::str::from_utf8(&self.bytes[..usize::from(self.length)]).unwrap_or("VOLUME")
    }
}

/// Cleans any bytes: letters and digits stay, small letters become capitals,
/// every run of anything else becomes one `-`, none stays at either end, and it
/// is cut after [`LABEL_MOST`]. `VOLUME` if nothing is left.
pub fn clean(label: &[u8]) -> Label {
    let mut bytes = [0; LABEL_MOST];
    let mut length = 0;
    let mut gap = false;
    for &byte in label {
        if !byte.is_ascii_alphanumeric() {
            gap = length != 0;
            continue;
        }
        // A `-` goes in only with what comes after it, so none is left at the end.
        if length + usize::from(gap) >= LABEL_MOST {
            break;
        }
        if core::mem::take(&mut gap) {
            bytes[length] = b'-';
            length += 1;
        }
        bytes[length] = byte.to_ascii_uppercase();
        length += 1;
    }
    if length == 0 {
        return clean(b"VOLUME");
    }
    Label { bytes, length: length as u8 }
}

/// The label a volume is named from, as it is: its own without the blanks that
/// fill the field, else its partition's name, else nothing. Names that programs
/// write and not people count as none.
pub fn chosen<'a>(own: &'a [u8], partition: &'a [u8]) -> &'a [u8] {
    let said = |label: &'a [u8]| {
        let end = label.iter().rposition(|&byte| byte != b' ' && byte != 0).map_or(0, |at| at + 1);
        let label = &label[..end];
        let nobodys = [&b"ram"[..], b"NO NAME", b"Basic data partition"];
        (!label.is_empty() && !nobodys.iter().any(|n| label.eq_ignore_ascii_case(n))).then_some(label)
    };
    said(own).or_else(|| said(partition)).unwrap_or_default()
}

/// A volume that is there, for naming.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Named {
    pub identity: Identity,
    pub label: Label,
}

/// A volume's name among the others: `NACRE-4F2A`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Name {
    label: Label,
    digest: [u8; 4],
    known: bool,
    /// Eight digits: another volume has the same label and four.
    pub wide: bool,
    /// `+1`, `+2`: another volume has the same whole identity. 0: none does.
    pub mark: usize,
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d] = if self.known { self.digest } else { [0; 4] };
        let mut name = [0; LABEL_MOST + 16];
        let mut out = Fill(&mut name, 0);
        fmt::write(&mut out, format_args!("{}-{a:02X}{b:02X}", self.label.text()))?;
        if self.wide {
            fmt::write(&mut out, format_args!("{c:02X}{d:02X}"))?;
        }
        if self.mark != 0 {
            fmt::write(&mut out, format_args!("+{}", self.mark))?;
        }
        let length = out.1;
        // As one word, so that a width given for it is of all of it.
        f.pad(core::str::from_utf8(&name[..length]).map_err(|_| fmt::Error)?)
    }
}

/// Writes into a fixed array.
struct Fill<'a>(&'a mut [u8], usize);

impl fmt::Write for Fill<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self.1.checked_add(text.len()).ok_or(fmt::Error)?;
        self.0.get_mut(self.1..end).ok_or(fmt::Error)?.copy_from_slice(text.as_bytes());
        self.1 = end;
        Ok(())
    }
}

/// The name of `volumes[at]`, given all that are there in the order they came.
/// **Two are never one name**: with the same four digits both get eight, and
/// with the same whole identity each gets its number.
pub fn name(volumes: &[Named], at: usize) -> Option<Name> {
    let this = volumes.get(at)?;
    let digest = this.identity.digest();
    let short = |digest: [u8; 32]| [digest[0], digest[1]];
    let same = |other: &Named| other.identity == this.identity;
    let wide = volumes
        .iter()
        .any(|other| !same(other) && other.label == this.label && short(other.identity.digest()) == short(digest));
    let mark = if volumes.iter().filter(|other| same(other)).count() > 1 {
        volumes[..=at].iter().filter(|other| same(other)).count()
    } else {
        0
    };
    let [a, b, c, d, ..] = digest;
    Some(Name { label: this.label, digest: [a, b, c, d], known: this.identity.known(), wide, mark })
}
