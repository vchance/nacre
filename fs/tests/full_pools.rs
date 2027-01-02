//! Random histories on pools small enough to be full, so that history is
//! given up again and again: every commit that stays reads as it did, the
//! pool is sound, and a power cut leaves it so. A few seeds here; many with
//! `NACRE_LONG`, as the daily run sets it.

mod common;
use common::options;
use nacre_fs::device::{Event, Fate, crash_image};
use nacre_fs::*;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};
struct R(u64);
impl R { fn n(&mut self, m: u64) -> u64 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; (self.0 >> 11) % m } }
/// What the files `dir` names hold, their facts and attributes, in one number.
fn hash_at<D: BlockDevice>(fs: &mut Fs<D>, dir: &Handle) -> Result<u64, String> {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for e in fs.list(None, dir, None, 10_000).map_err(|e| format!("list {e:?}"))? {
        let f = fs.lookup(None, dir, &e.name).map_err(|x| format!("lookup {x:?}"))?;
        e.name.hash(&mut h);
        format!("{:?}", fs.stat(None, &f).map_err(|x| format!("stat {} {x:?}", e.name))?).hash(&mut h);
        fs.get_attr(None, &f, "user.a").map_err(|x| format!("attribute of {} {x:?}", e.name))?.hash(&mut h);
        match fs.read(None, &f, 0, 1 << 20) {
            Ok(b) => b.hash(&mut h),
            Err(Error::NoHistory) => {}
            Err(x) => return Err(format!("read {} {x:?}", e.name)),
        }
    }
    Ok(h.finish())
}
fn kept<D: BlockDevice>(fs: &mut Fs<D>) -> Vec<u64> {
    fs.commits().unwrap().iter().map(|c| c.sequence).collect()
}
fn sound<D: BlockDevice>(fs: &mut Fs<D>, what: &str) -> Result<(), String> {
    let r = fs.check().map_err(|e| format!("{what}: check {e:?}"))?;
    if r.ok() { Ok(()) } else { Err(format!("{what}: {:?}", r.errors)) }
}
#[derive(Default)]
struct Seen { drops: u64, dropped: u64, cuts: u64 }
/// Where in the log history was given up, and the commits before and after.
struct Window { from: usize, to: usize, before: BTreeSet<u64>, after: BTreeSet<u64> }

/// A transaction of a few changes to a few files, by the dice.
fn change<D: BlockDevice>(fs: &mut Fs<D>, r: &mut R, kind: u64, step: u64, d: Durability) -> String {
    let root = fs.root();
    fs.set_time(common::stamp(step));
    let mut t = fs.begin();
    let mut said = String::new();
    for _ in 0..1 + r.n(4) {
        let n = format!("f{}", r.n(12));
        let e = match fs.lookup(Some(&mut t), &root, &n) {
            Err(_) => {
                let shift = [12, 12, 13, 17][r.n(4) as usize];
                let marks = FileFlags(if kind == 1 && r.n(5) == 0 { r.n(3) as u8 } else { 0 });
                fs.create_file_flagged(&mut t, &root, &n, shift, marks).and_then(|f| {
                    fs.set_attr(&mut t, &f, "user.a", Some(n.as_bytes()))?;
                    let l = [3000, 9000, 40_000, 200_000][r.n(4) as usize];
                    fs.write(&mut t, &f, 0, &vec![r.n(256) as u8; l])
                })
            }
            Ok(f) => match r.n(8) {
                0 | 1 => fs.remove(&mut t, &root, &n),
                2 => fs.truncate(&mut t, &f, r.n(50_000)),
                3 if r.n(6) == 0 => fs.set_never_purge(&mut t, &f, r.n(3) != 0),
                _ => (0..1 + r.n(12)).try_for_each(|_| {
                    let (v, o) = (r.n(256) as u8, r.n(40) * 4096);
                    fs.write(&mut t, &f, o, &[v; 4096])
                }),
            },
        };
        write!(said, "{:?} ", e.err()).unwrap();
    }
    format!("{said}commit {:?}", fs.commit(t, d))
}

fn run(seed: u64, crash: bool, log: &mut String, seen: &mut Seen) -> Result<(), String> {
    let mut r = R(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let blocks = [300, 420, 700, 1500][r.n(4) as usize];
    let kind = r.n(4);
    let base = Fs::format(MemDevice::new(blocks), options()).unwrap().into_device().into_image();
    let mut fs = Fs::open(FaultDevice::from_image(base.clone()), OpenOptions::default()).unwrap();
    // Some pools will not give up a commit whose blocks lie too far apart.
    let most = if r.n(3) == 0 { 1 + r.n(6) } else { u64::MAX };
    fs.set_give_up_runs(most);
    let root = fs.root();
    let mut hashes: BTreeMap<u64, u64> = BTreeMap::new();
    let mut pins = 0;
    let mut windows: Vec<Window> = Vec::new();
    for step in 0..if crash { 140 } else { 260 } {
        let before: BTreeSet<u64> = kept(&mut fs).into_iter().collect();
        let at = fs.device().log().len();
        let d = if r.n(3) == 0 { Durability::Durable } else { Durability::Atomic };
        let said = match r.n(20) {
            0 => {
                let all = kept(&mut fs);
                let c = all[r.n(all.len() as u64) as usize];
                pins += 1;
                let done = if pins % 5 < 3 { fs.pin(&format!("p{}", pins % 3), c) } else { fs.unpin(&format!("p{}", r.n(3))) };
                format!("pin {done:?}")
            }
            1 => {
                let all = kept(&mut fs);
                let c = all[r.n(all.len() as u64) as usize];
                let (would, did) = (fs.would_free(c), fs.drop_commit(c));
                if let (Ok(would), Ok(did)) = (&would, &did) && would != did {
                    return Err(format!("would_free {would}, freed {did}"));
                }
                format!("drop {would:?} {did:?}")
            }
            2 if kind == 3 => {
                let tier = |age, interval| Tier { age, interval };
                let other = Retention([tier(5, 0), tier(60, 10), tier(200, 50), tier(0, 0)]);
                fs.set_retention(if r.n(2) == 0 { Retention::DEFAULT } else { other }).unwrap();
                format!("retention {:?}", fs.apply_retention(WallClock::Confirmed(step as i64 + 5), 30))
            }
            3 => format!("checkpoint {:?}", fs.checkpoint().map(|_| ())),
            4 if !crash => {
                let _ = fs.checkpoint();
                sound(&mut fs, "running")?;
                let image = fs.device().image().to_vec();
                fs = Fs::open(FaultDevice::from_image(image), OpenOptions::default()).map_err(|e| format!("open {e:?}"))?;
                fs.set_give_up_runs(most);
                "opened".into()
            }
            _ => change(&mut fs, &mut r, kind, step as u64, d),
        };
        if fs.info().failed {
            return Err(format!("step {step}: the pool failed: {said}"));
        }
        let after: BTreeSet<u64> = kept(&mut fs).into_iter().collect();
        let gone: Vec<u64> = before.difference(&after).copied().collect();
        seen.drops += u64::from(!gone.is_empty());
        seen.dropped += gone.len() as u64;
        writeln!(log, "{step} {said} gone {gone:?}").unwrap();
        // What a commit that stays names is as it was, attributes too.
        for &c in after.iter().filter(|c| !before.contains(c) || step % 20 == 0) {
            let dir = fs.open_at(&root, c).map_err(|e| format!("open_at {e:?}"))?;
            let now = hash_at(&mut fs, &dir)?;
            if *hashes.entry(c).or_insert(now) != now {
                return Err(format!("step {step}: commit {c} changed: {said}"));
            }
        }
        if crash && !gone.is_empty() {
            windows.push(Window { from: at, to: fs.device().log().len(), before, after });
        }
    }
    if fs.checkpoint().is_ok() {
        sound(&mut fs, "at the end")?;
    }
    if crash {
        cuts(&mut r, &base, fs.device().log(), &windows, &hashes, seen)?;
    }
    Ok(())
}

/// Cuts the power around the places where history was given up.
fn cuts(r: &mut R, base: &[u8], events: &[Event], windows: &[Window], hashes: &BTreeMap<u64, u64>, seen: &mut Seen) -> Result<(), String> {
    let mut picks: Vec<(usize, usize)> = Vec::new();
    for (w, x) in windows.iter().enumerate() {
        let to = windows.get(w + 1).map_or(events.len(), |n| n.from).min(x.to + 25);
        let span = to - x.from;
        if w < 3 {
            picks.extend((x.from..=to).step_by(1 + span / 60).map(|c| (w, c)));
        } else {
            picks.push((w, x.from + r.n(span as u64 + 1) as usize));
        }
    }
    for (w, cut) in picks.into_iter().take(220) {
        let style = r.n(4);
        let mut q = R(r.0 ^ 77);
        let image = crash_image(base, events, cut, &mut |_| match style {
            0 => Fate::Lost,
            1 => [Fate::Kept, Fate::Lost][q.n(2) as usize],
            2 => [Fate::Kept, Fate::Lost, Fate::Prefix(1 + q.n(7) as usize), Fate::Suffix(1 + q.n(7) as usize), Fate::Mixed(q.0)][q.n(5) as usize],
            _ => Fate::Mixed(q.n(1 << 40)),
        });
        let what = format!("cut at {cut} of {} style {style}", events.len());
        let mut a = Fs::open(MemDevice::from_image(image), OpenOptions::default()).map_err(|e| format!("{what}: open {e:?}"))?;
        seen.cuts += 1;
        let now = kept(&mut a);
        let root = a.root();
        for &c in &now {
            let dir = a.open_at(&root, c).map_err(|e| format!("{what}: commit {c} {e:?}"))?;
            let h = hash_at(&mut a, &dir).map_err(|e| format!("{what}: commit {c}: {e}"))?;
            if hashes.get(&c).is_some_and(|w| *w != h) {
                return Err(format!("{what}: commit {c} is not what it was"));
            }
        }
        let window = &windows[w];
        for c in window.after.iter().filter(|c| window.before.contains(c)) {
            if cut <= window.to && !now.contains(c) && now.iter().max() > Some(c) {
                return Err(format!("{what}: commit {c} is gone and was never given up"));
            }
        }
        sound(&mut a, &what)?;
        // It goes on: filled again, and every block found an owner.
        for n in 0..6 {
            let mut t = a.begin();
            let made = a.create_file_with(&mut t, &root, &format!("n{n}"), 12).and_then(|f| a.write(&mut t, &f, 0, &vec![5; 100_000]));
            if made.is_err() || a.commit(t, Durability::Durable).is_err() {
                break;
            }
        }
        if a.info().failed {
            return Err(format!("{what}: failed when it went on"));
        }
        a.checkpoint().ok();
        sound(&mut a, &format!("{what}, gone on"))?;
    }
    Ok(())
}

fn seeds(to: u64, crash: bool) {
    let mut seen = Seen::default();
    for seed in 1..=to {
        let mut log = String::new();
        if let Err(error) = run(seed, crash, &mut log, &mut seen) {
            panic!("seed {seed}, crash {crash}: {error}\n{log}");
        }
    }
    println!("{} commits given up, in {} steps; {} cuts", seen.dropped, seen.drops, seen.cuts);
    assert!(seen.drops > 0 && (!crash || seen.cuts > 0), "no history was given up");
}

#[test]
fn histories_on_full_pools() {
    let long = std::env::var_os("NACRE_LONG").is_some_and(|v| !v.is_empty());
    seeds(if long { 600 } else { 24 }, false);
    seeds(if long { 120 } else { 4 }, true);
}
