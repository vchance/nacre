//! `COMPARE`, and what is noted of others' changes
//! (`docs/design-run-undo.md` 2).

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use nacre_fs::{BlockDevice, DirEntry, Error, Fs, Handle, Kind, Rights};

use super::{Derived, Session, Stop, kind_word, refuse, text};
use crate::changes::{self, ENTRY_BYTES, Entry, Filter, HEAD_BYTES, IN_TXN, NAMES, NO_PATH, ONLY, Side};
use crate::proto::{BUFFER, OP_MASK, PATH_MAX, kind, op, status};

/// Adds `keys` (`None`: a change that could not be keyed) to the transaction
/// `txn`, or, with no transaction, to every watch that is not `session`'s own.
fn keep(session: &mut Session, watches: &mut [Derived], txn: u64, keys: &[Option<u64>]) {
    if txn != 0 {
        if let Some(open) = session.txns.iter_mut().find(|open| open.id == txn) {
            let noted = open.noted.get_or_insert_with(Box::default);
            add(noted, keys);
        }
        return;
    }
    let (grant, badge) = (session.grant, session.badge);
    for watch in watches.iter_mut().filter(|watch| watch.mine != grant && watch.mine != badge) {
        if let Some(others) = &mut watch.others {
            add(others, keys);
        }
    }
}

fn add(filter: &mut Filter, keys: &[Option<u64>]) {
    for key in keys {
        match key {
            Some(key) => filter.add(*key),
            None => filter.fill(),
        }
    }
}

/// A `CREATE` made the object `object`.
pub(super) fn made(session: &mut Session, watches: &mut [Derived], txn: u64, object: u64) {
    keep(session, watches, txn, &[Some(changes::object_key(object))]);
}

/// The object `name` holds in `folder`, as the request sees it: a key of it,
/// nothing if the name holds none, `Some(None)` if that cannot be told.
fn object_at<D: BlockDevice>(fs: &mut Fs<D>, session: &mut Session, txn: u64, folder: &Handle, name: &str) -> Option<Option<u64>> {
    let view = match txn {
        0 => None,
        id => session.txn(id).ok().flatten(),
    };
    match fs.lookup(view, folder, name) {
        Ok(found) => Some(Some(changes::object_key(found.id()))),
        Err(Error::NotFound | Error::NotDir | Error::InvalidName) => None,
        Err(_) => Some(None),
    }
}

/// Called before every request runs: what it changes is noted in the watches
/// of others than its maker, or, in a transaction, in the transaction until it
/// is committed. Noted whether or not it then succeeds.
pub(super) fn note<D: BlockDevice>(fs: &mut Fs<D>, session: &mut Session, watches: &mut [Derived], label: u32, [a, b, c, d]: [u64; 4], buffer: &[u8], input: usize) {
    let operation = label & OP_MASK;
    match operation {
        op::COMMIT => {
            let noted = session.txns.iter().find(|open| open.id == a).and_then(|open| open.noted.clone());
            if let Some(noted) = noted {
                let (grant, badge) = (session.grant, session.badge);
                for watch in watches.iter_mut().filter(|watch| watch.mine != grant && watch.mine != badge) {
                    if let Some(others) = &mut watch.others {
                        others.merge(&noted);
                    }
                }
            }
        }
        op::CREATE | op::REMOVE | op::RENAME => {
            // Outside a transaction with nothing to add to, nothing is read.
            if b == 0 && watches.iter().all(|watch| watch.others.is_none()) {
                return;
            }
            // Refused for certain: it must not fill a filter by what cannot be
            // looked up.
            if operation != op::CREATE && session.handle(a).is_ok_and(|from| !from.rights().has(Rights::REMOVE)) {
                return;
            }
            // Of a rename: the folder and name it leaves, and where it goes.
            let first = if operation == op::RENAME { (d & 0xffff_ffff) as usize } else { input };
            let ends = [(a, buffer.get(..first)), (c, buffer.get(first..input))];
            let ends = &ends[..if operation == op::RENAME { 2 } else { 1 }];
            for &(folder, name) in ends {
                let (Ok(folder), Some(Ok(name))) = (session.handle(folder), name.map(core::str::from_utf8)) else { continue };
                let mut keys = [Some(changes::name_key(folder.id(), name.as_bytes())), Some(0)];
                let object = match operation {
                    // The new one is noted when it is made.
                    op::CREATE => None,
                    _ => object_at(fs, session, b, &folder, name),
                };
                match object {
                    Some(object) => keys[1] = object,
                    None => keys[1] = keys[0],
                }
                keep(session, watches, b, &keys);
            }
        }
        op::WRITE | op::APPEND | op::TRUNCATE | op::SET_NEVER_PURGE => {
            if let Ok(file) = session.handle(a) {
                keep(session, watches, b, &[Some(changes::object_key(file.id()))]);
            }
        }
        // A mapping is named where others name a handle, and there is no
        // transaction.
        op::MAP_STORE | op::WRITE_BACK => {
            if let Some(object) = session.maps.object_of(a) {
                keep(session, watches, 0, &[Some(changes::object_key(object))]);
            }
        }
        _ => {}
    }
}

/// A folder of one side, if there is one at the path, which is looked up in
/// `view` so that a transaction notes what it leads through.
fn folder<D: BlockDevice>(fs: &mut Fs<D>, view: Option<&mut nacre_fs::Txn>, dir: &Handle, commit: u64, path: Option<&str>) -> Result<Option<Handle>, Stop> {
    let Some(path) = path else { return Ok(None) };
    let top = match commit {
        0 => *dir,
        commit => match fs.open_at(dir, commit) {
            Ok(top) => top,
            // The commit is kept and the folder was not in it.
            Err(Error::NotFound) if fs.commit_info(commit).is_ok() => return Ok(None),
            Err(error) => return Err(error.into()),
        },
    };
    if path.is_empty() {
        return Ok(Some(top));
    }
    match fs.lookup(view, &top, path) {
        Ok(found) if found.kind() == Kind::Dir => Ok(Some(found)),
        Ok(_) | Err(Error::NotFound | Error::NotDir) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// The view a side is read in: the transaction, for "now" where one is named.
fn view<'a>(session: &'a mut Session, txn: u64, commit: u64) -> Result<Option<&'a mut nacre_fs::Txn>, Stop> {
    session.txn(if commit == 0 { txn } else { 0 })
}

/// The names of one side from after `after`, or `only` that one.
fn names<D: BlockDevice>(fs: &mut Fs<D>, txn: Option<&mut nacre_fs::Txn>, dir: Option<&Handle>, after: &str, only: bool) -> Result<Vec<DirEntry>, Stop> {
    let Some(dir) = dir else { return Ok(Vec::new()) };
    if !only {
        return Ok(fs.list(txn, dir, (!after.is_empty()).then_some(after), NAMES)?);
    }
    match fs.lookup(txn, dir, after) {
        Ok(found) => Ok(alloc::vec![DirEntry { name: String::from(after), id: found.id(), kind: found.kind() }]),
        Err(Error::NotFound) => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

fn side<D: BlockDevice>(fs: &mut Fs<D>, txn: Option<&mut nacre_fs::Txn>, dir: Option<&Handle>, entry: Option<&DirEntry>) -> Result<Option<Side>, Stop> {
    let (Some(dir), Some(entry)) = (dir, entry) else { return Ok(None) };
    let stat = fs.stat_entry(txn, dir, entry)?;
    Ok(Some(Side { object: stat.id, size: stat.size, changed: stat.changed, created: stat.created, kind: kind_word(stat.kind) as u8, marks: stat.flags.0 as u8 }))
}

/// `COMPARE`: the names of one folder in commit `a` against one in commit `b`
/// (0: now). Fills `buffer` and answers (entries, bytes, whether there are
/// more).
pub(super) fn compare<D: BlockDevice>(
    fs: &mut Fs<D>,
    session: &mut Session,
    [handle, a, b, lengths]: [u64; 4],
    input: usize,
    reads: u64,
    buffer: &mut [u8],
) -> Result<(u64, usize, u64), Stop> {
    let dir = session.handle(handle)?;
    let needed = Rights::HISTORY.with(Rights::LIST).with(Rights::LOOKUP);
    if !dir.rights().has(needed) || dir.commit().is_some() {
        return refuse(status::DENIED);
    }
    let only = lengths & ONLY != 0;
    let in_txn = lengths & IN_TXN != 0;
    let (b, txn) = if in_txn { (0, b) } else { (b, 0) };
    // A transaction holds what is read in it: one name's worth, no walk.
    if a == 0 || in_txn && (txn == 0 || !only) {
        return refuse(status::INVALID);
    }
    let asked = buffer[..input].to_vec();
    let mut rest = &asked[..];
    let mut take = |length: u64| -> Result<Option<String>, Stop> {
        if length == NO_PATH {
            return Ok(None);
        }
        if length > PATH_MAX as u64 {
            return refuse(status::TOO_LARGE);
        }
        let Some((first, after)) = rest.split_at_checked(length as usize) else {
            return refuse(status::INVALID);
        };
        rest = after;
        Ok(Some(String::from(text(first)?)))
    };
    let path_a = take(lengths & 0xffff)?;
    let path_b = take(lengths >> 16 & 0xffff)?;
    let after = take(lengths >> 32 & 0xffff)?.unwrap_or_default();
    // The one name of `ONLY` is a name, not a path.
    if after.len() > nacre_fs::format::NAME_MAX || only && (after.is_empty() || after.contains('/')) {
        return refuse(status::BAD_NAME);
    }
    let read = fs.device_reads();
    let was = folder(fs, None, &dir, a, path_a.as_deref())?;
    let is = folder(fs, view(session, txn, b)?, &dir, b, path_b.as_deref())?;
    let old = names(fs, None, was.as_ref(), &after, only)?;
    let new = names(fs, view(session, txn, b)?, is.as_ref(), &after, only)?;
    // A side whose page is full may have more: names past its last are not
    // known, and are left for the next request.
    let full = |page: &[DirEntry]| (page.len() == NAMES).then(|| page[NAMES - 1].name.clone());
    let limit = match (full(&old), full(&new)) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, y) => x.or(y),
    };
    // The names are put after the head, whose last name is not known yet.
    let start = HEAD_BYTES + nacre_fs::format::NAME_MAX;
    let (mut count, mut out) = (0u64, start);
    let (mut i, mut j) = (0, 0);
    let mut last = String::new();
    let mut more = limit.is_some();
    loop {
        let name = match (old.get(i), new.get(j)) {
            (Some(x), Some(y)) => x.name.as_str().min(y.name.as_str()),
            (Some(x), None) => x.name.as_str(),
            (None, Some(y)) => y.name.as_str(),
            (None, None) => break,
        };
        if limit.as_deref().is_some_and(|limit| name > limit) {
            break;
        }
        // One at least, so that the answers go on.
        if !last.is_empty() && (fs.device_reads() - read >= reads || out + ENTRY_BYTES + name.len() > BUFFER) {
            more = true;
            break;
        }
        let x = old.get(i).filter(|x| x.name == name);
        let y = new.get(j).filter(|y| y.name == name);
        let sides = (side(fs, None, was.as_ref(), x)?, side(fs, view(session, txn, b)?, is.as_ref(), y)?);
        let same = matches!(sides, (Some(x), Some(y)) if x.object == y.object && x.changed == y.changed && u64::from(x.kind) != kind::DIR);
        if only || !same {
            out = changes::put_entry(buffer, out, &Entry { name: name.as_bytes(), was: sides.0, is: sides.1 });
            count += 1;
        }
        last.clear();
        last.push_str(name);
        i += usize::from(x.is_some());
        j += usize::from(y.is_some());
    }
    let head = HEAD_BYTES + last.len();
    buffer.copy_within(start..out, head);
    let out = head + (out - start);
    buffer[..HEAD_BYTES].fill(0);
    buffer[..8].copy_from_slice(&was.map_or(0, |handle| handle.id()).to_le_bytes());
    buffer[8..16].copy_from_slice(&is.map_or(0, |handle| handle.id()).to_le_bytes());
    buffer[16] = last.len() as u8;
    buffer[HEAD_BYTES..head].copy_from_slice(last.as_bytes());
    Ok((count, out, u64::from(more && !only)))
}
