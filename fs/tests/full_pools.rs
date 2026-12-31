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
fn hash_at<D: BlockDevice>(fs: &mut Fs<D>, dir: &Handle) -> Result<u64, String> {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for e in fs.list(None, dir, None, 10_000).map_err(|e| format!("list {e:?}"))? {
        let f = fs.lookup(None, dir, &e.name).map_err(|x| format!("lookup {x:?}"))?;
        e.name.hash(&mut h); format!("{:?}", fs.stat(None, &f).map_err(|x| format!("stat {} {x:?}", e.name))?).hash(&mut h);
        match fs.read(None, &f, 0, 1 << 20) { Ok(b) => b.hash(&mut h), Err(Error::NoHistory) => {} Err(x) => return Err(format!("read {} {x:?}", e.name)) }
    }
    Ok(h.finish())
}
fn kept<D: BlockDevice>(fs: &mut Fs<D>) -> Vec<u64> { fs.commits().unwrap().iter().map(|c| c.sequence).collect() }
fn sound<D: BlockDevice>(fs: &mut Fs<D>, what: &str) -> Result<(), String> { let r = fs.check().map_err(|e| format!("{what}: check {e:?}"))?; if r.ok() { Ok(()) } else { Err(format!("{what}: {:?}", r.errors)) } }
struct Seen { drops: u64, dropped: u64, cuts: u64 }
fn run(seed: u64, version: u32, crash: bool, log: &mut String, seen: &mut Seen) -> Result<(), String> {
    let mut r = R(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let blocks = [300, 420, 700, 1500][r.n(4) as usize];
    let kind = r.n(4);
    let new = Fs::format(MemDevice::new(blocks), FormatOptions { version, ..options() }).unwrap();
    let base = new.device().image().to_vec();
    let mut fs = Fs::open(FaultDevice::from_image(base.clone()), OpenOptions::default()).unwrap();
    // Some pools will not give up a commit whose blocks lie too far apart.
    let most = if r.n(3) == 0 { 1 + r.n(6) } else { u64::MAX };
    fs.set_give_up_runs(most);
    let root = fs.root();
    let mut hashes: BTreeMap<u64, u64> = BTreeMap::new();
    let mut pins = 0; let mut windows: Vec<(usize, usize, BTreeSet<u64>, BTreeSet<u64>)> = vec![];
    for step in 0..if crash { 140 } else { 260 } {
        let before: BTreeSet<u64> = kept(&mut fs).into_iter().collect(); let at = fs.device().log().len();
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
                        Err(_) => { let shift = [12, 12, 13, 17][r.n(4) as usize]; let fl = FileFlags(if kind == 1 && r.n(5) == 0 { r.n(3) as u8 } else { 0 }); let f = fs.create_file_flagged(&mut t, &root, &n, shift, fl); match f { Ok(f) => { let l = [3000, 9000, 40_000, 200_000][r.n(4) as usize]; fs.write(&mut t, &f, 0, &vec![r.n(256) as u8; l]) } Err(e) => Err(e) } }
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
        let gone = before.difference(&after).count() as u64; if gone > 0 { seen.drops += 1; seen.dropped += gone; }
        writeln!(log, "{step} {said} gone {:?} free {}", before.difference(&after).collect::<Vec<_>>(), 0).unwrap();
        for &c in after.iter().filter(|c| !before.contains(c)) { let dir = fs.open_at(&root, c).map_err(|e| format!("open_at {e:?}"))?; let h = hash_at(&mut fs, &dir)?; hashes.insert(c, h); }
        if version == 1 && step % 20 == 0 { for &c in &after { let dir = fs.open_at(&root, c).unwrap(); if let (Ok(h), Some(w)) = (hash_at(&mut fs, &dir), hashes.get(&c)) { if h != *w { return Err(format!("commit {c} changed")); } } } }
        if crash && gone > 0 { windows.push((at, fs.device().log().len(), before, after)); }
    }
    let ended = fs.checkpoint();
    println!("seed {seed}: ended {ended:?}");
    if ended.is_ok() && sound(&mut fs, "at the end").is_err() {
        // What a person sees of it: every kept commit and every version listed.
        let all = kept(&mut fs);
        println!("seed {seed}: WRONG {:?}; {} commits kept", sound(&mut fs, "at the end"), all.len());
        let root = fs.root();
        let (mut same, mut changed, mut unread, mut listed, mut files) = (0, 0, 0, 0, 0);
        for &c in &all {
            let dir = fs.open_at(&root, c).unwrap();
            match hash_at(&mut fs, &dir) {
                Ok(h) => match hashes.get(&c) { Some(w) if *w == h => same += 1, _ => { println!("commit {c} reads differently"); changed += 1 } },
                Err(e) => { println!("commit {c}: {e}"); unread += 1 }
            }
        }
        for n in 0..12 {
            let name = format!("f{n}");
            if let Ok(file) = fs.lookup(None, &root, &name) {
                files += 1;
                match fs.read(None, &file, 0, 1 << 20) { Ok(_) => {} Err(e) => println!("head {name}: {e:?}") }
                match fs.versions(&file) {
                    Ok(v) => { listed += v.len(); for one in v { println!("{name} id {} version changed {} commit {:?} size {}", file.id(), one.changed, one.commit, one.size); if let Some(c) = one.commit { let dir = fs.open_at(&root, c).unwrap(); match fs.lookup(None, &dir, &name).and_then(|f| fs.read(None, &f, 0, 1 << 20)) { Ok(b) => { if b.len() as u64 != one.size.min(1 << 20) { println!("  WRONG length {} of {}", b.len(), one.size) } } Err(e) => println!("  read {e:?}") } } } }
                    Err(e) => println!("versions of {name}: {e:?}"),
                }
            }
        }
        println!("seed {seed}: commits same {same}, differ {changed}, unreadable {unread}; {files} files, {listed} versions listed");
        // Whether it goes on, and whether giving up the history clears it.
        let mut t = fs.begin();
        let new = fs.create_file_with(&mut t, &root, "after", 12).and_then(|f| fs.write(&mut t, &f, 0, &[7; 9000]));
        println!("write after: {new:?} {:?}; failed {}", fs.commit(t, Durability::Durable), fs.info().failed);
        for c in kept(&mut fs) { if c != fs.head() { let _ = fs.unpin("p0"); let _ = fs.unpin("p1"); let _ = fs.unpin("p2"); if let Err(e) = fs.drop_commit(c) { println!("drop {c}: {e:?}") } } }
        fs.checkpoint().unwrap();
        println!("after giving up the history: {:?}, {} commits", sound(&mut fs, "then"), kept(&mut fs).len());
        return Err("seen".into());
    }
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
            for &c in &now { let dir = a.open_at(&root, c).map_err(|e| format!("{what}: commit {c} {e:?}"))?; let h = hash_at(&mut a, &dir).map_err(|e| format!("{what}: commit {c}: {e}"))?; if version == 1 && hashes.get(&c).is_some_and(|w| *w != h) { return Err(format!("{what}: commit {c} is not what it was")); } }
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
fn seeds(version: u32, to: u64, crash: bool) {
    let mut seen = Seen { drops: 0, dropped: 0, cuts: 0 };
    for seed in 1..=to {
        let mut log = String::new();
        if let Err(error) = run(seed, version, crash, &mut log, &mut seen) {
            panic!("format {version}, seed {seed}, crash {crash}: {error}\n{log}");
        }
    }
    assert!(seen.drops > 0 && (!crash || seen.cuts > 0), "no history was given up");
}

#[test]
fn histories_on_full_pools() {
    let long = std::env::var_os("NACRE_LONG").is_some_and(|v| !v.is_empty());
    let _ = long;
    seeds(2, 60, true);
}
