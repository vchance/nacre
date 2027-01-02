//! Draws the space (docs/design-ui.md 9e) as the console's part of a screen
//! shows it, with made-up folders, runs and programs for a person to look at,
//! or with those a file names: the test matrix compares a screen dump with
//! that, pixel for pixel (`scripts/test-matrix.py`).
//!
//!     cargo run -p console --example space-picture -- WIDTH HEIGHT OUT [few | many | FILE] [ARROWS]
//!
//! `OUT` is a PNG picture, or a PPM one if it ends in `.ppm`. `ARROWS` are the
//! letters `l`, `r`, `u` and `d`: what was pressed. The lines of `FILE`, in
//! this order, a name that ends in `/` being a folder's:
//!
//!     line|WORDS|windows             what the console's line says; there are windows
//!     slab|PATH                      a folder
//!     name|NAME[|DID|RUN]            a name in it, and what which run did to it
//!     run|NUMBER|PROGRAM             a run that is remembered
//!     change|PATH|NAME|DID           what it did to a name in the folder PATH
//!     program|NUMBER|NAME            a program that runs
//!     holds|PATH|read or change|IN   what it holds, in the folder IN's slab
//!     was|PATH|RUN                   that run's pane on the folder PATH is lifted
//!     then|NAME                      a name that was in the folder before it
//!     silent                         the file service said nothing of the last folder
//!     notice|WORDS                   why the last key did nothing
//!     arrow|X|Y                     the mouse's arrow, its tip there on the screen

use console::bar::{self, COLUMNS, Face};
use console::draw::Canvas;
use console::pointer;
use console::render::{Format, Surface};
use console::space::{Arrow, Did, How, Listing, Names, Places, Space, draw, enlarged, text_scale};
use font::Layout;

struct Memory(Vec<u32>);

impl Surface for Memory {
    fn write(&mut self, at: usize, pixels: &[u32]) {
        self.0[at..at + pixels.len()].copy_from_slice(pixels);
    }
}

type Entry<'a> = (&'a str, bool, Option<(Did, u32)>);

fn names(list: &[Entry<'_>]) -> Names {
    let mut names = Names::new();
    list.iter().for_each(|(name, folder, mark)| names.add(name.as_bytes(), *folder, *mark));
    names
}

/// Six folders, four runs, three of them on one folder, and two programs.
fn few() -> Space {
    let plain = |name| (name, false, None);
    let folder = |name| (name, true, None);
    let mut space = Space::new();
    for (id, path) in [(1, "notes"), (2, "work/invoices"), (3, "reports"), (4, "letters"), (5, "music"), (6, "photos")] {
        space.slab(id, path);
    }
    let notes = names(&[
        ("2027", true, Some((Did::Inside, 14))),
        plain("books to read.txt"),
        ("garden.txt", false, Some((Did::Changed, 12))),
        ("ideas.txt", false, Some((Did::Changed, 15))),
        plain("recipes.txt"),
        ("shopping.txt", false, Some((Did::Made, 14))),
        plain("travel.txt"),
    ]);
    space.listing(1, Listing::There(notes));
    let mut invoices = Names::new();
    for n in 1..=240 {
        let mark = (n <= 3).then_some((Did::Renamed, 13));
        invoices.add(format!("2026-{n:03}.pdf").as_bytes(), false, mark);
    }
    space.listing(2, Listing::There(invoices));
    space.listing(3, Listing::There(names(&[plain("2026.csv"), plain("summary.txt")])));
    space.listing(4, Listing::There(names(&[plain("bank.txt"), plain("landlord.txt"), plain("school.txt")])));
    space.listing(5, Listing::There(Names::new()));
    space.listing(6, Listing::There(names(&[folder("2024"), folder("2025"), folder("2026"), plain("cover.jpg")])));
    space.run(12, b"edit", false);
    space.changed(1, b"garden.txt", false, Did::Changed);
    space.run(13, b"rename", false);
    for name in ["2026-001.pdf", "2026-002.pdf", "2026-003.pdf"] {
        space.changed(2, name.as_bytes(), false, Did::Renamed);
    }
    space.run(14, b"tidy.lua", true);
    space.changed(1, b"2027", true, Did::Inside);
    space.changed(1, b"shopping.txt", false, Did::Made);
    space.changed(1, b"old list.txt", false, Did::Removed);
    space.run(15, b"edit", false);
    space.changed(1, b"ideas.txt", false, Did::Changed);
    space.program(16, b"edit");
    space.holds("notes", How::Change, 1);
    space.program(17, b"report.lua");
    space.holds("work/invoices", How::Read, 2);
    space.holds("reports", How::Change, 3);
    space
}

/// A thousand folders, eight runs on the first, eight programs.
fn many() -> Space {
    let mut space = Space::new();
    for n in 0..1000 {
        space.slab(n, &format!("folder {n:03}"));
    }
    for id in 0..12 {
        let mut all = Names::new();
        (0..100 * id + 3).for_each(|n| all.add(format!("file {n}.txt").as_bytes(), false, None));
        if id == 7 {
            all.unfinished();
        }
        space.listing(id, if id == 5 { Listing::Silent } else { Listing::There(all) });
    }
    for run in 0..8 {
        space.run(run + 90, b"edit", false);
        space.changed(0, b"file 1.txt", false, Did::Changed);
        space.changed(u64::from(run) + 1, b"file 2.txt", false, Did::Made);
    }
    for n in 0..8 {
        space.program(n + 101, b"program");
        space.holds(&format!("folder {n:03}"), if n % 2 == 0 { How::Read } else { How::Change }, u64::from(n));
        space.holds(&format!("folder {:03}", n + 4), How::Read, u64::from(n) + 4);
    }
    space
}

fn did(word: &str) -> Did {
    match word {
        "changed" => Did::Changed,
        "made" => Did::Made,
        "removed" => Did::Removed,
        "renamed" => Did::Renamed,
        "inside" => Did::Inside,
        _ => panic!("no such change: {word}"),
    }
}

/// The name, and whether it is a folder's.
fn kind(name: &str) -> (&[u8], bool) {
    name.strip_suffix('/').map_or((name.as_bytes(), false), |name| (name.as_bytes(), true))
}

/// What there is to draw.
struct Told {
    space: Space,
    /// What the console's line says, and whether there are windows.
    words: String,
    windows: bool,
    /// A lifted pane: its slab, its run, and what the folder held before that.
    was: Option<(u64, u32, Names)>,
    /// The tip of the mouse's arrow.
    arrow: Option<(usize, usize)>,
}

impl Told {
    fn plain(space: Space) -> Told {
        Told { space, words: String::new(), windows: false, was: None, arrow: None }
    }
}

/// What the lines of a file name.
fn told(text: &str) -> Told {
    let Told { mut space, mut words, mut windows, mut was, mut arrow } = Told::plain(Space::new());
    let mut slabs: Vec<(&str, Names)> = Vec::new();
    let mut silent: Vec<usize> = Vec::new();
    let id = |slabs: &[(&str, Names)], path: &str| {
        slabs.iter().position(|(slab, _)| *slab == path).expect("a slab's path") as u64
    };
    for line in text.lines() {
        match line.split('|').collect::<Vec<_>>()[..] {
            ["line", said, there] => (words, windows) = (said.into(), there == "windows"),
            ["slab", path] => {
                space.slab(slabs.len() as u64, path);
                slabs.push((path, Names::new()));
            }
            ["name", name, ref mark @ ..] => {
                let (name, folder) = kind(name);
                let mark = match mark {
                    [word, run] => Some((did(word), run.parse().expect("a run's number"))),
                    _ => None,
                };
                slabs.last_mut().expect("a slab first").1.add(name, folder, mark);
            }
            ["run", number, program] => {
                space.run(number.parse().expect("a run's number"), program.as_bytes(), false);
            }
            ["change", path, name, word] => {
                let (name, folder) = kind(name);
                space.changed(id(&slabs, path), name, folder, did(word));
            }
            ["program", number, name] => {
                space.program(number.parse().expect("a program's number"), name.as_bytes());
            }
            ["holds", path, how, slab] => {
                let how = if how == "change" { How::Change } else { How::Read };
                space.holds(path, how, id(&slabs, slab));
            }
            ["was", path, run] => was = Some((id(&slabs, path), run.parse().expect("a run's number"), Names::new())),
            ["then", name] => {
                let (name, folder) = kind(name);
                was.as_mut().expect("a lifted pane first").2.add(name, folder, None);
            }
            ["notice", words] => space.notice(Some(String::from(words).leak())),
            ["silent"] => silent.push(slabs.len() - 1),
            ["arrow", x, y] => arrow = Some((x.parse().expect("x"), y.parse().expect("y"))),
            _ => panic!("not a line of a space: {line}"),
        }
    }
    for (n, (_, names)) in slabs.into_iter().enumerate() {
        space.listing(n as u64, if silent.contains(&n) { Listing::Silent } else { Listing::There(names) });
    }
    Told { space, words, windows, was, arrow }
}

fn crc(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0, |crc, &byte| {
        (0..8).fold(crc ^ u32::from(byte), |c, _| if c & 1 != 0 { c >> 1 ^ 0xedb8_8320 } else { c >> 1 })
    })
}

/// A PNG whose lines are kept as they are, not made smaller.
fn png(width: usize, height: usize, pixels: &[u32]) -> Vec<u8> {
    let mut lines = Vec::new();
    for line in pixels.chunks(width) {
        lines.push(0);
        lines.extend(line.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]));
    }
    let mut data = vec![0x78, 0x01];
    let mut blocks = lines.chunks(65535).peekable();
    while let Some(block) = blocks.next() {
        data.push(u8::from(blocks.peek().is_none()));
        data.extend((block.len() as u16).to_le_bytes());
        data.extend((!(block.len() as u16)).to_le_bytes());
        data.extend(block);
    }
    let (a, b) = lines.iter().fold((1u32, 0u32), |(a, b), &byte| {
        let a = (a + u32::from(byte)) % 65521;
        (a, (b + a) % 65521)
    });
    data.extend((b << 16 | a).to_be_bytes());
    let mut head = Vec::new();
    head.extend((width as u32).to_be_bytes());
    head.extend((height as u32).to_be_bytes());
    head.extend([8, 2, 0, 0, 0]);
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    for (kind, body) in [(b"IHDR", &head), (b"IDAT", &data), (b"IEND", &Vec::new())] {
        out.extend((body.len() as u32).to_be_bytes());
        let from = out.len();
        out.extend(kind);
        out.extend(body);
        let sum = crc(&out[from..]);
        out.extend(sum.to_be_bytes());
    }
    out
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [width, height, out, rest @ ..] = &args[..] else {
        eprintln!("space-picture WIDTH HEIGHT OUT [few | many | FILE] [ARROWS]");
        std::process::exit(2);
    };
    let width: usize = width.parse().expect("a width");
    let height: usize = height.parse().expect("a height");
    let Told { mut space, words, windows, was, arrow } = match rest.first().map_or("few", |word| word) {
        "few" => Told::plain(few()),
        "many" => Told::plain(many()),
        file => told(&std::fs::read_to_string(file).expect("the file that says what there is")),
    };
    let (scale, above) = (font::scale(width), bar::height(width));
    let (by, dot) = (enlarged(width), text_scale(width));
    let (wide, high) = (width / by, (height - above) / by);
    let places = Places::of(&space, wide, high, dot);
    if let Some((slab, run, names)) = was {
        assert!(space.lift(slab, run, Listing::There(names)), "no such pane");
    }
    let at = rest.get(1).map_or("", |arrows| arrows).chars().fold(space.first(), |at, arrow| {
        let arrow = match arrow {
            'l' => Arrow::Left,
            'r' => Arrow::Right,
            'u' => Arrow::Up,
            _ => Arrow::Down,
        };
        space.moved(at, arrow, &places)
    });
    let mut drawn = vec![0; wide * high];
    let mut canvas = Canvas::new(&mut drawn, wide, high, Layout::Bgr).expect("a picture");
    draw(&mut canvas, &space, at, dot);
    println!("{wide}x{high}: {} pixels blended, {} in the picture", canvas.blended(), wide * high);

    let mut memory = Memory(vec![0; width * height]);
    let mut text = [0; COLUMNS];
    let keys = bar::keys(Face::Space, windows, true, false);
    let len = bar::compose(Face::Space, None, &words, keys, bar::columns(width), &mut text);
    bar::draw(&Format { stride: width, scale, layout: Layout::Bgr }, &mut memory, width, &text[..len]);
    for y in 0..high * by {
        for x in 0..wide * by {
            memory.0[(above + y) * width + x] = drawn[y / by * wide + x / by];
        }
    }
    // The arrow is over everything.
    if let Some((x, y)) = arrow {
        let arrow = pointer::Arrow { x, y, scale };
        let bounds = arrow.bounds();
        for y in bounds.y..(bounds.y + bounds.height).min(height) {
            for x in bounds.x..(bounds.x + bounds.width).min(width) {
                if let Some(colour) = arrow.at(x, y) {
                    memory.0[y * width + x] = colour;
                }
            }
        }
    }
    if let Some(folder) = std::path::Path::new(out).parent() {
        std::fs::create_dir_all(folder).expect("the folder");
    }
    let picture = if out.ends_with(".ppm") {
        let mut ppm = format!("P6\n{width} {height}\n255\n").into_bytes();
        ppm.extend(memory.0.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]));
        ppm
    } else {
        png(width, height, &memory.0)
    };
    std::fs::write(out, picture).expect("the file is written");
}
