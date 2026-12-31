//! The files a program holds open under a hidden name, noted in a page that
//! the shell gave it, so that the shell can remove them if the program ends
//! without having (`docs/design-posix.md` 8.1). The program writes the page
//! and is not trusted: [`read`] answers only what the shell may act on.

use alloc::vec::Vec;

use crate::path::NAME_MOST;

/// The bytes of the page.
pub const BYTES: usize = 4096;
/// The most files noted: as many as a program can hold open.
pub const SLOTS: usize = 16;
/// A slot: the path's length (two bytes, little-endian, 0 for a free one),
/// which folder of the grant it is below, a zero, and the path below it.
const SLOT: usize = BYTES / SLOTS;
const HEAD: usize = 4;

/// The number of the slot that holds `path` below the folder `root`.
fn holding(page: &[u8], root: usize, path: &[u8]) -> Option<usize> {
    page.chunks_exact(SLOT).position(|slot| {
        let length = usize::from(u16::from_le_bytes([slot[0], slot[1]]));
        length == path.len() && usize::from(slot[2]) == root && slot.get(HEAD..HEAD + length) == Some(path)
    })
}

/// Notes `path` below the folder `root` of the grant. One too long for a slot
/// is not noted, and nor is one when no slot is free: it is then left if the
/// program does not remove it.
pub fn note(page: &mut [u8], root: usize, path: &[u8]) {
    let Ok(folder) = u8::try_from(root) else { return };
    if path.is_empty() || path.len() > SLOT - HEAD || holding(page, root, path).is_some() {
        return;
    }
    let Some(slot) = page.chunks_exact_mut(SLOT).find(|slot| slot[..2] == [0, 0]) else {
        return;
    };
    slot[2..HEAD].copy_from_slice(&[folder, 0]);
    slot[HEAD..HEAD + path.len()].copy_from_slice(path);
    // The length last: a program ended in the middle leaves a free slot.
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::Release);
    slot[..2].copy_from_slice(&(path.len() as u16).to_le_bytes());
}

/// Takes the note of `path` away.
pub fn unnote(page: &mut [u8], root: usize, path: &[u8]) {
    if let Some(n) = holding(page, root, path) {
        page[n * SLOT..n * SLOT + 2].fill(0);
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::Release);
    }
}

/// Whether `name` is one the C library hides a file under.
fn hidden(name: &str) -> bool {
    name.strip_prefix(".unlinked-").is_some_and(|n| (1..=4).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
}

/// A noted file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Note<'a> {
    /// Which folder of the grant it is below.
    pub root: usize,
    /// The folder it is in, below that one; the empty one is that one.
    pub folder: &'a str,
    /// Its name there.
    pub name: &'a str,
    /// The two together.
    pub path: &'a str,
}

/// What of the page may be acted on: paths below a folder that was handed over
/// to be written (`writable`, by the folder's number), of names only, the
/// last of them one the library hides a file under.
pub fn read<'a>(page: &'a [u8], writable: &[bool]) -> Vec<Note<'a>> {
    let note = |slot: &'a [u8]| {
        let length = usize::from(u16::from_le_bytes([slot[0], slot[1]]));
        let root = usize::from(slot[2]);
        if writable.get(root) != Some(&true) {
            return None;
        }
        let path = core::str::from_utf8(slot.get(HEAD..HEAD + length)?).ok()?;
        let named = |part: &str| !matches!(part, "" | "." | "..") && part.len() <= NAME_MOST && !part.contains('\0');
        if !path.split('/').all(named) {
            return None;
        }
        let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
        hidden(name).then_some(Note { root, folder, name, path })
    };
    page.chunks_exact(SLOT).take(SLOTS).filter_map(note).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(page: &mut [u8], slot: usize, length: u16, root: u8, path: &[u8]) {
        let at = &mut page[slot * SLOT..(slot + 1) * SLOT];
        at[..2].copy_from_slice(&length.to_le_bytes());
        at[2] = root;
        let n = path.len().min(SLOT - HEAD);
        at[HEAD..HEAD + n].copy_from_slice(&path[..n]);
    }

    fn paths<'a>(page: &'a [u8], writable: &[bool]) -> Vec<&'a str> {
        read(page, writable).iter().map(|n| n.path).collect()
    }

    #[test]
    fn noted_and_taken_away() {
        let mut page = [0; BYTES];
        note(&mut page, 0, b".unlinked-0");
        note(&mut page, 0, b".unlinked-0");
        note(&mut page, 1, b"a/b/.unlinked-12");
        assert_eq!(paths(&page, &[true, true]), [".unlinked-0", "a/b/.unlinked-12"]);
        assert_eq!(read(&page, &[true, true])[1], Note { root: 1, folder: "a/b", name: ".unlinked-12", path: "a/b/.unlinked-12" });
        unnote(&mut page, 1, b".unlinked-0");
        assert_eq!(paths(&page, &[true, true]).len(), 2);
        unnote(&mut page, 0, b".unlinked-0");
        assert_eq!(paths(&page, &[true, true]), ["a/b/.unlinked-12"]);
        // Too long for a slot, and more than the slots.
        note(&mut page, 0, &[b'a'; SLOT]);
        for n in 0..40 {
            note(&mut page, 0, alloc::format!(".unlinked-{n}").as_bytes());
        }
        assert_eq!(paths(&page, &[true, true]).len(), SLOTS);
    }

    #[test]
    fn only_what_is_inside_a_written_folder_and_hidden() {
        let outside: [&[u8]; 11] = [
            b"../secret/.unlinked-1", b"a/../../.unlinked-1", b"/.unlinked-1", b"a//.unlinked-1", b"./.unlinked-1",
            b".unlinked-1/", b"keep", b".unlinked-", b".unlinked-1x", b".unlinked-12345", b"a/\xff/.unlinked-1",
        ];
        let mut page = [0; BYTES];
        for (slot, path) in outside.iter().enumerate() {
            raw(&mut page, slot, path.len() as u16, 0, path);
        }
        let good = b".unlinked-3";
        raw(&mut page, 11, good.len() as u16, 1, good);
        raw(&mut page, 12, good.len() as u16, 2, good);
        raw(&mut page, 13, u16::MAX, 0, good);
        raw(&mut page, 14, SLOT as u16 - 3, 0, good);
        assert_eq!(paths(&page, &[true, false]), [""; 0]);
    }

    #[test]
    fn nonsense_is_not_acted_on() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut page = [0; BYTES];
        for _ in 0..2000 {
            for byte in &mut page {
                state = state.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
                *byte = (state >> 56) as u8;
            }
            // Short lengths and the writable folder, so that paths are looked at.
            for slot in page.chunks_exact_mut(SLOT) {
                (slot[1], slot[2]) = (0, 0);
            }
            for note in read(&page, &[true]) {
                assert!(note.path.split('/').all(|p| p != ".." && !p.is_empty()));
            }
        }
        assert!(read(&[], &[true]).is_empty() && read(&page, &[]).is_empty());
    }
}
