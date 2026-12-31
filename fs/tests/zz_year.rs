//! Temporary, not for merging: a year of use, and the runs of free space it leaves.
use nacre_fs::*;
struct R(u64);
impl R {
    fn n(&mut self, m: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % m
    }
}
const START: i64 = 1_800_000_000;
#[test]
fn half_full_1gib() {
    year(1, 50);
}
#[test]
fn nearly_full_1gib() {
    year(1, 95);
}
#[test]
fn half_full_4gib() {
    year(4, 50);
}
#[test]
fn nearly_full_4gib() {
    year(4, 95);
}

fn year(gib: u64, full: u64) {
    let (database, days) = (12u8, 365i64);
    let blocks = gib * (256 << 10);
    let mut r = R(0x9e37_79b9_7f4a_7c15 ^ full ^ u64::from(database) << 8);
    let mut fs = Fs::format(MemDevice::new(blocks), FormatOptions::default()).unwrap();
    let root = fs.root();
    let target = blocks * 4096 * full / 100;
    let buffer = vec![7u8; 100 << 20];
    let mut files: Vec<(u64, u64, u8)> = Vec::new();
    let (mut live, mut next, mut clock) = (0u64, 0u64, 0);
    let (mut db_tried, mut db_refused, mut tried, mut refused) = (0u64, 0u64, 0u64, 0u64);
    let db_size = blocks * 4096 / 10;
    let mut db = None;
    let per_day = gib * (40u64 << 30) / 365;
    let mut most = 0;
    for day in 0..days {
        let mut at = START + day * 86400 + 9 * 3600;
        let mut set = |fs: &mut Fs<MemDevice>, at: i64| {
            clock += 1;
            fs.set_time(Stamp { boot: [7; 16], monotonic: clock, wall: Some(at) });
        };
        set(&mut fs, at);
        if database != 0 && day == 0 {
            let mut txn = fs.begin();
            let file = fs.create_file_with(&mut txn, &root, "db", database).unwrap();
            let mut done = 0;
            while done < db_size {
                fs.write(&mut txn, &file, done, &buffer[..1 << 20]).unwrap();
                done += 1 << 20;
            }
            fs.commit(txn, Durability::Durable).unwrap();
            db = Some(file);
        }
        let mut written = 0;
        let mut ops = 0u64;
        while written < per_day {
            at += 20;
            set(&mut fs, at);
            if let Some(file) = db {
                let mut txn = fs.begin();
                if (0..8).all(|_| fs.write(&mut txn, &file, r.n(db_size >> 12) << 12, &buffer[..4096]).is_ok()) {
                    db_tried += 1;
                    if fs.commit(txn, Durability::Atomic).is_err() { db_refused += 1; }
                }
            }
            let what = r.n(1000);
            let (class, size) = match what {
                0..600 => (0u8, 500 + r.n(64 << 10)),
                600..880 => (1, 4096 + r.n(400 << 10) + if r.n(20) == 0 { r.n(4 << 20) } else { 0 }),
                880..995 => (2, (1 << 20) + r.n(5 << 20)),
                _ => (3, (5 << 20) + r.n(90 << 20)),
            };
            let again = class == 1 && r.n(2) == 0;
            let pick = if again { files.iter().enumerate().filter(|f| f.1.2 == 1).map(|f| f.0).nth(r.n(200) as usize) } else { None };
            let mut removed = false;
            while live + size > target && !files.is_empty() {
                let at = r.n(files.len() as u64) as usize;
                if Some(at) == pick { continue; }
                if files[at].2 == 2 && r.n(3) != 0 { continue; }
                let (name, size, _) = files[at];
                let mut txn = fs.begin();
                if fs.remove(&mut txn, &root, &name.to_string()).and_then(|()| fs.commit(txn, Durability::Atomic)).is_err() { break; }
                files.swap_remove(at);
                live -= size;
                removed = true;
                if pick.is_some() { break; }
            }
            let pick = pick.filter(|&p| !removed && p < files.len() && files[p].2 == 1);
            let (name, old) = match pick { Some(p) => (files[p].0, files[p].1), None => { next += 1; (next, 0) } };
            let done = (|| {
                let mut txn = fs.begin();
                let file = if pick.is_some() { fs.lookup(Some(&mut txn), &root, &name.to_string())? } else { fs.create_file(&mut txn, &root, &name.to_string())? };
                if size < old { fs.truncate(&mut txn, &file, 0)?; }
                let mut off = 0;
                for piece in buffer[..size as usize].chunks(1 << 20) {
                    fs.write(&mut txn, &file, off, piece)?;
                    off += piece.len() as u64;
                }
                fs.commit(txn, Durability::Atomic)?;
                Ok::<_, Error>(())
            })();
            written += size;
            ops += 1;
            tried += 1;
            match done {
                Ok(()) => {
                    live = live - old + size;
                    match pick { Some(p) => files[p].1 = size, None => files.push((name, size, class)) }
                }
                Err(Error::NoSpace) => refused += 1,
                Err(e) => panic!("{e:?}"),
            }
            if ops % 16 == 0 { let _ = fs.checkpoint(); }
        }
        at += 60;
        set(&mut fs, at);
        let _ = fs.checkpoint();
        fs.apply_retention(WallClock::Confirmed(at + 1), 100).unwrap();
        fs.checkpoint().unwrap();
        let i = fs.info();
        most = most.max(fs.free_pieces());
        if day % 15 == 14 || day == days - 1 {
            println!("{gib} GiB {full}% day {day}: runs {} (most {most}); database {db_refused} of {db_tried} refused; files {refused} of {tried}; free {} MiB, waiting {} MiB, live {} MiB, {} commits", fs.free_pieces(), i.free_blocks >> 8, i.waiting_blocks >> 8, live >> 20, fs.commits().unwrap().len());
        }
    }
}
