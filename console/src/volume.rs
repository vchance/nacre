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

/// What a typed name stands for among the volumes that are there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Found {
    One(usize),
    Unknown,
    /// The label alone of the one volume that has it.
    Meant(usize),
    /// Two volumes would have it: each is asked for by eight digits.
    Clash(usize, usize),
    /// There are two of the same volume, and this is the first: each is asked
    /// for by its mark.
    Two(usize),
}

/// Looks `typed` up, in either case. A name is taken only whole: with four
/// digits or eight, and with its mark where there are two of one volume.
pub fn find(volumes: &[Named], typed: &str) -> Found {
    let (stem, mark) = match typed.split_once('+') {
        Some((stem, mark)) => (stem, Some(mark)),
        None => (typed, None),
    };
    let mut hits = volumes.iter().enumerate().filter(|(_, volume)| {
        let digest = volume.identity.digest();
        let digits = if volume.identity.known() { [digest[0], digest[1], digest[2], digest[3]] } else { [0; 4] };
        let mut form = Name { label: volume.label, digest: digits, known: volume.identity.known(), wide: false, mark: 0 };
        let short = same_text(&form, stem);
        form.wide = true;
        short || same_text(&form, stem)
    });
    let Some((first, volume)) = hits.next() else {
        let mut labelled = volumes.iter().enumerate().filter(|(_, v)| v.label.text().eq_ignore_ascii_case(typed));
        return match (labelled.next(), labelled.next()) {
            (Some((at, _)), None) => Found::Meant(at),
            _ => Found::Unknown,
        };
    };
    if let Some((second, _)) = hits.find(|(_, other)| other.identity != volume.identity) {
        return Found::Clash(first, second);
    }
    let same = || volumes.iter().enumerate().filter(|(_, other)| other.identity == volume.identity);
    let many = same().count() > 1;
    match mark {
        None if many => Found::Two(first),
        None => Found::One(first),
        Some(mark) if many => {
            let at = mark.parse::<usize>().ok().and_then(|mark| mark.checked_sub(1));
            at.and_then(|at| same().nth(at)).map_or(Found::Unknown, |(at, _)| Found::One(at))
        }
        Some(_) => Found::Unknown,
    }
}

fn same_text(name: &Name, typed: &str) -> bool {
    let mut held = [0; LABEL_MOST + 16];
    let mut out = Fill(&mut held, 0);
    if fmt::write(&mut out, format_args!("{name}")).is_err() {
        return false;
    }
    let length = out.1;
    held[..length].eq_ignore_ascii_case(typed.as_bytes())
}
