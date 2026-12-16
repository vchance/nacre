//! Taking a seed out of `/chosen` (`docs/entropy-and-time.md`): the property
//! is removed from the blob, not zeroed in place, and the rest of the tree
//! reads as it did.

const SEED: [u8; 32] = *b"thirty-two bytes nobody may read";
const KASLR: [u8; 8] = [0xde, 0xad, 0xbe, 0xef, 0x01, 0x23, 0x45, 0x67];

/// Builds a flattened device tree.
#[derive(Default)]
struct Tree {
    structure: Vec<u8>,
    strings: Vec<u8>,
}

impl Tree {
    fn word(&mut self, w: u32) {
        self.structure.extend(w.to_be_bytes());
    }

    fn begin(&mut self, name: &str) {
        self.word(1);
        self.structure.extend(name.bytes());
        self.structure.push(0);
        self.structure.resize(self.structure.len().next_multiple_of(4), 0);
    }

    fn end(&mut self) {
        self.word(2);
    }

    fn property(&mut self, name: &str, value: &[u8]) {
        let at = self.strings.len();
        self.strings.extend(name.bytes());
        self.strings.push(0);
        self.word(3);
        self.word(value.len() as u32);
        self.word(at as u32);
        self.structure.extend(value);
        self.structure.resize(self.structure.len().next_multiple_of(4), 0);
    }

    fn cells(&mut self, name: &str, cells: &[u32]) {
        let bytes: Vec<u8> = cells.iter().flat_map(|c| c.to_be_bytes()).collect();
        self.property(name, &bytes);
    }

    fn build(mut self) -> Vec<u8> {
        self.word(9);
        let structure = 40 + 16;
        let strings = structure + self.structure.len();
        let total = strings + self.strings.len();
        let header = [0xd00d_feed, total, structure, strings, 40, 17, 16, 0, 0, 0];
        let mut out: Vec<u8> = header.iter().flat_map(|&w| (w as u32).to_be_bytes()).collect();
        out.extend([0; 16]);
        out.extend(self.structure);
        out.extend(self.strings);
        out
    }
}

/// A tree like QEMU `virt`'s: `/chosen` with the seeds among other
/// properties, then RAM and a PL011 after it.
fn tree(chosen: impl FnOnce(&mut Tree)) -> Vec<u8> {
    let mut t = Tree::default();
    t.begin("");
    t.cells("#address-cells", &[2]);
    t.cells("#size-cells", &[2]);
    t.begin("chosen");
    chosen(&mut t);
    t.end();
    t.begin("memory@40000000");
    t.property("device_type", b"memory\0");
    t.cells("reg", &[0, 0x4000_0000, 0, 0x800_0000]);
    t.end();
    t.begin("pl011@9000000");
    t.property("compatible", b"arm,pl011\0arm,primecell\0");
    t.cells("reg", &[0, 0x900_0000, 0, 0x1000]);
    t.cells("interrupts", &[0, 1, 4]);
    // Not in `/chosen`: not the kernel's to take.
    t.property("rng-seed", b"elsewhere");
    t.end();
    t.end();
    t.build()
}

fn qemu() -> Vec<u8> {
    tree(|t| {
        t.property("stdout-path", b"/pl011@9000000\0");
        t.property("rng-seed", &SEED);
        t.property("bootargs", b"quiet\0");
        t.property("kaslr-seed", &KASLR);
    })
}

fn holds(blob: &[u8], bytes: &[u8]) -> bool {
    blob.windows(bytes.len()).any(|window| window == bytes)
}

fn ram(blob: &[u8]) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    fdt::memory(blob, |start, size| found.push((start, size)));
    found
}

#[test]
fn a_seed_is_removed_from_the_tree_and_the_rest_reads_as_before() {
    let mut blob = qemu();
    let before = blob.clone();
    assert_eq!(fdt::chosen(&blob, b"rng-seed"), Some(&SEED[..]));
    assert_eq!(fdt::chosen(&blob, b"kaslr-seed"), Some(&KASLR[..]));
    assert!(holds(&blob, &SEED) && holds(&blob, &KASLR));

    assert_eq!(fdt::remove_chosen(&mut blob, b"rng-seed"), 1);
    assert_eq!(fdt::remove_chosen(&mut blob, b"kaslr-seed"), 1);

    // The properties are gone: not there with a value of zeroes.
    assert_eq!(fdt::chosen(&blob, b"rng-seed"), None);
    assert_eq!(fdt::chosen(&blob, b"kaslr-seed"), None);
    // Their bytes are nowhere in the blob.
    assert!(!holds(&blob, &SEED) && !holds(&blob, &KASLR));
    assert!(!holds(&blob, &SEED[..8]) && !holds(&blob, &KASLR[..4]));
    // The tree is the same size, and only the two properties changed: each
    // is now no-op tokens, 12 bytes of header and the value, padded.
    assert_eq!(blob.len(), before.len());
    assert_eq!(fdt::size(&blob), Some(blob.len()));
    let changed: Vec<usize> = (0..blob.len()).filter(|&i| blob[i] != before[i]).collect();
    assert!(changed.len() <= 12 + 32 + 12 + 8);
    assert!(changed.iter().all(|&i| blob[i - i % 4..i - i % 4 + 4] == [0, 0, 0, 4]));
    // Everything else reads as it did: the properties around them in
    // `/chosen`, and the nodes after it.
    assert_eq!(fdt::chosen(&blob, b"stdout-path"), Some(&b"/pl011@9000000\0"[..]));
    assert_eq!(fdt::chosen(&blob, b"bootargs"), Some(&b"quiet\0"[..]));
    assert_eq!(fdt::uart(&blob), Some(0x900_0000));
    assert_eq!(fdt::console_uart(&blob), Some((0x900_0000, 33)));
    assert_eq!(ram(&blob), [(0x4000_0000, 0x800_0000)]);
    assert_eq!(ram(&blob), ram(&before));
    // A property of the same name outside `/chosen` is not touched.
    assert!(holds(&blob, b"elsewhere"));

    // Again: nothing to remove, nothing changes. A tree seen twice offers no
    // seed the second time.
    let once = blob.clone();
    assert_eq!(fdt::remove_chosen(&mut blob, b"rng-seed"), 0);
    assert_eq!(fdt::remove_chosen(&mut blob, b"kaslr-seed"), 0);
    assert_eq!(blob, once);
}

#[test]
fn every_property_of_the_name_is_removed_whatever_its_length() {
    for length in [1usize, 3, 4, 5, 8, 31, 32, 33, 64, 200] {
        let seed: Vec<u8> = (0..length).map(|i| 0x80 | i as u8).collect();
        let mut blob = tree(|t| {
            t.property("rng-seed", &seed);
            t.property("stdout-path", b"/pl011@9000000\0");
            // A second one, which a parser that stops at the first never
            // reads: it must not be left behind.
            t.property("rng-seed", &seed);
        });
        assert_eq!(fdt::remove_chosen(&mut blob, b"rng-seed"), 2, "length {length}");
        assert_eq!(fdt::chosen(&blob, b"rng-seed"), None);
        assert!(!holds(&blob, &seed), "length {length}");
        assert_eq!(fdt::chosen(&blob, b"stdout-path"), Some(&b"/pl011@9000000\0"[..]));
        assert_eq!(ram(&blob), [(0x4000_0000, 0x800_0000)]);
    }
}

#[test]
fn a_tree_with_no_seed_or_no_tree_is_left_alone() {
    let mut blob = tree(|t| t.property("bootargs", b"quiet\0"));
    let before = blob.clone();
    assert_eq!(fdt::remove_chosen(&mut blob, b"rng-seed"), 0);
    assert_eq!(blob, before);
    // An empty property has no value to take or to hide.
    let mut blob = tree(|t| t.property("rng-seed", b""));
    let before = blob.clone();
    assert_eq!(fdt::remove_chosen(&mut blob, b"rng-seed"), 0);
    assert_eq!(blob, before);
    // Not a tree.
    let mut junk = vec![0x5a; 64];
    assert_eq!(fdt::remove_chosen(&mut junk, b"rng-seed"), 0);
    assert_eq!(junk, vec![0x5a; 64]);
    assert_eq!(fdt::remove_chosen(&mut [], b"rng-seed"), 0);
}

#[test]
fn a_tree_cut_short_in_a_seed_does_not_panic() {
    // Cut anywhere: whatever is found is removed, and nothing is read or
    // written outside the blob.
    let whole = qemu();
    for length in 0..whole.len() {
        let mut blob = whole[..length].to_vec();
        let removed = fdt::remove_chosen(&mut blob, b"rng-seed") + fdt::remove_chosen(&mut blob, b"kaslr-seed");
        assert!(removed <= 2);
        assert_eq!(blob.len(), length);
        assert_eq!(fdt::chosen(&blob, b"rng-seed"), None);
        assert_eq!(fdt::chosen(&blob, b"kaslr-seed"), None);
    }
}

/// A device the tree marks as not to be used is not one the kernel touches
/// (the PL031 it reads the time from): `usable_devices` leaves it out, and
/// one under a bus that is marked so; `devices` lists them all, as before.
#[test]
fn a_device_whose_status_is_not_okay_is_not_usable() {
    let mut t = Tree::default();
    t.begin("");
    t.cells("#address-cells", &[2]);
    t.cells("#size-cells", &[2]);
    let clock = |t: &mut Tree, address: u32, status: Option<&[u8]>| {
        t.begin(&format!("pl031@{address:x}"));
        t.property("compatible", b"arm,pl031\0arm,primecell\0");
        t.cells("reg", &[0, address, 0, 0x1000]);
        if let Some(status) = status {
            t.property("status", status);
        }
        t.end();
    };
    clock(&mut t, 0x901_0000, Some(b"disabled\0"));
    clock(&mut t, 0x902_0000, Some(b"fail-sss\0"));
    clock(&mut t, 0x903_0000, Some(b"okay\0"));
    clock(&mut t, 0x904_0000, Some(b"ok\0"));
    clock(&mut t, 0x905_0000, None);
    t.begin("bus@0");
    t.cells("#address-cells", &[2]);
    t.cells("#size-cells", &[2]);
    t.property("ranges", b"");
    t.property("status", b"disabled\0");
    clock(&mut t, 0x906_0000, Some(b"okay\0"));
    t.end();
    t.end();
    let blob = t.build();
    let list = |find: fn(&[u8], &[&[u8]], &mut dyn FnMut(usize, usize, &[u8]))| {
        let mut found = Vec::new();
        find(&blob, &[b"arm,pl031"], &mut |start, _, _| found.push(start));
        found
    };
    let all = list(|data, compatible, visit| fdt::devices(data, compatible, visit));
    let usable = list(|data, compatible, visit| fdt::usable_devices(data, compatible, visit));
    assert_eq!(all, [0x901_0000, 0x902_0000, 0x903_0000, 0x904_0000, 0x905_0000, 0x906_0000]);
    assert_eq!(usable, [0x903_0000, 0x904_0000, 0x905_0000]);
}
