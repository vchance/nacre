//! A small file service in memory, the `Volume` of the tests of the runner's WASI 0.1 (`start/tests/wasm_wasi1.rs`) and of the fuzz target
//! `wasi1` (`fuzz/fuzz_targets/wasi1.rs`), both of which include it as a module next to the runner's `volume.rs`.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::volume::{Entry, Errno, Stat, Volume};

#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    pub parent: u64,
    pub name: String,
    pub folder: bool,
    pub data: Vec<u8>,
}

#[derive(Default)]
pub struct State {
    pub nodes: BTreeMap<u64, Node>,
    pub next: u64,
    /// Handles given out (by `lookup` and `create`) and not yet given back by `release`.
    pub open: i64,
}

#[derive(Clone)]
pub struct Fake(pub Arc<Mutex<State>>);

/// What a file may hold here: the real service refuses more (the guest's offset is the service's to judge), and a test must not run out of memory.
pub const FILE_MOST: usize = 1 << 20;

impl Fake {
    /// How many handles are out: the test that opens and closes, and asks again, must find the same number.
    /// (The fake gives the same number for two lookups of one object, where the real service gives two handles: the count is right while nothing is open twice.)
    pub fn open_handles(&self) -> i64 {
        self.0.lock().unwrap().open
    }

    pub fn new() -> Fake {
        let mut s = State { next: 2, ..State::default() };
        s.nodes.insert(1, Node { parent: 0, name: String::new(), folder: true, data: Vec::new() });
        Fake(Arc::new(Mutex::new(s)))
    }

    pub fn add(&self, path: &str, data: &[u8]) {
        let mut v = self.clone();
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
        let parent = if dir.is_empty() { 1 } else { v.lookup(1, dir).unwrap() };
        let h = v.create(parent, name, data.is_empty() && path.ends_with('/')).unwrap();
        v.write(h, 0, data).unwrap();
    }

    fn child(s: &State, dir: u64, name: &str) -> Option<u64> {
        s.nodes.iter().find(|(_, n)| n.parent == dir && n.name == name).map(|(id, _)| *id)
    }

    pub fn bytes(&self, path: &str) -> Option<Vec<u8>> {
        let mut v = self.clone();
        let h = v.lookup(1, path).ok()?;
        self.0.lock().unwrap().nodes.get(&h).map(|n| n.data.clone())
    }
}

impl Volume for Fake {
    fn lookup(&mut self, dir: u64, path: &str) -> Result<u64, Errno> {
        let mut s = self.0.lock().unwrap();
        let mut at = dir;
        for name in path.split('/') {
            if !s.nodes.get(&at).ok_or(Errno::BadDescriptor)?.folder {
                return Err(Errno::NotDirectory);
            }
            at = Fake::child(&s, at, name).ok_or(Errno::NoEntry)?;
        }
        s.open += 1;
        Ok(at)
    }
    fn stat(&mut self, h: u64) -> Result<Stat, Errno> {
        let s = self.0.lock().unwrap();
        let n = s.nodes.get(&h).ok_or(Errno::BadDescriptor)?;
        Ok(Stat { folder: n.folder, size: n.data.len() as u64, links: 1, created: 1 })
    }
    fn create(&mut self, dir: u64, name: &str, folder: bool) -> Result<u64, Errno> {
        let mut s = self.0.lock().unwrap();
        // Not in what is gone, nor in a file.
        if !s.nodes.get(&dir).ok_or(Errno::NoEntry)?.folder {
            return Err(Errno::NotDirectory);
        }
        if Fake::child(&s, dir, name).is_some() {
            return Err(Errno::Exist);
        }
        let id = s.next;
        s.next += 1;
        s.nodes.insert(id, Node { parent: dir, name: name.to_string(), folder, data: Vec::new() });
        s.open += 1;
        Ok(id)
    }
    fn read(&mut self, f: u64, offset: u64, into: &mut [u8]) -> Result<usize, Errno> {
        let s = self.0.lock().unwrap();
        let d = &s.nodes.get(&f).ok_or(Errno::BadDescriptor)?.data;
        let from = (offset as usize).min(d.len());
        let n = into.len().min(d.len() - from);
        into[..n].copy_from_slice(&d[from..from + n]);
        Ok(n)
    }
    fn write(&mut self, f: u64, offset: u64, data: &[u8]) -> Result<(), Errno> {
        let mut s = self.0.lock().unwrap();
        let d = &mut s.nodes.get_mut(&f).ok_or(Errno::BadDescriptor)?.data;
        let end = usize::try_from(offset).ok().and_then(|o| o.checked_add(data.len())).filter(|e| *e <= FILE_MOST).ok_or(Errno::FileTooLarge)?;
        if d.len() < end {
            d.resize(end, 0);
        }
        d[offset as usize..end].copy_from_slice(data);
        Ok(())
    }
    fn append(&mut self, f: u64, data: &[u8]) -> Result<(), Errno> {
        let mut s = self.0.lock().unwrap();
        let d = &mut s.nodes.get_mut(&f).ok_or(Errno::BadDescriptor)?.data;
        if d.len().saturating_add(data.len()) > FILE_MOST {
            return Err(Errno::FileTooLarge);
        }
        d.extend_from_slice(data);
        Ok(())
    }
    fn truncate(&mut self, f: u64, size: u64) -> Result<(), Errno> {
        let mut s = self.0.lock().unwrap();
        let size = usize::try_from(size).ok().filter(|n| *n <= FILE_MOST).ok_or(Errno::FileTooLarge)?;
        s.nodes.get_mut(&f).ok_or(Errno::BadDescriptor)?.data.resize(size, 0);
        Ok(())
    }
    fn remove(&mut self, dir: u64, name: &str) -> Result<(), Errno> {
        let mut s = self.0.lock().unwrap();
        let id = Fake::child(&s, dir, name).ok_or(Errno::NoEntry)?;
        if s.nodes.values().any(|n| n.parent == id) {
            return Err(Errno::NotEmpty);
        }
        s.nodes.remove(&id);
        Ok(())
    }
    fn rename(&mut self, from: u64, name: &str, to: u64, new: &str) -> Result<(), Errno> {
        let mut s = self.0.lock().unwrap();
        let id = Fake::child(&s, from, name).ok_or(Errno::NoEntry)?;
        if !s.nodes.get(&to).ok_or(Errno::NoEntry)?.folder {
            return Err(Errno::NotDirectory);
        }
        // A folder is not moved into itself or below itself: walk up from the target.
        let mut up = to;
        while let Some(n) = s.nodes.get(&up) {
            if up == id {
                return Err(Errno::Invalid);
            }
            up = n.parent;
        }
        let n = s.nodes.get_mut(&id).unwrap();
        n.parent = to;
        n.name = new.to_string();
        Ok(())
    }
    fn rename_over(&mut self, from: u64, name: &str, to: u64, new: &str) -> Result<(), Errno> {
        let old = Fake::child(&self.0.lock().unwrap(), to, new);
        if let Some(old) = old {
            self.0.lock().unwrap().nodes.remove(&old);
        }
        self.rename(from, name, to, new)
    }
    fn list(&mut self, dir: u64, after: &[u8], most: usize) -> Result<(Vec<Entry>, Option<Vec<u8>>), Errno> {
        let s = self.0.lock().unwrap();
        let mut all: Vec<(&String, bool)> = s.nodes.values().filter(|n| n.parent == dir).map(|n| (&n.name, n.folder)).collect();
        all.sort();
        let rest: Vec<_> = all.into_iter().filter(|(n, _)| n.as_bytes() > after).collect();
        let more = rest.len() > most;
        let shown: Vec<Entry> = rest.into_iter().take(most).map(|(n, folder)| Entry { name: n.clone(), folder }).collect();
        let next = if more { shown.last().map(|e| e.name.clone().into_bytes()) } else { None };
        Ok((shown, next))
    }
    fn sync(&mut self) -> Result<(), Errno> {
        Ok(())
    }
    fn release(&mut self, _: u64) {
        self.0.lock().unwrap().open -= 1;
    }
}

