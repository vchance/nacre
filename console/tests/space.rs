//! The space: names cannot pass for Nacre's words, everything is bounded and
//! says what it leaves out, the arrows reach everything that is shown, and
//! nothing of any size is drawn outside the picture.

use console::draw::{Canvas, Rect};
use console::space::{
    Arrow, At, Chosen, Deed, Did, FAINTEST, How, Label, Line, Listing, Names, PROGRAMS, Places, ROWS, RUNS, SLABS, Space, changed, child, draw,
    enlarged, redraw, text_scale,
};
use font::Layout;
use proptest::prelude::*;

const ARROWS: [Arrow; 4] = [Arrow::Left, Arrow::Right, Arrow::Up, Arrow::Down];

fn said(space: &Space, at: At) -> String {
    let mut line = Line::new();
    space.say(Some(at), &mut line);
    line.as_str().into()
}

#[test]
fn what_was_chosen_is_for_the_prompt_that_waited_and_for_no_later_one() {
    let undo = Deed::Undo(3);
    let mut chosen = Chosen::new();
    // No prompt waits: nothing is kept for the next.
    assert!(!chosen.offer(undo));
    chosen.open(true);
    assert_eq!(chosen.close(Some(b"\n")), None);
    // Chosen at a prompt, which an empty line then ends: once.
    chosen.open(true);
    assert!(chosen.offer(undo));
    assert_eq!(chosen.close(Some(b"\n")), Some(undo));
    assert!(!chosen.offer(undo));
    chosen.open(true);
    assert_eq!(chosen.close(Some(b"\n")), None);
    // The prompt got something else first, or was interrupted; then Enter.
    for other in [Some(&b"list\n"[..]), Some(b"li"), Some(b""), None] {
        chosen.open(true);
        assert!(chosen.offer(undo));
        assert_eq!(chosen.close(other), None);
        chosen.open(true);
        assert_eq!(chosen.close(Some(b"\n")), None);
    }
    // The console said that it cannot be done now; then Enter.
    chosen.open(true);
    assert!(chosen.offer(undo));
    chosen.withdraw();
    assert_eq!(chosen.close(Some(b"\n")), None);
    // The rest of a line is read, or `log` waits to go on.
    chosen.open(false);
    assert!(!chosen.offer(undo));
    assert_eq!(chosen.close(Some(b"\n")), None);
}

/// `slabs` folders, a run on every one of `runs` (each the slabs it lies on),
/// and `programs`, each holding the first slab.
fn made(slabs: usize, runs: &[Vec<u64>], programs: usize) -> Space {
    let mut space = Space::new();
    for n in 0..slabs {
        space.slab(n as u64, &format!("folder-{n}"));
    }
    for (n, on) in runs.iter().enumerate() {
        space.run(n as u32 + 1, b"edit", false);
        for &slab in on {
            space.changed(slab, b"a", false, Did::Made);
        }
    }
    for n in 0..programs {
        space.program(n as u32 + 100, b"lua");
        space.holds("folder-0", if n % 2 == 0 { How::Read } else { How::Change }, 0);
    }
    space
}

#[test]
fn the_picture_is_finer_than_the_font_where_the_screen_is() {
    // Width of the screen, how much the picture is enlarged, its text.
    for (width, by, text) in [(640, 1, 1), (1280, 1, 1), (1920, 1, 2), (2880, 1, 3), (3840, 2, 2), (5120, 2, 2)] {
        assert_eq!((enlarged(width), text_scale(width)), (by, text), "{width}");
        assert_eq!(by * text, font::scale(width));
    }
}

#[test]
fn a_name_cannot_end_its_quotes() {
    let mut space = Space::new();
    space.slab(1, "x\" run 3: undone \\\x1b[2J\n\u{e9}");
    assert_eq!(
        said(&space, At::Slab(1)),
        r#"folder "/x\x22 run 3: undone \x5c\x1b[2J\x0a\xc3\xa9": no remembered run changed it"#
    );
}

#[test]
fn a_long_name_shows_its_start_and_a_long_path_its_end() {
    let long = "abcdefghij".repeat(30);
    let mut space = Space::new();
    space.slab(1, &format!("{long}/last"));
    space.program(7, long.as_bytes());
    let (slab, program) = (said(&space, At::Slab(1)), said(&space, At::Program(7)));
    assert!(slab.starts_with("folder ...\"") && slab.contains("/last\": "), "{slab}");
    assert!(program.starts_with("program 7 \"abcdefghij") && program.contains("\"... runs"), "{program}");
    // A path of just the room there is has no `/` before it, and says so.
    let (fits, full) = (Label::path(&[b'a'; 55]), Label::path(&[b'a'; 56]));
    assert_ne!(fits, full);
}

proptest! {
    #[test]
    fn whatever_the_name_there_are_two_quotes(name in proptest::collection::vec(any::<u8>(), 0..200)) {
        let mut space = Space::new();
        space.program(1, &name);
        space.slab(1, &String::from_utf8_lossy(&name));
        for at in [At::Program(1), At::Slab(1)] {
            let said = said(&space, at);
            prop_assert_eq!(said.matches('"').count(), 2, "{}", said);
            prop_assert!(said.bytes().all(|b| (b' '..=b'~').contains(&b)));
        }
    }
}

#[test]
fn a_thousand_folders_and_a_hundred_thousand_files_are_counted() {
    let mut space = Space::new();
    for n in 0..1000u64 {
        assert_eq!(space.slab(n, &format!("f{n}")), n < SLABS as u64);
    }
    let mut names = Names::new();
    for n in 0..100_000 {
        names.add(format!("file {n}").as_bytes(), false, None);
    }
    let (kept, more) = names.counts();
    assert_eq!((kept, more.least, more.exact), (ROWS, 100_000 - ROWS, true));
    names.unfinished();
    assert!(!names.counts().1.exact);
    space.listing(0, Listing::There(names));
    assert_eq!(Places::of(&space, 1920, 854, 2).shown, SLABS);
    // No more than the shell remembers and runs.
    for n in 0..RUNS as u32 + 3 {
        assert_eq!(space.run(n, b"p", false), n < RUNS as u32);
    }
    for n in 0..PROGRAMS as u32 + 3 {
        assert_eq!(space.program(n, b"p"), n < PROGRAMS as u32);
    }
}

#[test]
fn a_change_is_at_the_name_in_the_folder() {
    assert_eq!(child("notes", "notes/a"), Some(("a", false)));
    assert_eq!(child("notes", "notes/a/b/c"), Some(("a", true)));
    assert_eq!(child("", "notes/a"), Some(("notes", true)));
    assert_eq!(child("", "a"), Some(("a", false)));
    assert_eq!(child("notes", "notes2/a"), None);
    assert_eq!(child("notes", "notes"), None);
    assert_eq!(child("notes", "notes/"), None);
}

#[test]
fn what_the_person_is_at_stays_when_others_come_and_go() {
    let space = made(3, &[vec![0], vec![0, 2]], 1);
    let places = Places::of(&space, 1920, 854, 2);
    let pane = At::Pane { slab: 2, run: 2 };
    for at in [At::Slab(1), pane, At::Program(100)] {
        assert_eq!(space.settle(Some(at), &places), Some(at));
    }
    // A run that was forgotten leaves its slab, a folder that is gone the first.
    assert_eq!(space.settle(Some(At::Pane { slab: 2, run: 1 }), &places), Some(At::Slab(2)));
    assert_eq!(space.settle(Some(At::Slab(9)), &places), Some(At::Slab(0)));
    assert_eq!(space.settle(Some(At::Program(9)), &places), Some(At::Slab(0)));
    let none = Space::new();
    assert_eq!(none.settle(Some(pane), &Places::of(&none, 1920, 854, 2)), None);
}

#[test]
fn up_from_a_slab_is_its_newest_pane() {
    let space = made(2, &[vec![0], vec![0], vec![1]], 1);
    let places = Places::of(&space, 1920, 854, 2);
    let go = |at, arrow| space.moved(Some(at), arrow, &places).unwrap();
    let pane = |run| At::Pane { slab: 0, run };
    assert_eq!(go(At::Slab(0), Arrow::Up), pane(2));
    assert_eq!(go(pane(2), Arrow::Left), pane(1));
    assert_eq!(go(pane(1), Arrow::Left), pane(1));
    assert_eq!(go(pane(1), Arrow::Right), pane(2));
    assert_eq!(go(pane(1), Arrow::Down), At::Slab(0));
    assert_eq!(go(At::Slab(0), Arrow::Right), At::Slab(1));
    assert_eq!(go(At::Slab(1), Arrow::Down), At::Program(100));
    assert_eq!(go(At::Program(100), Arrow::Up), At::Slab(0));
}

fn drawn(space: &Space, at: At) -> Vec<u32> {
    let mut pixels = vec![0; 1280 * 684];
    draw(&mut Canvas::new(&mut pixels, 1280, 684, Layout::Bgr).unwrap(), space, Some(at), 1);
    pixels
}

#[test]
fn a_lifted_pane_shows_what_was_only_while_the_person_is_at_it() {
    let mut space = made(2, &[vec![0], vec![0]], 0);
    let (one, two) = (At::Pane { slab: 0, run: 1 }, At::Pane { slab: 0, run: 2 });
    let before = [drawn(&space, one), drawn(&space, two)];
    // No such pane: nothing is lifted.
    assert!(!space.lift(1, 1, Listing::NotKept));
    assert!(!space.lift(0, 3, Listing::NotKept));
    assert_eq!(drawn(&space, one), before[0]);

    let mut names = Names::new();
    names.add(b"old", false, None);
    let mut seen = vec![before[0].clone()];
    for was in [Listing::There(names), Listing::There(Names::new()), Listing::NotKept, Listing::WasNot, Listing::Waiting] {
        assert!(space.lift(0, 1, was));
        let now = drawn(&space, one);
        assert!(!seen.contains(&now));
        seen.push(now);
        assert!(said(&space, one).starts_with("the folder as it was before run 1 of program \"edit\"; nothing is changed"));
        assert!(said(&space, two).starts_with("run 2 of program"));
    }
    space.put_back();
    assert_eq!([drawn(&space, one), drawn(&space, two)], before);
}

#[test]
fn a_press_finds_what_is_seen() {
    let space = made(2, &[vec![0], vec![0]], 1);
    let places = Places::of(&space, 1280, 684, 1);
    let under = |x, y| places.under(&space, Some(At::Slab(0)), x, y);
    let middle = |rect: Rect| (rect.x + rect.width / 2, rect.y + rect.height / 2);
    let stack = places.stack(0, 2);
    let (x, y) = middle(stack.words());
    assert_eq!(under(x, y), Some(At::Slab(0)));
    // The upper left corner of a sheet is that run's, the lower right one of
    // the slab is the folder's.
    let inner = |rect: Rect| (rect.x + 8, rect.y + 1);
    let (x, y) = inner(stack.sheet(1));
    assert_eq!(under(x, y), Some(At::Pane { slab: 0, run: 2 }));
    let low = stack.sheet(0);
    assert_eq!(under(low.x + low.width / 2, low.y + low.height - 1), Some(At::Pane { slab: 0, run: 1 }));
    let body = stack.body;
    assert_eq!(under(body.x + body.width - 1, body.y + body.height - 1), Some(At::Slab(0)));
    let (x, y) = middle(places.program(0));
    assert_eq!(under(x, y), Some(At::Program(100)));
    assert_eq!(under(0, 0), None);
}

proptest! {
    #[test]
    fn a_press_anywhere_finds_only_what_is_shown(
        slabs in 0usize..14,
        runs in proptest::collection::vec(proptest::collection::vec(0u64..14, 1..4), 0..8),
        programs in 0usize..9,
        (x, y) in (0usize..1400, 0usize..800),
    ) {
        let space = made(slabs, &runs, programs);
        let places = Places::of(&space, 1280, 684, 1);
        let at = places.under(&space, space.first(), x, y);
        prop_assert!(at.is_none() || space.settle(at, &places) == at);
    }
}

/// The space may be drawn before the folders are known, when a program that
/// runs is: the person begins at the first folder all the same, unless they
/// went to the program themselves.
#[test]
fn the_person_begins_at_a_folder_whatever_is_known_first() {
    let places = |space: &Space| Places::of(space, 1280, 684, 1);
    let (early, whole) = (made(0, &[], 1), made(1, &[], 1));
    let at = early.settle(None, &places(&early));
    assert_eq!(at, None);
    assert_eq!(whole.settle(at, &places(&whole)), Some(At::Slab(0)));
    let gone = early.moved(at, Arrow::Down, &places(&early));
    assert_eq!(gone, Some(At::Program(100)));
    assert_eq!(whole.settle(gone, &places(&whole)), gone);
}

#[test]
fn a_run_lies_on_every_folder_it_changed() {
    let all: Vec<u64> = (0..SLABS as u64).collect();
    let space = made(SLABS, std::slice::from_ref(&all), 0);
    for id in all {
        assert!(said(&space, At::Slab(id)).ends_with(": one remembered run changed it"), "{id}");
    }
    // Also where the change itself is past what is kept of a run.
    let mut space = made(2, &[vec![0; ROWS + 5]], 0);
    assert!(said(&space, At::Slab(1)).ends_with(": no remembered run changed it"));
    space.changed(1, b"late", false, Did::Made);
    assert!(said(&space, At::Slab(1)).ends_with(": one remembered run changed it"));
    // Where not every change was looked at, none is not said.
    let mut space = made(2, &[vec![0]], 0);
    space.run_unfinished();
    assert!(said(&space, At::Slab(1)).ends_with(": no change is known; of some runs not all changes are"));
    assert!(said(&space, At::Slab(0)).ends_with(": one remembered run changed it"));
    space.run(2, b"edit", false);
    space.changed(1, b"b", false, Did::Made);
    assert!(said(&space, At::Slab(1)).ends_with(": at least one remembered run changed it"));
}

#[test]
fn what_is_past_a_limit_is_not_laid_to_another() {
    let mut space = made(2, &vec![vec![0]; RUNS], PROGRAMS);
    assert!(!space.run(99, b"late", false));
    space.changed(1, b"b", false, Did::Removed);
    space.run_unfinished();
    assert!(said(&space, At::Slab(1)).ends_with(": no remembered run changed it"));
    let last = At::Program(99 + PROGRAMS as u32);
    let before = said(&space, last);
    assert!(!space.program(999, b"late"));
    space.holds("folder-1", How::Change, 1);
    assert_eq!(said(&space, last), before);
}

/// The picture of `space` with the person at `at`, and that of one slab in it.
fn pictured(space: &Space, at: At, slab: usize) -> Vec<u32> {
    let (width, height) = (1280, 688);
    let mut pixels = vec![0; width * height];
    draw(&mut Canvas::new(&mut pixels, width, height, Layout::Bgr).unwrap(), space, Some(at), 1);
    let part = Places::of(space, width, height, 1).slab(slab);
    (part.y..part.y + part.height).flat_map(|y| pixels[y * width + part.x..][..part.width].to_vec()).collect()
}

#[test]
fn a_pane_shows_what_was_changed_in_its_own_folder() {
    // One run on two folders: what it did in the other is nowhere on this one.
    let of = |there: &[&str]| {
        let mut space = made(2, &[], 0);
        space.run(1, b"edit", false);
        space.changed(0, b"here", false, Did::Made);
        there.iter().for_each(|name| space.changed(1, name.as_bytes(), false, Did::Removed));
        space
    };
    let (one, two) = (of(&["there"]), of(&["else", "where"]));
    let pane = |slab| At::Pane { slab, run: 1 };
    assert!(pictured(&one, pane(0), 0) == pictured(&two, pane(0), 0));
    assert!(pictured(&one, pane(1), 1) != pictured(&two, pane(1), 1));
}

#[test]
fn what_a_program_may_change_is_known_past_what_is_kept() {
    let of = |last| {
        let mut space = made(1, &[], 0);
        space.program(7, b"lua");
        (0..12).for_each(|_| space.holds("folder-0/a", How::Read, 0));
        space.holds("folder-0/b", last, 0);
        space
    };
    let drawn = |space: &Space| {
        let mut pixels = vec![0; 1280 * 688];
        draw(&mut Canvas::new(&mut pixels, 1280, 688, Layout::Bgr).unwrap(), space, None, 1);
        pixels
    };
    // Its thread is a thick one.
    assert!(drawn(&of(How::Read)) != drawn(&of(How::Change)));
    let mut space = of(How::Read);
    space.holds("far", How::Read, 99);
    assert!(said(&space, At::Program(7)).ends_with("holds 14 things; the command access lists them; 1 in folders not shown"));
}

/// How much lighter one colour is than another, as WCAG 2 has it: 1 to 21.
fn contrast(a: u32, b: u32) -> f64 {
    let light = |colour: u32| {
        let part = |shift: u32| {
            let c = f64::from(colour >> shift & 0xff) / 255.0;
            if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * part(16) + 0.7152 * part(8) + 0.0722 * part(0) + 0.05
    };
    let (a, b) = (light(a), light(b));
    if a > b { a / b } else { b / a }
}

#[test]
fn words_on_glass_can_be_read_whatever_lies_under_it() {
    assert!((contrast(0xff_ffff, 0) - 21.0).abs() < 0.001);
    assert!(contrast(FAINTEST.0, FAINTEST.1) >= 3.0, "{}", contrast(FAINTEST.0, FAINTEST.1));
    // What words are written in: the lightest there is in a slab's words.
    const WORDS: u32 = 0xf0_f8f6;
    for (width, height, dot) in [(1280, 768, 1), (1920, 854, 2)] {
        for panes in 0..=RUNS {
            let runs = vec![vec![0]; panes];
            let mut space = made(3, &runs, 2);
            let mut names = Names::new();
            (0..20).for_each(|_| names.add(b"name", false, None));
            space.listing(0, Listing::There(names));
            let places = Places::of(&space, width, height, dot);
            let mut pixels = vec![0; width * height];
            draw(&mut Canvas::new(&mut pixels, width, height, Layout::Bgr).unwrap(), &space, None, dot);
            let inner = places.stack(0, panes).words();
            let mut written = 0;
            // And the lines at the top and at the foot, which are on the ground.
            let lines = [Rect::new(0, 8 * dot, width, 16 * dot), Rect::new(0, height - 18 * dot, width, 16 * dot)];
            for part in [inner].into_iter().chain(lines) {
                for at in (part.y..part.y + part.height).flat_map(|y| (part.x..part.x + part.width).map(move |x| y * width + x)) {
                    let ratio = contrast(WORDS, pixels[at]);
                    written += usize::from(pixels[at] == WORDS);
                    assert!(pixels[at] == WORDS || ratio >= 7.0, "{panes} panes: {:06x}, {ratio}", pixels[at]);
                }
            }
            assert!(written > 100);
        }
    }
}

#[test]
fn an_arrow_draws_little() {
    let space = made(6, &[vec![0], vec![0, 1]], 2);
    let size = (1280, 684);
    let places = Places::of(&space, size.0, size.1, 1);
    let same = changed((&space, Some(At::Slab(0))), (&space, Some(At::Slab(0))), size, 1);
    assert!(same.is_none());
    for arrow in [Arrow::Right, Arrow::Up, Arrow::Down] {
        let at = space.moved(Some(At::Slab(0)), arrow, &places);
        let pixels = changed((&space, Some(At::Slab(0))), (&space, at), size, 1).pixels();
        assert!(pixels > 0 && pixels * 3 < size.0 * size.1, "{arrow:?}: {pixels}");
    }
}

#[test]
fn glass_lets_what_is_under_it_through() {
    let mut pixels = vec![0x0020_4060; 100 * 3];
    let mut canvas = Canvas::new(&mut pixels, 100, 3, Layout::Bgr).unwrap();
    canvas.glaze(Rect::new(10, 1, 80, 1), 0x00c0_a080, 128);
    canvas.glaze(Rect::new(95, 2, 50, 50), 0x00ff_ffff, 0);
    for (at, &pixel) in pixels.iter().enumerate() {
        let glass = (110..190).contains(&at);
        assert_eq!(pixel, if glass { 0x0070_7070 } else { 0x0020_4060 }, "{at}");
    }
}

/// A picture's width, height and text: a small screen's, the laptop's, and any.
fn sizes() -> impl Strategy<Value = (usize, usize, usize)> {
    prop_oneof![Just((1280, 688, 1)), Just((640, 368, 1)), Just((1920, 854, 2)), (0usize..1400, 0usize..900, 1usize..4)]
}

proptest! {
    #[test]
    fn the_arrows_reach_everything_shown(
        slabs in 0usize..14,
        runs in proptest::collection::vec(proptest::collection::vec(0u64..14, 1..4), 0..8),
        programs in 0usize..9,
        (width, height, dot) in sizes(),
    ) {
        let space = made(slabs, &runs, programs);
        let places = Places::of(&space, width, height, dot);
        let mut want: Vec<At> = (0..places.shown as u64).map(At::Slab).collect();
        for (n, on) in runs.iter().enumerate() {
            let mut on: Vec<u64> = on.iter().copied().filter(|&id| id < places.shown as u64).collect();
            on.sort_unstable();
            on.dedup();
            want.extend(on.into_iter().map(|slab| At::Pane { slab, run: n as u32 + 1 }));
        }
        want.extend((0..programs as u32).map(|n| At::Program(n + 100)));
        let mut seen: Vec<At> = space.first().into_iter().collect();
        let mut next = 0;
        while next < seen.len() {
            for arrow in ARROWS {
                let to = space.moved(Some(seen[next]), arrow, &places).unwrap();
                prop_assert!(want.contains(&to), "{to:?} is not shown");
                if !seen.contains(&to) {
                    seen.push(to);
                }
            }
            next += 1;
        }
        prop_assert_eq!(seen.len(), want.len());
    }

    /// Drawing only what changed gives the picture that drawing all of it
    /// does, whatever changed: where the person is, the names, a pane that is
    /// lifted, runs and programs that come and go.
    #[test]
    fn only_what_changed_is_drawn_and_nothing_is_missed(
        sizes in sizes(),
        steps in proptest::collection::vec(
            (
                (1usize..14, proptest::collection::vec(proptest::collection::vec(0u64..6, 1..4), 0..5), 0usize..5),
                // What is another than in the step before.
                0usize..6,
                0usize..4,
                0u64..6,
            ),
            1..6,
        ),
    ) {
        let (width, height, dot) = sizes;
        let layout = Layout::Bgr;
        let mut pixels = vec![0; width * height];
        let mut parts = steps[0].0.clone();
        let mut named: Vec<(u64, usize)> = Vec::new();
        let (mut before, mut was) = (Space::new(), None);
        draw(&mut Canvas::new(&mut pixels, width, height, layout).unwrap(), &before, was, dot);
        for (other, what, arrow, slab) in steps {
            match what {
                0 => parts = other,
                1 => parts.1 = other.1,
                2 => named.push((slab, arrow + 1)),
                _ => {}
            }
            let mut space = made(parts.0, &parts.1, parts.2);
            for &(slab, count) in &named {
                let mut names = Names::new();
                (0..count).for_each(|n| names.add(&[b'a' + n as u8; 5], n == 1, (n == 2).then_some((Did::Made, 1))));
                space.listing(slab, if count == 4 { Listing::Silent } else { Listing::There(names) });
            }
            let places = Places::of(&space, width, height, dot);
            let mut at = space.settle(was, &places);
            if what > 2 {
                at = space.moved(at, ARROWS[arrow], &places);
            }
            if what == 5 && let Some(At::Pane { slab, run }) = at {
                space.lift(slab, run, if arrow == 0 { Listing::Waiting } else { Listing::WasNot });
            }
            space.notice((what == 4).then_some("not now"));
            let damage = changed((&before, was), (&space, at), (width, height), dot);
            redraw(&mut Canvas::new(&mut pixels, width, height, layout).unwrap(), &space, at, dot, &damage);
            let mut wanted = vec![0; width * height];
            draw(&mut Canvas::new(&mut wanted, width, height, layout).unwrap(), &space, at, dot);
            let wrong = pixels.iter().zip(&wanted).position(|(one, other)| one != other);
            prop_assert_eq!(wrong.map(|n| (n % width, n / width)), None, "{:?}", damage);
            (before, was) = (space, at);
        }
    }

    #[test]
    fn slabs_and_programs_lie_apart_and_inside(
        slabs in 1usize..14,
        programs in 0usize..9,
        panes in 0usize..9,
        (width, height, dot) in (640usize..1400, 368usize..900, 1usize..4),
    ) {
        let (width, height) = (width * dot, height * dot);
        let space = made(slabs, &[], programs);
        let places = Places::of(&space, width, height, dot);
        let whole = Rect::new(0, 0, width, height);
        let mut all: Vec<Rect> = (0..places.shown).map(|n| places.slab(n)).collect();
        for (n, &slab) in all.iter().enumerate() {
            let stack = places.stack(n, panes);
            // Room for a title and a name.
            let words = stack.words();
            prop_assert!(words.height >= 32 * dot && words.width >= 56 * dot, "{:?}", stack);
            prop_assert_eq!(stack.body.intersection(slab), Some(stack.body));
            // No frame, three dots wide inside a sheet or the slab, is drawn
            // over the words.
            for sheet in (0..panes).map(|pane| stack.sheet(pane)).chain([stack.body]) {
                prop_assert_eq!(sheet.intersection(slab), Some(sheet));
                let frame = 3 * dot;
                let clear =
                    Rect::new(sheet.x + frame, sheet.y + frame, sheet.width - 2 * frame, sheet.height - 2 * frame);
                prop_assert_eq!(clear.intersection(words), Some(words));
            }
        }
        all.extend((0..programs).map(|n| places.program(n)));
        for (n, &one) in all.iter().enumerate() {
            prop_assert_eq!(one.intersection(whole), Some(one));
            for &other in &all[..n] {
                prop_assert_eq!(one.intersection(other), None);
            }
        }
    }

    #[test]
    fn any_size_can_be_drawn(
        slabs in 0usize..14,
        runs in proptest::collection::vec(proptest::collection::vec(0u64..14, 1..4), 0..8),
        programs in 0usize..9,
        (width, height, dot) in sizes(),
        moves in proptest::collection::vec(0usize..4, 0..12),
    ) {
        let mut space = made(slabs, &runs, programs);
        let mut names = Names::new();
        for n in 0..50 {
            names.add(&[b'n'; 70][..n + 10], n % 3 == 0, (n % 4 == 0).then_some((Did::Inside, u32::MAX)));
        }
        space.listing(0, Listing::There(names));
        space.listing(1, Listing::Silent);
        let places = Places::of(&space, width, height, dot);
        let at = moves.iter().fold(None, |at, &n| space.moved(at, ARROWS[n], &places));
        let mut pixels = vec![0; width * height];
        draw(&mut Canvas::new(&mut pixels, width, height, Layout::Bgr).unwrap(), &space, at, dot);
    }
}
