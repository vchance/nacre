//! Free and waiting tables that are not in order, in a tree whose hashes hold:
//! refused, and at once.

mod common;
use nacre_fs::format::*;
use nacre_fs::device::BLOCK;
use nacre_fs::*;
fn node(image: &[u8], geo: &Geometry, p: &Pointer) -> NodeImage { let at = geo.device_block(p.address) as usize * BLOCK; NodeImage::decode(&image[at..at + p.length as usize]).unwrap() }
fn all(image: &[u8], geo: &Geometry, p: &Pointer, out: &mut Vec<(Vec<u8>, Vec<u8>)>) { match node(image, geo, p).items { Items::Leaf(v) => out.extend(v), Items::Inner(c) => for (_, p) in c { all(image, geo, &p, out) } } }
fn put(image: &mut [u8], geo: &Geometry, at: &mut u64, n: NodeImage) -> Pointer { let bytes = n.encode().expect("fits"); let p = Pointer { address: *at, length: bytes.len() as u32, hash: blake3::hash(&bytes).into(), birth: n.birth, kind: KIND_NODE, level: n.level }; let b = geo.device_block(*at) as usize * BLOCK; image[b..b + bytes.len()].copy_from_slice(&bytes); *at += bytes.len().div_ceil(BLOCK) as u64; p }
fn forged(low_waiting: bool, period: u64) -> Vec<u8> {
    let blocks = 40_000; let mut fs = common::fresh(blocks); let root = fs.root(); let mut t = fs.begin(); fs.create_file(&mut t, &root, "a").unwrap(); fs.commit(t, Durability::Durable).unwrap();
    let geo = Geometry::new(fs.device().info().blocks).unwrap(); let mut image = fs.into_device().into_image();
    let best = (0..SLOTS).filter_map(|s| { let b = geo.slot(0, s) as usize * BLOCK; RootRecord::decode(&image[b..b + BLOCK], true).unwrap() }).max_by_key(|r| r.sequence);
    let mut r = best.unwrap(); let mut items = vec![]; all(&image, &geo, &r.tree, &mut items);
    let birth = r.tree.birth; let mut at = UNIT + 30_000; let leaf = |v: Vec<(Vec<u8>, Vec<u8>)>| NodeImage { level: 0, tree: TREE_POOL, birth, items: Items::Leaf(v) };
    let one = 1u64.to_le_bytes().to_vec(); let mut kids = vec![];
    let head: Vec<_> = items.iter().filter(|i| i.0[0] < table::FREE).cloned().collect(); let tail: Vec<_> = items.iter().filter(|i| i.0[0] > table::WAITING).cloned().collect();
    let mut add = |image: &mut [u8], v: Vec<(Vec<u8>, Vec<u8>)>, sep: Option<Vec<u8>>| { if !v.is_empty() { let sep = sep.unwrap_or(v[0].0.clone()); let p = put(image, &geo, &mut at, leaf(v)); kids.push((sep, p)); } };
    for c in head.chunks(20) { add(&mut image, c.to_vec(), None); }
    let free: Vec<_> = (0..1024u64).map(|n| (key(table::FREE, &[UNIT + n * 2], &[]), one.clone())).collect(); for c in free.chunks(60) { add(&mut image, c.to_vec(), None); }
    // Sequence 1: 1023 waiting runs from 20000 on, then a leaf whose one entry is lower.
    let w: Vec<_> = (0..period - 1).map(|n| (key(table::WAITING, &[1, UNIT + 20_000 + n], &[]), one.clone())).collect(); for c in w.chunks(60) { add(&mut image, c.to_vec(), None); }
    let low = if low_waiting { 10_000 } else { 29_999 };
    add(&mut image, vec![(key(table::WAITING, &[1, UNIT + low], &[]), one.clone())], Some(key(table::WAITING, &[1, UNIT + 29_000], &[])));
    for c in tail.chunks(20) { add(&mut image, c.to_vec(), None); }
    drop(add); let p = put(&mut image, &geo, &mut at, NodeImage { level: 1, tree: TREE_POOL, birth, items: Items::Inner(kids) });
    r.tree = p; r.free = 1024; r.waiting = period;
    // In both rings: a root that one ring alone has changed is two different ones.
    for ring in 0..2 { let b = geo.slot(ring, r.sequence % SLOTS) as usize * BLOCK; image[b..b + BLOCK].copy_from_slice(&r.encode()); }
    image
}
#[test]
fn entries_out_of_order_are_refused() {
    for (low, period) in [(false, 1024), (false, 1025), (true, 1000), (true, 1024)] {
        let image = forged(low, period);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let opened = Fs::open(MemDevice::from_image(image), OpenOptions { read_only: true, ..Default::default() });
            let _ = tx.send(opened.map(|fs| { assert_eq!(fs.info().unsure, None); fs.info().sequence }).map_err(|e| format!("{e:?}")));
        });
        let opened = rx.recv_timeout(std::time::Duration::from_secs(60)).expect("the open does not end");
        // The forged root is the second: where it is refused the open goes
        // back to the first. The same shape in order is accepted.
        assert_eq!(opened, Ok(if low { 1 } else { 2 }), "{low} {period}");
    }
}
