//! Random histories on pools small enough to be full, so that history is
//! given up again and again: every commit that stays reads as it did, the
//! pool is sound, and a power cut leaves it so. A few seeds here; many with
//! `NACRE_LONG`, as the daily run sets it.

mod common;
use common::options;
use nacre_fs::device::{Event, Fate, crash_image, unflushed};
use nacre_fs::*;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};
struct R(u64);
impl R { fn n(&mut self, m: u64) -> u64 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; (self.0 >> 11) % m } }
/// What the files `dir` names hold, in one number, those in `skip` left out.
fn hash_at<D: BlockDevice>(fs: &mut Fs<D>, dir: &Handle, skip: &BTreeSet<u64>) -> Result<u64, String> {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for e in fs.list(None, dir, None, 10_000).map_err(|e| format!("list {e:?}"))? {
        let f = fs.lookup(None, dir, &e.name).map_err(|x| format!("lookup {x:?}"))?;
        e.name.hash(&mut h); format!("{:?}", fs.stat(None, &f).map_err(|x| format!("stat {} {x:?}", e.name))?).hash(&mut h);
        if skip.contains(&f.id()) { continue; }
        match fs.read(None, &f, 0, 1 << 20) { Ok(b) => b.hash(&mut h), Err(Error::NoHistory) => {} Err(x) => return Err(format!("read {} {x:?}", e.name)) }
    }
    Ok(h.finish())
}
fn kept<D: BlockDevice>(fs: &mut Fs<D>) -> Vec<u64> { fs.commits().unwrap().iter().map(|c| c.sequence).collect() }
fn sound<D: BlockDevice>(fs: &mut Fs<D>, what: &str) -> Result<(), String> { let r = fs.check().map_err(|e| format!("{what}: check {e:?}"))?; if r.ok() { Ok(()) } else { Err(format!("{what}: {:?}", r.errors)) } }
struct Seen { drops: u64, dropped: u64, cuts: u64, converted: u64, unhistoried: u64 }
fn run(seed: u64, mut version: u32, convert: bool, crash: bool, log: &mut String, seen: &mut Seen) -> Result<(), String> {
    let mut r = R(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let blocks = [300, 420, 700, 1500][r.n(4) as usize];
    // A conversion needs room for the second tree: larger, and early.
    let blocks = if convert { 2 * blocks + 600 } else { blocks };
    let kind = r.n(4);
    let new = Fs::format(MemDevice::new(blocks), FormatOptions { version, ..options() }).unwrap();
    let base = new.device().image().to_vec();
    let mut fs = Fs::open(FaultDevice::from_image(base.clone()), OpenOptions::default()).unwrap();
    // Some pools will not give up a commit whose blocks lie too far apart.
    let most = if r.n(3) == 0 { 1 + r.n(6) } else { u64::MAX };
    fs.set_give_up_runs(most);
    let root = fs.root();
    let mut hashes: BTreeMap<u64, u64> = BTreeMap::new();
    // The files made without history, where a pool is converted; and at the
    // conversion, the version of each that was current then.
    let mut unhistoried: BTreeSet<u64> = BTreeSet::new();
    let mut floor: BTreeMap<u64, u64> = BTreeMap::new();
    let mut converted = false;
    let mut pins = 0; let mut windows: Vec<(usize, usize, BTreeSet<u64>, BTreeSet<u64>)> = vec![];
    for step in 0..if crash { 140 } else { 260 } {
        // A format 1 pool becomes format 2 part way, at a step of the seed's.
        // Or the first step after it where it goes.
        if convert && !converted && step as u64 >= 10 + seed * 7 % 20 && fs.checkpoint().is_ok() && fs.convert().is_ok() {
            (version, converted) = (2, true);
            seen.converted += 1;
            seen.unhistoried += u64::from(!unhistoried.is_empty());
            let current = current_files(&mut fs);
            floor = unhistoried.iter().map(|id| (*id, current.get(id).copied().unwrap_or(u64::MAX))).collect();
        }
        let before: BTreeSet<u64> = kept(&mut fs).into_iter().collect(); let at = fs.device().log().len();
        let attributes: Vec<(u64, Vec<Attribute>)> = if convert { before.iter().map(|&c| (c, attributes_at(&mut fs, c))).collect() } else { Vec::new() };
        let d = if r.n(3) == 0 { Durability::Durable } else { Durability::Atomic };
        let said = match r.n(20) {
            0 => format!("pin {:?}", { let all = kept(&mut fs); let c = all[r.n(all.len() as u64) as usize]; pins += 1; if pins % 5 < 3 { fs.pin(&format!("p{}", pins % 3), c) } else { fs.unpin(&format!("p{}", r.n(3))) } }),
            1 => format!("drop {:?}", { let all = kept(&mut fs); let c = all[r.n(all.len() as u64) as usize]; let w = fs.would_free(c); let g = fs.drop_commit(c); if let (Ok(w), Ok(g)) = (&w, &g) { if version == 1 && w != g { return Err(format!("would_free {w}, freed {g}")); } } (w, g) }),
            2 if kind == 3 => { let p = if r.n(2) == 0 { Retention::DEFAULT } else { Retention([Tier { age: 5, interval: 0 }, Tier { age: 60, interval: 10 }, Tier { age: 200, interval: 50 }, Tier { age: 0, interval: 0 }]) }; fs.set_retention(p).unwrap(); format!("retention {:?}", fs.apply_retention(WallClock::Confirmed(step as i64 + 5), 30)) }
            3 => format!("checkpoint {:?}", fs.checkpoint().map(|_| ())),
            4 if !crash => { let _ = fs.checkpoint(); sound(&mut fs, "running")?; let image = fs.device().image().to_vec(); fs = Fs::open(FaultDevice::from_image(image), OpenOptions::default()).map_err(|e| format!("open {e:?}"))?; fs.set_give_up_runs(most); "opened".into() }
            _ => {
                fs.set_time(common::stamp(step as u64));
                let mut t = fs.begin(); let mut said = String::new();
                for _ in 0..1 + r.n(4) {
                    let n = format!("f{}", r.n(12));
                    let e = match fs.lookup(Some(&mut t), &root, &n) {
                        Err(_) => { let shift = [12, 12, 13, 17][r.n(4) as usize]; let fl = FileFlags(if kind == 1 && r.n(5) == 0 { r.n(3) as u8 } else { 0 }); let f = fs.create_file_flagged(&mut t, &root, &n, shift, fl); match f { Ok(f) => { if convert && fl.0 & FileFlags::NO_HISTORY.0 != 0 { unhistoried.insert(f.id()); } if convert { let _ = fs.set_attr(&mut t, &f, "user.a", Some(n.as_bytes())); } let l = [3000, 9000, 40_000, 200_000][r.n(4) as usize]; fs.write(&mut t, &f, 0, &vec![r.n(256) as u8; l]) } Err(e) => Err(e) } }
                        Ok(f) => match r.n(8) { 0 | 1 => fs.remove(&mut t, &root, &n), 2 => fs.truncate(&mut t, &f, r.n(50_000)), 3 if r.n(6) == 0 => fs.set_never_purge(&mut t, &f, r.n(3) != 0),
                            _ => { let mut e = Ok(()); for _ in 0..1 + r.n(12) { let v = r.n(256) as u8; let o = r.n(40) * 4096; e = fs.write(&mut t, &f, o, &[v; 4096]); if e.is_err() { break } } e } }
                    };
                    write!(said, "{:?} ", e.err()).unwrap();
                }
                format!("{said}commit {:?}", fs.commit(t, d))
            }
        };
        if fs.info().failed { return Err(format!("step {step}: the pool failed: {said}")); }
        let after: BTreeSet<u64> = kept(&mut fs).into_iter().collect();
        // What a commit that stays names, attributes too, is as it was. But for
        // one case, older than these tests: format 2 archives no record of a
        // file made without history when it is changed or removed, so the
        // version that was current at the conversion, or a later one, is not
        // read from an older commit once it is current no more.
        if !attributes.is_empty() {
            let current = current_files(&mut fs);
            for (c, was) in attributes.iter().filter(|(c, _)| after.contains(c)) {
                let now = attributes_at(&mut fs, *c);
                for one in was {
                    let (_, id, changed, _) = *one;
                    let lost = converted && unhistoried.contains(&id) && changed >= floor.get(&id).copied().unwrap_or(0) && current.get(&id) != Some(&changed);
                    if !lost && !now.contains(one) { return Err(format!("step {step}: the attributes of commit {c} changed: {said}")); }
                }
            }
        }
        let gone = before.difference(&after).count() as u64; if gone > 0 { seen.drops += 1; seen.dropped += gone; }
        writeln!(log, "{step} {said} gone {:?} free {}", before.difference(&after).collect::<Vec<_>>(), 0).unwrap();
        for &c in after.iter().filter(|c| !before.contains(c)) { let dir = fs.open_at(&root, c).map_err(|e| format!("open_at {e:?}"))?; let h = hash_at(&mut fs, &dir, &unhistoried)?; hashes.insert(c, h); }
        if (version == 1 || convert) && step % 20 == 0 { for &c in &after { let dir = fs.open_at(&root, c).unwrap(); if let (Ok(h), Some(w)) = (hash_at(&mut fs, &dir, &unhistoried), hashes.get(&c)) { if h != *w { return Err(format!("commit {c} changed")); } } } }
        if crash && gone > 0 { windows.push((at, fs.device().log().len(), before, after)); }
    }
    let ended = fs.checkpoint();
    if ended.is_ok() { sound(&mut fs, "at the end")?; }
    if crash {
        let events: Vec<Event> = fs.device().log().to_vec();
        let mut picks: Vec<(usize, usize)> = vec![];
        for (w, x) in windows.iter().enumerate() { let to = windows.get(w + 1).map_or(events.len(), |n| n.0).min(x.1 + 25); let span = to - x.0; if w < 3 { picks.extend((x.0..=to).step_by(1 + span / 60).map(|c| (w, c))); } else { picks.push((w, x.0 + r.n(span as u64 + 1) as usize)); } }
        for (w, cut) in picks.into_iter().take(220) {
            let style = r.n(4); let pending: BTreeSet<usize> = unflushed(&events, cut).into_iter().collect(); let _ = &pending;
            let mut q = R(r.0 ^ 77);
            let image = crash_image(&base, &events, cut, &mut |_| match style { 0 => Fate::Lost, 1 => if q.n(2) == 0 { Fate::Kept } else { Fate::Lost }, 2 => [Fate::Kept, Fate::Lost, Fate::Prefix(1 + q.n(7) as usize), Fate::Suffix(1 + q.n(7) as usize), Fate::Mixed(q.0)][q.n(5) as usize], _ => Fate::Mixed(q.n(1 << 40)) });
            let what = format!("cut at {cut} of {} style {style}", events.len());
            let mut a = Fs::open(MemDevice::from_image(image), OpenOptions::default()).map_err(|e| format!("{what}: open {e:?}"))?;
            seen.cuts += 1;
            let now = kept(&mut a); let root = a.root();
            for &c in &now { let dir = a.open_at(&root, c).map_err(|e| format!("{what}: commit {c} {e:?}"))?; let h = hash_at(&mut a, &dir, &unhistoried).map_err(|e| format!("{what}: commit {c}: {e}"))?; if (version == 1 || convert) && hashes.get(&c).is_some_and(|w| *w != h) { return Err(format!("{what}: commit {c} is not what it was")); } }
            for c in windows[w].3.iter().filter(|c| windows[w].2.contains(c)) { if cut <= windows[w].1 && !now.contains(c) && now.iter().max() > Some(c) { return Err(format!("{what}: commit {c} is gone and was never given up")); } }
            sound(&mut a, &what)?;
            // It goes on: filled again, and every block found an owner.
            for n in 0..6 { let mut t = a.begin(); let name = format!("n{n}"); let e = a.create_file_with(&mut t, &root, &name, 12).and_then(|f| a.write(&mut t, &f, 0, &vec![5; 100_000])); if e.is_err() || a.commit(t, Durability::Durable).is_err() { break } }
            if a.info().failed { return Err(format!("{what}: failed when it went on")); }
            a.checkpoint().ok(); sound(&mut a, &format!("{what}, gone on"))?;
        }
    }
    Ok(())
}
/// A file's name by number, its id, the version and its attribute.
type Attribute = (u32, u64, u64, Option<Vec<u8>>);
/// The files of commit `c` and their attributes.
fn attributes_at<D: BlockDevice>(fs: &mut Fs<D>, c: u64) -> Vec<Attribute> {
    let root = fs.root();
    let mut out = Vec::new();
    let Ok(dir) = fs.open_at(&root, c) else { return out };
    for n in 0..12 {
        if let Ok(file) = fs.lookup(None, &dir, &format!("f{n}")) {
            let changed = fs.stat(None, &file).map_or(0, |stat| stat.changed);
            out.push((n, file.id(), changed, fs.get_attr(None, &file, "user.a").unwrap_or(None)));
        }
    }
    out
}
/// The files the head names, and the version of each.
fn current_files<D: BlockDevice>(fs: &mut Fs<D>) -> BTreeMap<u64, u64> {
    let root = fs.root();
    let mut out = BTreeMap::new();
    for n in 0..12 {
        if let Ok(file) = fs.lookup(None, &root, &format!("f{n}"))
            && let Ok(stat) = fs.stat(None, &file)
        {
            out.insert(file.id(), stat.changed);
        }
    }
    out
}
fn seeds(version: u32, convert: bool, to: u64, crash: bool) {
    let mut seen = Seen { drops: 0, dropped: 0, cuts: 0, converted: 0, unhistoried: 0 };
    for seed in 1..=to {
        let mut log = String::new();
        if let Err(error) = run(seed, version, convert, crash, &mut log, &mut seen) {
            panic!("format {version}, converting {convert}, seed {seed}, crash {crash}: {error}\n{log}");
        }
    }
    assert!(seen.drops > 0 && (!crash || seen.cuts > 0), "no history was given up");
    assert!(!convert || seen.converted * 2 > to, "{} pools of {to} were converted", seen.converted);
}

/// The history that found a version of format 2 left without its content
/// (`docs/filesystem-format.md` 14.5).
#[test]
fn seed_59_of_format_2() {
    let mut seen = Seen { drops: 0, dropped: 0, cuts: 0, converted: 0, unhistoried: 0 };
    let mut log = String::new();
    if let Err(error) = run(59, 2, false, true, &mut log, &mut seen) {
        panic!("{error}\n{log}");
    }
}

/// A history that makes files without history and converts the pool.
#[test]
fn seed_13_converts_a_pool_with_files_without_history() {
    for crash in [false, true] {
        let mut seen = Seen { drops: 0, dropped: 0, cuts: 0, converted: 0, unhistoried: 0 };
        let mut log = String::new();
        if let Err(error) = run(13, 1, true, crash, &mut log, &mut seen) {
            panic!("{error}\n{log}");
        }
        assert!(seen.unhistoried > 0, "no file without history was converted");
    }
}

#[test]
fn histories_on_full_pools() {
    let long = std::env::var_os("NACRE_LONG").is_some_and(|v| !v.is_empty());
    for version in [1, 2] {
        seeds(version, false, if long { 300 } else { 12 }, false);
        seeds(version, false, if long { 60 } else { 2 }, true);
    }
    seeds(1, true, if long { 300 } else { 12 }, false);
    seeds(1, true, if long { 60 } else { 2 }, true);
}
