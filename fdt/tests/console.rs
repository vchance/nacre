//! Finding the console's serial port, in trees shaped like QEMU `virt`'s and a
//! Raspberry Pi's, and in damaged ones.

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

    fn pad(&mut self) {
        while !self.structure.len().is_multiple_of(4) {
            self.structure.push(0);
        }
    }

    fn begin(&mut self, name: &str) {
        self.word(1);
        self.structure.extend(name.bytes());
        self.structure.push(0);
        self.pad();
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
        self.pad();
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
        let mut out: Vec<u8> = header
            .iter()
            .flat_map(|&w| (w as u32).to_be_bytes())
            .collect();
        out.extend([0; 16]);
        out.extend(self.structure);
        out.extend(self.strings);
        out
    }
}

/// QEMU `virt`: devices at the root, two address and size cells.
fn virt() -> Vec<u8> {
    let mut t = Tree::default();
    t.begin("");
    t.cells("#address-cells", &[2]);
    t.cells("#size-cells", &[2]);
    t.begin("pl011@9000000");
    t.property("compatible", b"arm,pl011\0arm,primecell\0");
    t.cells("reg", &[0, 0x0900_0000, 0, 0x1000]);
    t.cells("interrupts", &[0, 1, 4]);
    t.end();
    t.begin("chosen");
    t.property("stdout-path", b"/pl011@9000000\0");
    t.end();
    t.end();
    t.build()
}

/// A Raspberry Pi: the ports are behind a bus that moves them, and the console
/// is named by an alias.
fn raspi() -> Vec<u8> {
    let mut t = Tree::default();
    t.begin("");
    t.cells("#address-cells", &[2]);
    t.cells("#size-cells", &[1]);
    t.begin("aliases");
    t.property("serial0", b"/soc/serial@7e201000\0");
    t.end();
    t.begin("chosen");
    t.property("stdout-path", b"serial0:115200n8\0");
    t.end();
    t.begin("soc");
    t.cells("#address-cells", &[1]);
    t.cells("#size-cells", &[1]);
    t.cells("ranges", &[0x7e00_0000, 0, 0xfe00_0000, 0x0180_0000]);
    for (name, at, number) in [
        ("serial@7e201400", 0x7e20_1400u32, 120),
        ("serial@7e201000", 0x7e20_1000, 121),
    ] {
        t.begin(name);
        t.property("compatible", b"arm,pl011\0");
        t.cells("reg", &[at, 0x200]);
        t.cells("interrupts", &[0, number, 4]);
        t.end();
    }
    t.end();
    t.end();
    t.build()
}

#[test]
fn virt_console() {
    assert_eq!(fdt::console_uart(&virt()), Some((0x0900_0000, 33)));
}

#[test]
fn raspi_console_is_the_one_stdout_names() {
    assert_eq!(fdt::console_uart(&raspi()), Some((0xfe20_1000, 153)));
}

#[test]
fn size_reads_the_header() {
    let tree = virt();
    assert_eq!(fdt::size(&tree[..fdt::HEADER]), Some(tree.len()));
    assert_eq!(fdt::size(&[0; 8]), None);
    assert_eq!(fdt::size(&tree[..4]), None);
}

#[test]
fn damaged_trees_do_not_panic() {
    let tree = raspi();
    for length in 0..tree.len() {
        let _ = fdt::console_uart(&tree[..length]);
    }
    for at in 0..tree.len() {
        for value in [0, 1, 3, 0x7f, 0xff] {
            let mut damaged = tree.clone();
            damaged[at] = value;
            let _ = fdt::console_uart(&damaged);
        }
    }
    assert_eq!(fdt::console_uart(&[]), None);
}

/// A tree whose `/chosen` holds what a boot loader leaves for a kernel, and
/// another node a property of the same name, which is not the seed.
fn seeded() -> Vec<u8> {
    let mut t = Tree::default();
    t.begin("");
    t.begin("other");
    t.property("rng-seed", &[9; 8]);
    t.begin("chosen");
    t.property("rng-seed", &[8; 8]);
    t.end();
    t.end();
    t.begin("chosen");
    t.property("stdout-path", b"/pl011@9000000\0");
    t.property("kaslr-seed", &[]);
    t.property("rng-seed", &[7; 32]);
    t.end();
    t.end();
    t.build()
}

#[test]
fn chosen_finds_a_seed_only_in_the_chosen_node() {
    let tree = seeded();
    let seed = fdt::chosen(&tree, b"rng-seed").expect("the seed");
    assert_eq!(seed, &[7; 32]);
    // The slice is the tree's own bytes: the kernel erases the seed by where
    // it lies.
    let at = seed.as_ptr() as usize - tree.as_ptr() as usize;
    assert_eq!(&tree[at..at + 32], &[7; 32]);
    // An empty property and one that is not there are both no seed.
    assert_eq!(fdt::chosen(&tree, b"kaslr-seed"), None);
    assert_eq!(fdt::chosen(&tree, b"bootargs"), None);
    assert_eq!(fdt::chosen(&virt(), b"rng-seed"), None);
    for length in 0..tree.len() {
        let _ = fdt::chosen(&tree[..length], b"rng-seed");
    }
}
