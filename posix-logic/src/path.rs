//! Which handed file a path names. A path is only a name here: it grants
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
