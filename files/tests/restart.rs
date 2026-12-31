//! Temporary: what a save and a restart see when giving up one commit takes
//! more memory than the service has. The pool is in a file, so that it is the
//! same pool for one process after another.

mod budget;

use budget::said;
use nacre_files::open::GIVE_UP_RUNS;
use nacre_files::proto::{BUFFER, DURABLE, ROOT_HANDLE, SESSIONS, kind, op, status};
use nacre_files::service::{Clock, Config, Service};
use nacre_fs::device::{BlockDevice, DeviceError, DeviceInfo, FileDevice};
use nacre_fs::{Durability, FormatOptions, Fs, Retention, Rights, Stamp, WallClock};

/// The file, shared: the service wants a device it can copy.
#[derive(Clone)]
struct Shared(std::rc::Rc<std::cell::RefCell<FileDevice>>);

impl BlockDevice for Shared {
    fn info(&self) -> DeviceInfo {
        self.0.borrow().info()
    }
    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        self.0.borrow_mut().read(block, buffer)
    }
    fn write(&mut self, block: u64, data: &[u8], fua: bool) -> Result<(), DeviceError> {
        self.0.borrow_mut().write(block, data, fua)
    }
    fn flush(&mut self) -> Result<(), DeviceError> {
        self.0.borrow_mut().flush()
    }
}

const ONES: u64 = 240_000;
const TWOS: u64 = 320_000;
const NOW: i64 = 1_800_000_000;
const MADE: i64 = NOW - 500 * 86_400;

fn settle(fs: &mut Fs<FileDevice>) {
    let mut n = 0;
    while n < 4 || (n < 64 && fs.info().waiting_blocks > 1000) {
        let (mut txn, root) = (fs.begin(), fs.root());
        fs.create_file(&mut txn, &root, &format!("s{}.{n}", fs.head())).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        n += 1;
    }
}

fn create(fs: &mut Fs<FileDevice>, name: &str, shift: u8) -> nacre_fs::Handle {
    let root = fs.root();
    let mut txn = fs.begin();
    let file = fs.create_file_with(&mut txn, &root, name, shift).unwrap();
    fs.commit(txn, Durability::Atomic).unwrap();
    file
}

/// Writes chunk `n * step` of `file`, for `n` in `part`.
fn write(fs: &mut Fs<FileDevice>, (file, shift): (&nacre_fs::Handle, u8), step: u64, part: core::ops::Range<u64>) {
    let chunk = vec![0; 1 << shift];
    let mut txn = fs.begin();
    for n in part {
        fs.write(&mut txn, file, (n * step) << shift, &chunk).unwrap();
    }
    fs.commit(txn, Durability::Atomic).unwrap();
}

/// Files with every second chunk written again, which leaves a hole of a chunk
/// each. A few chunks of one, then of the next, each written down before the
/// other's: their holes lie mixed in the map.
fn pieces(fs: &mut Fs<FileDevice>, files: &[(&str, u8, u64)]) {
    const BATCHES: u64 = 2048;
    let handles: Vec<_> = files.iter().map(|&(name, shift, runs)| (create(fs, name, shift), shift, runs)).collect();
    for step in [1, 2] {
        for batch in 0..BATCHES {
            for (file, shift, runs) in &handles {
                let count = 2 * runs / step;
                let each = count.div_ceil(BATCHES);
                write(fs, (file, *shift), step, (batch * each).min(count)..((batch + 1) * each).min(count));
                fs.checkpoint().unwrap();
            }
        }
    }
}

fn drop_all_but_head(fs: &mut Fs<FileDevice>) {
    for commit in fs.commits().unwrap() {
        if commit.sequence != fs.head() {
            fs.drop_commit(commit.sequence).unwrap();
        }
    }
    settle(fs);
}

fn prepare(path: &std::path::Path) {
    let held_runs = GIVE_UP_RUNS - 500;
    let device = FileDevice::create(path, ONES * 4 + TWOS * 7 + held_runs * 5 + 200_000).unwrap();
    let options = FormatOptions { pool: *b"file bound pool!", retention: Retention::DEFAULT, ..FormatOptions::default() };
    let mut fs = Fs::format(device, options).unwrap();
    fs.set_time(Stamp { boot: [7; 16], monotonic: 1, wall: Some(MADE) });
    pieces(&mut fs, &[("ones", 12, ONES), ("twos", 13, TWOS)]);
    drop_all_but_head(&mut fs);
    pieces(&mut fs, &[("held", 12, held_runs / 2)]);
    drop_all_but_head(&mut fs);
    drop_all_but_head(&mut fs);
    let (mut txn, root) = (fs.begin(), fs.root());
    fs.remove(&mut txn, &root, "held").unwrap();
    fs.commit(txn, Durability::Durable).unwrap();
}

/// One run of the service: a durable save named `save`, then time goes by.
fn serve(path: &std::path::Path, save: &str, early: bool) {
    budget::bound();
    let (mut fs, how) = nacre_files::open::open_pool(Shared(std::rc::Rc::new(std::cell::RefCell::new(FileDevice::open(path, false).unwrap()))), None).unwrap_or_else(|_| panic!("the pool does not open"));
    println!("opened {how:?}: {} commits", fs.commits().unwrap().len());
    said("opened");
    if !early {
        fs.set_spill_nodes(usize::MAX);
    }
    let mut service = Service::new(fs, Config::F3);
    let mut now = 1_000_000_000u64;
    let slot = service.open(1 << 16 | u64::from(Rights::ALL.0), nacre_files::proto::VERSION, now).unwrap().slot;
    let clock = |now: u64| Clock { monotonic: now, wall: WallClock::Confirmed(NOW), stamp: Stamp { boot: [7; 16], monotonic: now, wall: Some(NOW) } };
    let ok = |service: &mut Service<Shared>, label: u32, words: [u64; 4], input: &[u8]| {
        let mut buffer = vec![0u8; BUFFER];
        buffer[..input.len()].copy_from_slice(input);
        let reply = service.request(slot, label, words, &mut buffer, &clock(1_000_000_000));
        assert_eq!(reply.status, status::OK, "operation {label:#x}");
        reply.words
    };
    let file = ok(&mut service, op::CREATE, [ROOT_HANDLE, 0, save.len() as u64, kind::FILE], save.as_bytes())[0];
    ok(&mut service, op::WRITE | DURABLE, [file, 0, 0, save.len() as u64], save.as_bytes());
    println!("SAVED {save}");
    said("saved");
    // What a person does next: writes a large file, 1.5 GiB, into the holes.
    let thin = format!("thin-{save}");
    let file = ok(&mut service, op::CREATE, [ROOT_HANDLE, 0, thin.len() as u64, kind::FILE | 13 << 16], thin.as_bytes())[0];
    let mut at = 0;
    let data = vec![0u8; BUFFER];
    let mut buffer = vec![0u8; BUFFER];
    while at < TWOS * 6 / 10 * 8192 {
        now += 100_000_000;
        buffer.copy_from_slice(&data);
        let reply = service.request(slot, op::WRITE, [file, 0, at, BUFFER as u64], &mut buffer, &clock(now));
        if reply.status == status::LATER {
            now += 3_000_000_000;
            continue;
        }
        if reply.status != status::OK {
            println!("write refused with {} at {} MiB", reply.status, at >> 20);
            break;
        }
        at += BUFFER as u64;
        if at % (64 << 20) == 0 {
            println!("wrote {} MiB", at >> 20);
            said("writing");
        }
    }
    println!("WROTE {} MiB", at >> 20);
    for _ in 0..10 {
        now += 61_000_000_000;
        service.tick(&clock(now));
        said("after a tick");
    }
    said("at the end");
    println!("SURVIVED");
}

/// What the pool holds, read by the host.
fn look(path: &std::path::Path, saves: &[&str]) {
    let mut fs = Fs::open(FileDevice::open(path, false).unwrap(), Default::default()).unwrap();
    let root = fs.root();
    for save in saves {
        let found = fs.lookup(None, &root, save).and_then(|file| fs.read(None, &file, 0, 64));
        println!("{save}: {:?}", found.map(|bytes| bytes == save.as_bytes()));
    }
    let report = fs.check().unwrap();
    println!("check: {} errors; {} commits", report.errors.len(), fs.commits().unwrap().len());
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 5 && args[1] == "serve" {
        serve(args[2].as_ref(), &args[3], args[4] == "new");
        return;
    }
    let path = std::env::temp_dir().join(format!("nacre-restart-{}.img", std::process::id()));
    prepare(&path);
    println!("prepared");
    // The first two as the old build does it, the same pool then with nodes
    // written early.
    let saves = ["first", "second"];
    for (n, save) in saves.iter().enumerate() {
        let status = std::process::Command::new(&args[0]).env("NACRE_CP", "1").arg("serve").arg(&path).arg(save).arg(if n < 2 { "old" } else { "new" }).status().unwrap();
        println!("run {}: {status}", n + 1);
        look(&path, &saves[..=n]);
    }
    // The stuck pool, the new way, with so much heap and no more.
    let kept = path.with_extension("kept");
    let cp = |from: &std::path::Path, to: &std::path::Path| {
        assert!(std::process::Command::new("cp").arg("--sparse=always").arg(from).arg(to).status().unwrap().success());
    };
    cp(&path, &kept);
    for kib in [25, 24, 23, 22, 21, 20].map(|mib| mib * 1024) {
        cp(&kept, &path);
        let status = std::process::Command::new(&args[0]).env("NACRE_HEAP_KIB", kib.to_string()).arg("serve").arg(&path).arg("third").arg("new").status().unwrap();
        println!("EDGE {kib} KiB: {status}");
    }
    std::fs::remove_file(&path).unwrap();
    std::fs::remove_file(&kept).unwrap();
}
