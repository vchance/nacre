//! Aliases for volumes (`docs/design-volumes.md` 5): what one may be called,
//! and the file that keeps them. **A file that is not whole and right gives no
//! alias at all**: half a list could send a name to the wrong place. It ends
//! with a digest of what is before it, so that any change to it is seen; that
//! is no defence against someone who writes the drive on purpose.

use core::fmt::{self, Write};

use crate::volume::{clean, Identity, Label};

/// The most aliases there are.
pub const MOST: usize = 64;
/// The longest alias.
pub const NAME_MOST: usize = 16;
/// The largest file that holds them.
pub const FILE_MOST: usize = 16 << 10;

const HEAD: &str = "nacre aliases 1\n";
/// `end `, 16 digits and the line's end.
const TAIL: usize = 4 + 16 + 1;

/// Whether `name` can be an alias: a small letter and up to 15 small letters,
/// digits and `_`. A made name always holds a `-`, so neither is ever taken
/// for the other. `all` is what `unalias` takes for every one.
pub fn is_alias(name: &str) -> bool {
    name.len() <= NAME_MOST
        && name != "all"
        && name.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Alias {
    name: [u8; NAME_MOST],
    length: u8,
    /// The whole identity of its volume.
    pub identity: Identity,
    /// The label it was made with.
    pub label: Label,
}

impl Alias {
    pub fn new(name: &str, identity: Identity, label: Label) -> Option<Self> {
        if !is_alias(name) {
            return None;
        }
        let mut held = [0; NAME_MOST];
        held[..name.len()].copy_from_slice(name.as_bytes());
        Some(Alias { name: held, length: name.len() as u8, identity, label })
    }

    pub fn name(&self) -> &str {
        core::str::from_utf8(&self.name[..usize::from(self.length)]).unwrap_or("")
    }
}

/// Why an alias cannot be made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    Name,
    /// The alias is in use: drop it first. The index of it.
    Taken(usize),
    /// The volume has one. The index of it.
    Has(usize),
    Full,
    /// Nothing tells the volume from another.
    NoIdentity,
}

/// Whether `name` may be made an alias of `identity` beside `aliases`.
pub fn may_add(aliases: &[Alias], name: &str, identity: Identity) -> Result<(), Refused> {
    if !is_alias(name) {
        Err(Refused::Name)
    } else if let Some(at) = aliases.iter().position(|alias| alias.name() == name) {
        Err(Refused::Taken(at))
    } else if !identity.known() {
        Err(Refused::NoIdentity)
    } else if let Some(at) = aliases.iter().position(|alias| alias.identity == identity) {
        Err(Refused::Has(at))
    } else if aliases.len() >= MOST {
        Err(Refused::Full)
    } else {
        Ok(())
    }
}

fn digest(text: &[u8]) -> u64 {
    let mut hash = nacre_sha256::Sha256::new();
    hash.update(text);
    let digest = hash.finish();
    digest[..8].iter().fold(0, |held, &byte| held << 8 | u64::from(byte))
}

/// The file that holds `aliases`, into `into`; its length. `None` if it does
/// not fit.
pub fn write(aliases: &[Alias], into: &mut [u8]) -> Option<usize> {
    let mut out = Fill(into, 0);
    out.write_str(HEAD).ok()?;
    for alias in aliases {
        line(&mut out, alias).ok()?;
    }
    let digest = digest(&out.0[..out.1]);
    writeln!(out, "end {digest:016x}").ok()?;
    Some(out.1)
}

fn line(out: &mut Fill<'_>, alias: &Alias) -> fmt::Result {
    write!(out, "{} ", alias.name())?;
    write_identity(out, alias.identity)?;
    writeln!(out, " {}", alias.label.text())
}

/// A volume's identity as the alias file keeps it, and as the list of remembered policies does: the words that tell it from others.
pub fn write_identity(out: &mut impl Write, identity: Identity) -> fmt::Result {
    match identity {
        Identity::Pool { pool, number } => {
            out.write_str("pool ")?;
            hex(out, &pool)?;
            write!(out, " {number}")
        }
        Identity::StickPool { pool, number } => {
            out.write_str("stickpool ")?;
            hex(out, &pool)?;
            write!(out, " {number}")
        }
        Identity::Fat { serial, sector, sectors, guid } => {
            write!(out, "fat {serial:08x} {sector} {sectors} ")?;
            match guid {
                Some(guid) => hex(out, &guid),
                None => out.write_str("-"),
            }
        }
    }
}

/// The identity that [`write_identity`] wrote, whole.
pub fn read_identity(text: &str) -> Option<Identity> {
    let mut words = text.split(' ');
    let identity = identity_of(&mut words)?;
    words.next().is_none().then_some(identity)
}

fn hex(out: &mut impl Write, bytes: &[u8]) -> fmt::Result {
    bytes.iter().try_for_each(|byte| write!(out, "{byte:02x}"))
}

struct Fill<'a>(&'a mut [u8], usize);

impl Write for Fill<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self.1.checked_add(text.len()).ok_or(fmt::Error)?;
        self.0.get_mut(self.1..end).ok_or(fmt::Error)?.copy_from_slice(text.as_bytes());
        self.1 = end;
        Ok(())
    }
}

/// The file is not one this program wrote whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Damaged;

/// Calls `each` with every alias of `file`, or with none of them.
pub fn read(file: &[u8], mut each: impl FnMut(Alias)) -> Result<(), Damaged> {
    let (body, end) = file.split_at_checked(file.len().checked_sub(TAIL).ok_or(Damaged)?).ok_or(Damaged)?;
    let mut said = [0; TAIL];
    let mut tail = Fill(&mut said, 0);
    writeln!(tail, "end {:016x}", digest(body)).map_err(|_| Damaged)?;
    if end != said || file.len() > FILE_MOST {
        return Err(Damaged);
    }
    let lines = core::str::from_utf8(body).map_err(|_| Damaged)?.strip_prefix(HEAD).ok_or(Damaged)?;
    if !lines.is_empty() && !lines.ends_with('\n') {
        return Err(Damaged);
    }
    // All of them are looked at before the first is given.
    let parsed = || lines.split_terminator('\n').map(parse);
    for (at, alias) in parsed().enumerate() {
        let alias = alias.ok_or(Damaged)?;
        let twice = parsed()
            .take(at)
            .flatten()
            .any(|other| other.name() == alias.name() || other.identity == alias.identity);
        if twice || at >= MOST {
            return Err(Damaged);
        }
    }
    parsed().flatten().for_each(&mut each);
    Ok(())
}

fn parse(line: &str) -> Option<Alias> {
    let mut words = line.split(' ');
    let name = words.next()?;
    let identity = identity_of(&mut words)?;
    let text = words.next()?;
    let label = clean(text.as_bytes());
    if words.next().is_some() || label.text() != text || !identity.known() {
        return None;
    }
    Alias::new(name, identity, label)
}

fn identity_of<'a>(words: &mut impl Iterator<Item = &'a str>) -> Option<Identity> {
    Some(match words.next()? {
        "pool" => Identity::Pool { pool: unhex(words.next()?)?, number: words.next()?.parse().ok()? },
        "stickpool" => Identity::StickPool { pool: unhex(words.next()?)?, number: words.next()?.parse().ok()? },
        "fat" => {
            let serial = u32::from_be_bytes(unhex(words.next()?)?);
            let sector = words.next()?.parse().ok()?;
            let sectors = words.next()?.parse().ok()?;
            let guid = match words.next()? {
                "-" => None,
                guid => Some(unhex(guid)?),
            };
            Identity::Fat { serial, sector, sectors, guid }
        }
        _ => return None,
    })
}

fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != 2 * N || !text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return None;
    }
    let mut bytes = [0; N];
    for (at, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(2 * at..2 * at + 2)?, 16).ok()?;
    }
    Some(bytes)
}

/// What is known of the file.
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    /// It has not been read: the file service did not answer, or `off` came
    /// first.
    #[default]
    Unread,
    Read,
    /// It is there and is not one this program wrote whole, or does not read.
    Damaged,
}

/// The state after reading the file (`None`: there is none; a file that does
/// not read is given as an empty one), with every alias it holds given to
/// `each`.
pub fn state(file: Option<&[u8]>, each: impl FnMut(Alias)) -> State {
    match file.map(|file| read(file, each)) {
        None | Some(Ok(())) => State::Read,
        Some(Err(Damaged)) => State::Damaged,
    }
}

/// Why the list may not be changed, if it may not: **a file that was not read,
/// or that is damaged, is never replaced**, except that `unalias all`
/// (`drop_all`) puts a damaged one aside. `off`: files are off.
pub fn unchangeable(state: State, drop_all: bool, off: bool) -> Option<&'static str> {
    match state {
        State::Read => None,
        State::Damaged if drop_all && !off => None,
        State::Damaged if drop_all => Some("files are off"),
        State::Damaged => Some("the aliases cannot be read; `unalias all` puts them aside"),
        State::Unread if off => Some("files are off, and the aliases were not read"),
        State::Unread => Some("the aliases could not be read; try again"),
    }
}
