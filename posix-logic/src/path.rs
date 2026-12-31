//! Which handed file or folder a path names. A path is only a name here: it grants
//! nothing, and matches only what was handed over under it.

/// The names of `path` with `.` dropped and `..` resolved as text: `None` if
/// it climbs above the top, or ends in `/` (no file is named so).
fn parts(path: &[u8]) -> Option<([&[u8]; DEEP], usize)> {
    if path.is_empty() || path.ends_with(b"/") {
        return None;
    }
    let mut out: [&[u8]; DEEP] = [b""; DEEP];
    let mut count = 0;
    for part in path.split(|&b| b == b'/') {
        match part {
            b"" | b"." => {}
            b".." => count = usize::checked_sub(count, 1)?,
            name => {
                *out.get_mut(count)? = name;
                count += 1;
            }
        }
    }
    (count > 0).then_some((out, count))
}

/// The most names a path may hold.
const DEEP: usize = 32;

/// Whether a program can open a file handed over as `handed`: it does not end
/// in `/`, climbs no higher than the top, and holds 32 names at most.
pub fn openable(handed: &[u8]) -> bool {
    parts(handed).is_some()
}

/// Whether `asked` names the file handed over as `handed`. There is no
/// working folder: a path without a `/` at its start is read from the top.
pub fn same(asked: &[u8], handed: &[u8]) -> bool {
    match (parts(asked), parts(handed)) {
        (Some((a, m)), Some((b, n))) => a[..m] == b[..n],
        _ => false,
    }
}

/// The last part of `path`, after its last `/`: what `dlopen` looks for.
pub fn last(path: &[u8]) -> &[u8] {
    path.rsplit(|&b| b == b'/').next().unwrap_or(path)
}

/// The longest path, in bytes, as the file service has it.
pub const PATH_MOST: usize = 1024;
/// The longest name in one.
pub const NAME_MOST: usize = 255;

/// Why a path is none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bad {
    /// The empty path.
    Empty,
    /// `..` above the top.
    Above,
    /// A name or the whole is too long.
    Long,
}

/// A path from the top, `.` and `..` resolved as text: names joined by `/`,
/// with no `/` at either end. The top is the empty one. **There is no working
/// folder**: a path without a `/` at its start is read from the top too.
#[derive(Clone, Copy, Debug)]
pub struct Full {
    bytes: [u8; PATH_MOST],
    length: usize,
    /// It ended in `/`, `.` or `..`: it must name a folder.
    pub folder: bool,
}

impl Full {
    /// `path`, resolved.
    pub fn of(path: &[u8]) -> Result<Full, Bad> {
        if path.is_empty() {
            return Err(Bad::Empty);
        }
        if path.len() > PATH_MOST {
            return Err(Bad::Long);
        }
        let mut full = Full { bytes: [0; PATH_MOST], length: 0, folder: false };
        for part in path.split(|&b| b == b'/') {
            full.folder = matches!(part, b"" | b"." | b"..");
            match part {
                b"" | b"." => {}
                b".." => {
                    if full.length == 0 {
                        return Err(Bad::Above);
                    }
                    full.length = full.bytes().iter().rposition(|&b| b == b'/').unwrap_or(0);
                }
                name => {
                    if name.len() > NAME_MOST {
                        return Err(Bad::Long);
                    }
                    let at = full.length + usize::from(full.length != 0);
                    let end = at + name.len();
                    if at > full.length {
                        *full.bytes.get_mut(full.length).ok_or(Bad::Long)? = b'/';
                    }
                    full.bytes.get_mut(at..end).ok_or(Bad::Long)?.copy_from_slice(name);
                    full.length = end;
                }
            }
        }
        Ok(full)
    }

    /// The resolved path.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes[..self.length]
    }
}

/// What of `path` is below `root`, both resolved: the empty one if they are
/// the same, `None` if `path` is not in `root`.
pub fn below<'a>(path: &'a [u8], root: &[u8]) -> Option<&'a [u8]> {
    if root.is_empty() {
        return Some(path);
    }
    match path.strip_prefix(root)? {
        b"" => Some(b""),
        rest => rest.strip_prefix(b"/"),
    }
}

/// Whether one resolved path is handed over twice, as two names of a volume
/// would have it.
pub fn twice<'a>(mut paths: impl Iterator<Item = &'a [u8]> + Clone) -> bool {
    while let Some(path) = paths.next() {
        if paths.clone().any(|other| other == path) {
            return true;
        }
    }
    false
}

/// A path handed over to be read that lies in one handed over to be written,
/// both resolved, `(read, written)`: what is written there could not be kept
/// from writing, so it is not handed over at all.
pub fn kept_inside<'a>(paths: impl Iterator<Item = (&'a [u8], bool)> + Clone) -> Option<(usize, usize)> {
    paths.clone().enumerate().filter(|(_, (_, write))| !write).find_map(|(read, (inner, _))| {
        let written = paths.clone().position(|(outer, write)| write && below(inner, outer).is_some())?;
        Some((read, written))
    })
}

/// If `root` is somewhere below `path`, the name in `path` that leads there:
/// how a folder above what was handed over is listed.
pub fn towards<'a>(path: &[u8], root: &'a [u8]) -> Option<&'a [u8]> {
    let rest = below(root, path)?;
    rest.split(|&b| b == b'/').next().filter(|name| !name.is_empty())
}

/// Which of `roots` `path` is in, the longest of those it is in, and what of
/// it is below that one.
pub fn within<'a, 'r>(path: &'a [u8], roots: impl Iterator<Item = &'r [u8]>) -> Option<(usize, &'a [u8])> {
    let mut found: Option<(usize, &'a [u8])> = None;
    for (i, root) in roots.enumerate() {
        if let Some(rest) = below(path, root)
            && found.is_none_or(|(_, before)| rest.len() < before.len())
        {
            found = Some((i, rest));
        }
    }
    found
}
