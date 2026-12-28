//! A pool as build be7c76c makes one, with files in it: `old-pool <image>
//! <blocks of 4096 bytes> <path>=<file of the host>...`. Built by
//! `scripts/test-matrix.py` against that build's own `fs/`, not this tree's.
//! The options of the format are that build's file service's
//! (`user/src/bin/files.rs`): the pool's name `ram`, version 1, the default
//! retention, an identifier from the time.

use nacre_fs::device::FileDevice;
use nacre_fs::{Durability, FormatOptions, Fs, Retention, Stamp};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [image, blocks, files @ ..] = &args[..] else { panic!("usage: old-pool <image> <blocks> <path>=<file>...") };
    let wall = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("a clock").as_secs() as i64;
    let mut pool = [0u8; 16];
    pool[8..].copy_from_slice(&wall.to_le_bytes());
    let stamp = Stamp { boot: pool, monotonic: 0, wall: Some(wall) };
    let device = FileDevice::create(std::path::Path::new(image), blocks.parse().expect("blocks")).expect("image");
    let options = FormatOptions { pool, name: "ram".into(), retention: Retention::DEFAULT, stamp, version: 1 };
    let mut fs = Fs::format(device, options).expect("format");
    let root = fs.root();
    for file in files {
        let (path, from) = file.split_once('=').expect("<path>=<file>");
        let data = std::fs::read(from).expect("the file to put");
        let mut txn = fs.begin();
        let (dir, name) = match path.split_once('/') {
            Some((folder, name)) => {
                let dir = match fs.lookup(Some(&mut txn), &root, folder) {
                    Ok(dir) => dir,
                    Err(_) => fs.create_dir(&mut txn, &root, folder).expect("folder"),
                };
                (dir, name)
            }
            None => (root, path),
        };
        let made = fs.create_file(&mut txn, &dir, name).expect("create");
        for (i, piece) in data.chunks(1 << 16).enumerate() {
            fs.write(&mut txn, &made, (i as u64) << 16, piece).expect("write");
        }
        fs.commit(txn, Durability::Durable).expect("commit");
    }
}
