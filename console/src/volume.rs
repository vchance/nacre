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
    /// A Nacre pool on a USB stick (a Pearl volume): what the pool's own identifier and number say, and that it is a stick's.
    /// Its digits are those of the same pool's `Pool` (its name is the same), but it is never equal to it: a stick that copies
    /// the built-in pool's identifier is its own volume, and what is named for one is never the other's.
    StickPool { pool: [u8; 16], number: u32 },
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
    /// The pool's identifier and the volume's number, of a pool either way, for telling a copy from the original.
    pub fn pool_and_number(&self) -> Option<([u8; 16], u32)> {
        match *self {
            Identity::Pool { pool, number } | Identity::StickPool { pool, number } => Some((pool, number)),
            Identity::Fat { .. } => None,
        }
    }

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
            Identity::Pool { pool, number } | Identity::StickPool { pool, number } => {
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

/// Whether another of `volumes` has the pool identifier and number of `volumes[at]`, on a stick or not: a copy, or what it is
/// a copy of. Nothing is named by such an identity alone.
pub fn twin(volumes: &[Named], at: usize) -> bool {
    let Some(this) = volumes.get(at).and_then(|v| v.identity.pool_and_number()) else {
        return false;
    };
    volumes.iter().enumerate().any(|(i, other)| i != at && other.identity.pool_and_number() == Some(this))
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
    /// Eight digits: another volume has the same label and four, not eight.
    pub wide: bool,
    /// `+1`, `+2`: another volume has the same label and digits. 0: none does.
    pub mark: usize,
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d] = self.digest;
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
/// **Two are never one name**, because what is compared is what is printed:
/// with the same label and four digits, eight are shown; with the eight (or the
/// zeros) the same too, each gets its number, whatever the identities are. A
/// medium chooses what is hashed, so eight digits can be made to be another's.
pub fn name(volumes: &[Named], at: usize) -> Option<Name> {
    let this = volumes.get(at)?;
    let digits = shown(this);
    let labelled = || volumes.iter().filter(|other| other.label == this.label);
    let wide = labelled().any(|other| {
        let other = shown(other);
        other != digits && other[..2] == digits[..2]
    });
    let mark = if labelled().filter(|other| shown(other) == digits).count() > 1 {
        volumes[..=at].iter().filter(|other| alike(other, this)).count()
    } else {
        0
    };
    Some(Name { label: this.label, digest: digits, wide, mark })
}

/// The eight digits of a volume's name: zeros where it has no identity.
fn shown(volume: &Named) -> [u8; 4] {
    let [a, b, c, d, ..] = volume.identity.digest();
    if volume.identity.known() { [a, b, c, d] } else { [0; 4] }
}

/// Whether nothing printed tells the two apart but their numbers.
fn alike(one: &Named, other: &Named) -> bool {
    one.label == other.label && shown(one) == shown(other)
}

/// What a typed name stands for among the volumes that are there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Found {
    One(usize),
    Unknown,
    /// A guess, never acted on: the one volume whose name is a mistyping of `typed` (one character wrong, missing or swapped, or only letters and
    /// digits that look alike: 0 D O, 8 B, 5 S, 1 I, 2 Z). The answer names it.
    Meant(usize),
    /// The label alone of the one volume that is there with it, and no other volume's label begins so: the short form
    /// (`docs/design-volumes.md` 4.6). It is resolved anew at each command, and **for reading and ejecting only**: a command that changes
    /// something or starts a program wants the name with its digits.
    Short(usize),
    /// Two volumes would have it: each is asked for by eight digits.
    Clash(usize, usize),
    /// Two volumes have the same label and digits, and this is the first: each
    /// is asked for by its mark.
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
        let mut form = Name { label: volume.label, digest: shown(volume), wide: false, mark: 0 };
        let short = same_text(&form, stem);
        form.wide = true;
        short || same_text(&form, stem)
    });
    let Some((first, volume)) = hits.next() else {
        return by_label_or_guess(volumes, typed);
    };
    if let Some((second, _)) = hits.find(|(_, other)| !alike(other, volume)) {
        return Found::Clash(first, second);
    }
    let same = || volumes.iter().enumerate().filter(|(_, other)| alike(other, volume));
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

/// `typed` is no name: the label alone of one volume (`Found::Short`), a label that is also another's or begins another's (`Found::Clash`: both
/// are named in full), or a mistyping of one volume's name (`Found::Meant`), or nothing.
fn by_label_or_guess(volumes: &[Named], typed: &str) -> Found {
    let text = typed.as_bytes();
    if text.is_empty() {
        return Found::Unknown;
    }
    let mut labelled = volumes.iter().enumerate().filter(|(_, v)| v.label.text().as_bytes().eq_ignore_ascii_case(text));
    // What has the form of a made name (`LABEL-88D0`, with four or eight digits, and a mark) is a whole name that is not there, never a label:
    // a stick's label may be `PEARL-88D0`, and whoever types that means the volume of that name.
    if made_form(text) {
        return match (labelled.next(), labelled.next()) {
            (Some((one, _)), None) => Found::Meant(one),
            _ => guess(volumes, typed),
        };
    }
    match (labelled.next(), labelled.next()) {
        (Some((one, _)), None) => {
            let begins = volumes.iter().enumerate().find(|(at, v)| {
                let label = v.label.text().as_bytes();
                *at != one && label.len() > text.len() && label[..text.len()].eq_ignore_ascii_case(text)
            });
            match begins {
                Some((other, _)) => Found::Clash(one, other),
                None => Found::Short(one),
            }
        }
        (Some((one, _)), Some((other, _))) => Found::Clash(one, other),
        (None, _) => guess(volumes, typed),
    }
}

/// Whether `text` ends as a made name does: `-` and four or eight hexadecimal digits, and a mark (`+1`) after them or not.
fn made_form(text: &[u8]) -> bool {
    let text = match text.iter().rposition(|&byte| byte == b'+') {
        Some(at) if text[at + 1..].iter().all(u8::is_ascii_digit) && at + 1 < text.len() => &text[..at],
        _ => text,
    };
    let Some(dash) = text.iter().rposition(|&byte| byte == b'-') else {
        return false;
    };
    let digits = &text[dash + 1..];
    matches!(digits.len(), 4 | 8) && digits.iter().all(u8::is_ascii_hexdigit)
}

/// The one volume whose label or name (four digits or eight) `typed` is a near miss of; none, or two, is no guess.
fn guess(volumes: &[Named], typed: &str) -> Found {
    let mut found = None;
    for (at, volume) in volumes.iter().enumerate() {
        let short = Name { label: volume.label, digest: shown(volume), wide: false, mark: 0 };
        let wide = Name { wide: true, ..short };
        let close = near(volume.label.text().as_bytes(), typed.as_bytes()) || [short, wide].iter().any(|name| {
            let mut held = [0; LABEL_MOST + 16];
            let mut out = Fill(&mut held, 0);
            let written = fmt::write(&mut out, format_args!("{name}")).is_ok();
            let length = out.1;
            written && near(&held[..length], typed.as_bytes())
        });
        if close {
            if found.is_some_and(|other| !alike(&volumes[other], volume)) {
                return Found::Unknown;
            }
            found = found.or(Some(at));
        }
    }
    found.map_or(Found::Unknown, Found::Meant)
}

/// Which of the letters and digits a font shows as one: `0 D O`, `8 B`, `5 S`, `1 I`, `2 Z`.
fn class(byte: u8) -> u8 {
    match byte.to_ascii_uppercase() {
        b'D' | b'O' => b'0',
        b'B' => b'8',
        b'S' => b'5',
        b'I' => b'1',
        b'Z' => b'2',
        other => other,
    }
}

fn like(a: u8, b: u8) -> bool {
    class(a) == class(b)
}

/// Whether `b` is a mistyping of `a`: the same but for one character wrong, missing or added, or two next to each other swapped, or for any
/// characters that look alike. Not with the two the same.
fn near(a: &[u8], b: &[u8]) -> bool {
    // No guesses at a name of one or two characters: nearly everything is one edit from it.
    if a.len() < 3 || b.len() < 3 {
        return false;
    }
    if a.len() == b.len() {
        let wrong = a.iter().zip(b).filter(|(x, y)| !like(**x, **y)).count();
        return match wrong {
            0 | 1 => true,
            2 => (0..a.len().saturating_sub(1)).any(|i| {
                like(a[i], b[i + 1]) && like(a[i + 1], b[i]) && a.iter().zip(b).enumerate().all(|(j, (x, y))| j == i || j == i + 1 || like(*x, *y))
            }),
            _ => false,
        };
    }
    if a.len().abs_diff(b.len()) != 1 {
        return false;
    }
    let (long, short) = if a.len() > b.len() { (a, b) } else { (b, a) };
    (0..long.len()).any(|skip| {
        long.iter().enumerate().filter(|(i, _)| *i != skip).map(|(_, byte)| *byte).zip(short.iter()).all(|(x, y)| like(x, *y))
    })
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
