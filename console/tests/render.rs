//! Drawing by scan lines, against a framebuffer in memory, and when it is done.

use console::pace::{FRAME, Pace, QUIET};
use console::protocol::{Request, writes};
use console::render::{Format, Surface};
use console::terminal::{Scroll, Terminal};
use font::Layout;
use proptest::prelude::*;

/// A screen in memory, `0xdead` where nothing has been written.
struct Memory {
    pixels: Vec<u32>,
    written: usize,
}

/// The same picture, however many pixels were written for it.
impl PartialEq for Memory {
    fn eq(&self, other: &Memory) -> bool {
        self.pixels == other.pixels
    }
}

const UNTOUCHED: u32 = 0xdead_beef;

impl Memory {
    fn new(pixels: usize) -> Memory {
        Memory { pixels: vec![UNTOUCHED; pixels], written: 0 }
    }
}

impl Surface for Memory {
    fn write(&mut self, at: usize, pixels: &[u32]) {
        self.pixels[at..at + pixels.len()].copy_from_slice(pixels);
        self.written += pixels.len();
    }
}

/// The drawing as it was: one cell after another, one pixel at a time.
fn old_cell(to: &mut Memory, format: Format, column: usize, row: usize, byte: u8, fg: u8, bg: u8) {
    let scale = format.scale;
    let (left, top) = (column * font::WIDTH * scale, row * font::HEIGHT * scale);
    let (front, back) = format.layout.pair(fg, bg);
    for y in 0..font::HEIGHT * scale {
        let dots = font::row(byte, y / scale);
        for x in 0..font::WIDTH * scale {
            let lit = dots & (1 << (x / scale)) != 0;
            to.write((top + y) * format.stride + left + x, &[if lit { front } else { back }]);
        }
    }
}

type Text = Terminal<2048, 4096>;

/// Draws what has changed by the stretch, as the console does.
fn draw(text: &mut Text, format: Format, to: &mut Memory) {
    for row in 0..text.size().1 {
        if let Some((column, cells)) = text.flush_line(row) {
            format.line(to, column, row, cells);
        }
    }
}

/// The whole view of a copy of `script`'s end, drawn the old way.
fn whole(steps: &[Step], columns: usize, rows: usize, format: Format, pixels: usize) -> Memory {
    let mut text = Box::new(Text::new());
    text.resize(columns, rows);
    steps.iter().for_each(|step| step.apply(&mut text));
    let mut memory = Memory::new(pixels);
    text.flush(&mut |c, r, b, fg, bg, _| old_cell(&mut memory, format, c, r, b, fg, bg));
    memory
}

#[derive(Clone, Debug)]
enum Step {
    Output(Vec<u8>),
    Up,
    Down,
    Bottom,
    Picture,
}

impl Step {
    fn apply(&self, text: &mut Text) {
        match self {
            Step::Output(bytes) => bytes.iter().for_each(|&b| text.feed(b)),
            Step::Up => text.scroll(Scroll::Up),
            Step::Down => text.scroll(Scroll::Down),
            Step::Bottom => text.to_bottom(),
            Step::Picture => {}
        }
    }
}

#[test]
fn a_line_is_the_same_pixel_for_pixel_as_cell_by_cell() {
    // Every character and pairs of colours, wider than one run of pixels, from
    // odd and even columns.
    let cells: Vec<(u8, u8)> =
        (0..=127u8).map(|b| (b | (b & 1) << 7, b.wrapping_mul(37))).collect();
    for layout in [Layout::Bgr, Layout::Rgb, Layout::Mono] {
        for scale in 1..=4 {
            for extra in [0, 1, 7, 64] {
                for column in [0, 1, 3] {
                    let stride = (column + cells.len()) * 8 * scale + extra;
                    let format = Format { stride, scale, layout };
                    let pixels = stride * 16 * scale * 2;
                    let mut new = Memory::new(pixels);
                    format.line(&mut new, column, 1, &cells);
                    let mut old = Memory::new(pixels);
                    for (n, &(byte, colours)) in cells.iter().enumerate() {
                        old_cell(&mut old, format, column + n, 1, byte & 0x7f, colours & 15, colours >> 4);
                    }
                    assert!(new == old, "{layout:?} scale {scale} stride {stride} column {column}");
                }
            }
        }
    }
}

#[test]
fn blanking_leaves_what_is_past_the_width() {
    for (width, stride) in [(1, 1), (511, 513), (512, 512), (1029, 1100)] {
        let format = Format { stride, scale: 1, layout: Layout::Bgr };
        let mut memory = Memory::new(stride * 3);
        format.blank(&mut memory, width, 3);
        for (at, &pixel) in memory.pixels.iter().enumerate() {
            assert_eq!(pixel, if at % stride < width { 0 } else { UNTOUCHED });
        }
    }
}

#[test]
fn tiling_repeats_the_run_in_each_line_up_to_the_width() {
    let run: Vec<u32> = (1..=7).collect();
    for (width, stride) in [(1, 1), (7, 9), (8, 8), (30, 31)] {
        let format = Format { stride, scale: 1, layout: Layout::Bgr };
        let mut memory = Memory::new(stride * 3);
        format.tile(&mut memory, &run, width, 3);
        assert_eq!(memory.written, width * 3);
        for (at, &pixel) in memory.pixels.iter().enumerate() {
            let x = at % stride;
            assert_eq!(pixel, if x < width { run[x % run.len()] } else { UNTOUCHED });
        }
    }
}

fn step() -> impl Strategy<Value = Step> {
    let byte = prop_oneof![
        any::<u8>(),
        prop::sample::select(b"\x1b[;0123456789ABCDHJKm\r\n\n\n\x08\t abc".to_vec()),
    ];
    prop_oneof![
        6 => proptest::collection::vec(byte, 0..80).prop_map(Step::Output),
        1 => Just(Step::Up),
        1 => Just(Step::Down),
        1 => Just(Step::Bottom),
        4 => Just(Step::Picture),
    ]
}

proptest! {
    /// However the output is cut and the view moved between pictures, the last
    /// picture is the text.
    #[test]
    fn the_picture_at_the_end_is_right(
        steps in proptest::collection::vec(step(), 0..40),
        columns in 1usize..70,
        rows in 1usize..6,
        scale in 1usize..3,
    ) {
        let format = Format { stride: columns * 8 * scale + 3, scale, layout: Layout::Rgb };
        let pixels = format.stride * rows * 16 * scale;
        let mut text = Box::new(Text::new());
        text.resize(columns, rows);
        let mut memory = Memory::new(pixels);
        for step in &steps {
            step.apply(&mut text);
            if matches!(step, Step::Picture) {
                draw(&mut text, format, &mut memory);
                prop_assert!(!text.is_changed());
            }
        }
        draw(&mut text, format, &mut memory);
        prop_assert!(memory == whole(&steps, columns, rows, format, pixels));
    }
}

/// Messages every `gap` nanoseconds for `count` of them, then nothing: when
/// the pictures are drawn, each taking `takes`.
fn pictures(gap: u64, count: u64, takes: u64) -> Vec<u64> {
    let (mut pace, mut now, mut drawn) = (Pace::new(), 1_000_000_000, Vec::new());
    let mut sent = 0;
    let mut next = now + gap;
    loop {
        match pace.due() {
            // A picture that is due comes before the next message.
            Some(due) if sent == count || due <= now.max(next) => {
                now = now.max(due);
                drawn.push(now);
                now += takes;
                pace.drawn(now);
            }
            _ if sent < count => {
                now = now.max(next);
                next = now + gap;
                sent += 1;
                pace.changed(now);
            }
            _ => return drawn,
        }
    }
}

#[test]
fn output_that_ends_is_drawn_and_output_that_does_not_is_drawn_each_frame() {
    // One message: drawn when it has been quiet.
    assert_eq!(pictures(1, 1, 0), [1_000_000_001 + QUIET]);
    for gap in [1_000, 100_000, QUIET - 1, 3 * QUIET, 2 * FRAME] {
        for takes in [0, 5_000_000, 3 * FRAME] {
            let drawn = pictures(gap, 2000, takes);
            assert!(!drawn.is_empty());
            for pair in drawn.windows(2) {
                let between = pair[1] - pair[0];
                // Messages are served for a frame between pictures, and a
                // picture comes within a frame, or one message, of that.
                assert!(between >= takes + FRAME, "{gap} {takes} {between}");
                assert!(between <= takes + FRAME + gap.max(FRAME), "{gap} {takes} {between}");
            }
        }
    }
}

/// Cells compared, pixels written and pictures drawn.
#[derive(Clone, Copy, Debug, Default)]
struct Work {
    compared: usize,
    written: usize,
    pictures: usize,
}

const COLUMNS: usize = 120;
const ROWS: usize = 30;
type Screenful = Terminal<{ COLUMNS * ROWS }, { COLUMNS * 200 }>;
/// The figures' screen: 1920 wide, two pixels a dot.
const FORMAT: Format = Format { stride: 1920, scale: 2, layout: Layout::Bgr };

/// As the console did: every cell compared and each changed one drawn.
fn before(text: &mut Screenful, memory: &mut Memory, work: &mut Work) {
    work.compared += COLUMNS * ROWS;
    work.pictures += 1;
    text.flush(&mut |c, r, b, fg, bg, _| old_cell(memory, FORMAT, c, r, b, fg, bg));
}

fn after(text: &mut Screenful, memory: &mut Memory, work: &mut Work) {
    work.pictures += 1;
    for row in 0..ROWS {
        work.compared += if text.is_line_changed(row) { COLUMNS } else { 0 };
        if let Some((column, cells)) = text.flush_line(row) {
            FORMAT.line(memory, column, row, cells);
        }
    }
}

/// The work for `messages`, sent `GAP` apart to a full screen with history.
fn measure(messages: &[Vec<u8>], up: bool) -> (Work, Work) {
    /// Taken for one message's round trip; not measured.
    const GAP: u64 = 50_000;
    let run = |old: bool| {
        let mut text = Box::new(Screenful::new());
        text.resize(COLUMNS, ROWS);
        let mut memory = Memory::new(1920 * ROWS * 32);
        let mut work = Work::default();
        for n in 0..100 {
            format!("an older line {n}, of an ordinary length\r\n").bytes().for_each(|b| text.feed(b));
        }
        after(&mut text, &mut memory, &mut Work::default());
        memory.written = 0;
        let (mut pace, mut now) = (Pace::new(), 1_000_000_000);
        for message in messages {
            now += GAP;
            message.iter().for_each(|&b| text.feed(b));
            if old {
                before(&mut text, &mut memory, &mut work);
                continue;
            }
            pace.changed(now);
            if pace.due().is_some_and(|due| now >= due) {
                after(&mut text, &mut memory, &mut work);
                pace.drawn(now);
            }
        }
        if up {
            text.scroll(Scroll::Up);
        }
        let draw = if old { before } else { after };
        if up || !old && pace.due().is_some() {
            draw(&mut text, &mut memory, &mut work);
        }
        work.written = memory.written;
        work
    };
    (run(true), run(false))
}

/// The output as the messages a program sends for it, a line at a time.
fn messages(output: &str) -> Vec<Vec<u8>> {
    output
        .split_inclusive('\n')
        .flat_map(|line| writes(line.replace('\n', "\r\n").as_bytes()).collect::<Vec<_>>())
        .map(|request| match request {
            Request::Write(chunk) => chunk.as_bytes().to_vec(),
            _ => unreachable!(),
        })
        .collect()
}

#[test]
fn typical_work_costs_less() {
    let listing: String = (0..200)
        .map(|n| format!("{:>8}  2026-12-30 12:00  file-number-{n}.txt\n", n * 977))
        .collect();
    for (name, sent, up) in [
        ("listing of 200 lines", messages(&listing), false),
        ("clear", messages("\x1b[2J\x1b[H> "), false),
        ("a page of scrollback", Vec::new(), true),
    ] {
        let (old, new) = measure(&sent, up);
        println!("{name}: {} messages; before {old:?}; after {new:?}", sent.len());
        assert!(new.compared <= old.compared && new.pictures <= old.pictures, "{name}");
        // A stretch takes in the unchanged cells between changed ones.
        assert!(new.written <= old.written * 2, "{name}");
    }
}
