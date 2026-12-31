//! Histories of several transactions at once over a few names, some long, from
//! a seed each. Only a transaction that another commit overtook may find a
//! thing gone or changed, and its commit says so; the check finds nothing.

mod common;
use common::options;
use nacre_fs::format::VERSION_2;
use nacre_fs::*;

struct R(u64);
impl R { fn n(&mut self, m: u64) -> u64 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; (self.0 >> 11) % m } }
fn name(r: &mut R) -> String { let n = r.n(40); let l = [2, 2, 2, 30, 120, 255][(n % 6) as usize]; format!("{:0l$}", n) }
fn content<D: BlockDevice>(fs: &mut Fs<D>, mut t: Option<&mut Txn>, dir: &Handle) -> Result<(), String> {
    for e in fs.list(t.as_deref_mut(), dir, None, 1000).map_err(|e| format!("list {e:?}"))? {
        let w = |what: &str, x: Error| format!("{what} {x:?} of {:?}", e.name.trim_start_matches('0'));
        let h = fs.lookup(t.as_deref_mut(), dir, &e.name).map_err(|x| w("lookup", x))?;
        let s = fs.stat(t.as_deref_mut(), &h).map_err(|x| w("stat", x))?;
        if s.kind == Kind::File { fs.read(t.as_deref_mut(), &h, 0, 1 << 20).map_err(|x| w("read", x))?; }
        fs.attrs(t.as_deref_mut(), &h).map_err(|x| w("attrs", x))?;
    }
    Ok(())
}
fn run(seed: u64, version: u32) -> Result<(), String> {
    let mut r = R(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut fs = Fs::format(FaultDevice::new(8192), FormatOptions { version, ..options() }).unwrap();
    let root = fs.root();
    let mut open: Vec<Txn> = Vec::new();
    for _ in 0..160 {
        if open.is_empty() || (open.len() < 3 && r.n(6) == 0) {
            open.push(fs.begin());
            r.n(4);
            continue;
        }
        let i = r.n(open.len() as u64) as usize;
        match r.n(14) {
            0 => fs.abort(open.swap_remove(i)),
            1 | 2 => {
                let txn = open.swap_remove(i);
                let durability = if r.n(3) == 0 { Durability::Durable } else { Durability::Atomic };
                if let Err(e) = fs.commit(txn, durability)
                    && e != Error::Conflict
                {
                    return Err(format!("commit: {e:?}"));
                }
            }
            3 => content(&mut fs, None, &root).map_err(|e| format!("head: {e}"))?,
            4 => {
                if let Err(e) = content(&mut fs, Some(&mut open[i]), &root) {
                    let commit = fs.commit(open.swap_remove(i), Durability::Atomic).map(|_| ());
                    if !(e.contains("NotFound") || e.contains("Conflict")) || commit != Err(Error::Conflict) {
                        return Err(format!("in a transaction: {e}, then commit {commit:?}"));
                    }
                }
            }
            5 => {
                let after = name(&mut r);
                let from_start = r.n(3) == 0;
                let most = 1 + r.n(12) as usize;
                let _ = fs.list(Some(&mut open[i]), &root, (!from_start).then_some(after.as_str()), most);
            }
            k => {
                let n = name(&mut r);
                let t = &mut open[i];
                let times = 1 + r.n(6);
                for _ in 0..times {
                    change(&mut fs, t, &root, &n, k, &mut r);
                }
            }
        }
    }
    drop(open);
    fs.checkpoint().map_err(|e| format!("checkpoint: {e:?}"))?;
    content(&mut fs, None, &root).map_err(|e| format!("head at the end: {e}"))?;
    let report = fs.check().map_err(|e| format!("check: {e:?}"))?;
    if !report.errors.is_empty() {
        return Err(format!("check: {:?}", report.errors).chars().take(300).collect());
    }
    Ok(())
}

/// One change to the name `n`, made or not as it happens to be possible.
fn change(fs: &mut Fs<FaultDevice>, t: &mut Txn, root: &Handle, n: &str, k: u64, r: &mut R) {
    let Ok(f) = fs.lookup(Some(t), root, n) else {
        let shift = [12, 13, 17][r.n(3) as usize];
        let flags = FileFlags(u8::from(r.n(8) == 0));
        let _ = fs.create_file_flagged(t, root, n, shift, flags);
        return;
    };
    match (k + r.n(9)) % 8 {
        0 | 1 => {
            let length = [1, 1023, 1024, 1025, 2048, 2049, 4096, 9000, 140_000][r.n(9) as usize];
            let at = r.n(9000);
            let _ = fs.write(t, &f, at, &vec![r.n(256) as u8; length]);
        }
        2 => {
            let size = r.n(20_000);
            let _ = fs.truncate(t, &f, size);
        }
        3 => {
            let length = [0, 5, 1023, 1024, 1025, 4096][r.n(6) as usize];
            let value = vec![r.n(256) as u8; length];
            let which = r.n(3);
            let set = r.n(4) != 0;
            let _ = fs.set_attr(t, &f, ["user.a", "user.b", "user.c"][which as usize], set.then_some(&value[..]));
        }
        4 => drop(fs.remove(t, root, n)),
        5 => {
            let to = name(r);
            let _ = fs.rename(t, root, n, root, &to);
        }
        6 => {
            let to = name(r);
            let _ = fs.link(t, &f, root, &to);
        }
        _ => {
            let at = r.n(9000);
            let _ = fs.read(Some(t), &f, at, 5000);
        }
    }
}

#[test]
fn only_an_overtaken_transaction_finds_anything_wrong() {
    for version in [1, VERSION_2] {
        for seed in 1..=if common::short() { 150 } else { 700 } {
            if let Err(e) = run(seed, version) {
                panic!("version {version}, seed {seed}: {e}");
            }
        }
    }
}
