//! The mouse's pointer (docs/design-ui.md 2.4): where it goes, who hears of
//! it and what a press does.

use console::bar;
use console::draw::Rect;
use console::pointer::{ARROW_PIXELS, Action, Arrow, Hit, LEFT, Layout, Mouse, Patch};
use console::protocol::Pointer;
use console::render::Surface;
use console::space::read_enlarged;
use console::window::{self, Focus};

/// The console's part of a screen of 1280 by 800.
const WIDTH: usize = 1280;
const HEIGHT: usize = 716;

fn layout(windows: &[u32]) -> Layout<'_> {
    let line = bar::height(WIDTH);
    Layout { width: WIDTH, area: HEIGHT - line, line, windows, space: false }
}

/// What the arrow covered of an enlarged picture is put back as it was: in the
/// middle, over the right and the lower edge, and where the division left a
/// rest at either, at each size of the arrow.
#[test]
fn what_the_arrow_covered_of_an_enlarged_picture_comes_back() {
    let (width, height) = (601, 403);
    for by in 1..=3 {
        let size = (width / by, height / by);
        let own = |x: usize, y: usize| (y * size.0 + x + 1) as u32;
        let shown = |x: usize, y: usize| if x / by < size.0 && y / by < size.1 { own(x / by, y / by) } else { 0 };
        for scale in 1..=4 {
            for (x, y) in [(0, 0), (100, 100), (101, 101), (102, 103), (width - 5, 50), (50, height - 3), (width - 1, height - 1)] {
                let rect = Arrow { x, y, scale }.bounds().clip(width, height);
                for y in rect.y..rect.y + rect.height {
                    let mut pixels = vec![7; rect.width];
                    assert!(read_enlarged(by, size, (rect.x, y), &mut pixels, |x, y, into| {
                        assert!(y < size.1 && x + into.len() <= size.0, "a read past the picture");
                        for (n, pixel) in into.iter_mut().enumerate() {
                            *pixel = own(x + n, y);
                        }
                        true
                    }));
                    let wanted: Vec<u32> = (rect.x..rect.x + rect.width).map(|x| shown(x, y)).collect();
                    assert_eq!(pixels, wanted, "by {by}, arrow {scale}, line {y}");
                }
            }
        }
    }
    // A picture that is gone is said to be.
    assert!(!read_enlarged(2, (300, 200), (10, 10), &mut [0; 20], |_, _, _| false));
}

#[test]
fn in_the_space_only_a_left_press_is_told() {
    let space = Layout { space: true, ..layout(&[3, 4]) };
    let line = bar::height(WIDTH);
    let mut at = At::new();
    assert_eq!(at.to(100, line + 50, 0, &space), []);
    assert_eq!(at.to(100, line + 50, LEFT, &space), [Action::Space { x: 100, y: 50 }]);
    // Held, moved and let go, and another button: nothing.
    assert_eq!(at.to(200, line + 90, LEFT, &space), []);
    assert_eq!(at.to(200, line + 90, 0, &space), []);
    assert_eq!(at.to(200, line + 90, 2, &space), []);
    assert_eq!(at.to(200, line + 90, 0, &space), []);
    // The console's line is not the space's.
    assert_eq!(at.to(200, line - 1, LEFT, &space), []);
}

/// The content of the tile `index` of two, in the console's part.
fn content(index: usize) -> Rect {
    let line = bar::height(WIDTH);
    let tiles = window::tiles_height(WIDTH, HEIGHT - line, line);
    let inner = window::content(window::outer(WIDTH, tiles, 2, index), 1);
    Rect::new(inner.x, inner.y + line, inner.width, inner.height)
}

fn motion(dx: i16, dy: i16, buttons: u8) -> Pointer {
    Pointer { dx, dy, buttons, gone: false }
}

/// A mouse at `x`, `y` with nothing held.
struct At {
    mouse: Mouse,
    x: usize,
    y: usize,
}

impl At {
    fn new() -> At {
        At { mouse: Mouse::new(), x: WIDTH / 2, y: HEIGHT / 2 }
    }

    fn to(&mut self, x: usize, y: usize, buttons: u8, layout: &Layout<'_>) -> Vec<Action> {
        let report = motion(x as i16 - self.x as i16, y as i16 - self.y as i16, buttons);
        (self.x, self.y) = (x, y);
        self.mouse.report(report, layout).into_iter().flatten().collect()
    }
}

#[test]
fn it_appears_in_the_middle_and_stays_on_the_screen() {
    let mut mouse = Mouse::new();
    assert_eq!(mouse.arrow(WIDTH), None, "no mouse, no arrow");
    mouse.report(motion(1, -2, 0), &layout(&[]));
    assert_eq!(mouse.arrow(WIDTH), Some(Arrow { x: WIDTH / 2 + 1, y: HEIGHT / 2 - 2, scale: 1 }));
    mouse.report(motion(-30000, -30000, 0), &layout(&[]));
    assert_eq!(mouse.arrow(WIDTH).map(|a| (a.x, a.y)), Some((0, 0)));
    mouse.report(motion(30000, 30000, 0), &layout(&[]));
    assert_eq!(mouse.arrow(WIDTH).map(|a| (a.x, a.y)), Some((WIDTH - 1, HEIGHT - 1)));
    mouse.report(Pointer { gone: true, ..Pointer::default() }, &layout(&[]));
    assert_eq!(mouse.arrow(WIDTH), None);
}

#[test]
fn a_program_hears_only_over_its_content_or_while_held_from_there() {
    let windows = [1, 2];
    let l = layout(&windows);
    let (one, two) = (content(0), content(1));
    let mut at = At::new();
    at.to(two.x + 10, two.y + 20, 0, &l);
    let pressed = at.to(two.x + 10, two.y + 20, LEFT, &l);
    assert_eq!(pressed, [
        Action::Focus(Focus::Window(2)),
        Action::Tell { number: 2, x: 10, y: 20, buttons: LEFT, moved: false }
    ]);
    // Held, and over the other window: still window 2's, cut to its edges.
    let away = at.to(one.x + 5, one.y + 7, LEFT, &l);
    assert_eq!(away, [Action::Tell { number: 2, x: 0, y: 7, buttons: LEFT, moved: true }]);
    let let_go = at.to(one.x + 5, one.y + 7, 0, &l);
    assert_eq!(let_go, [Action::Tell { number: 2, x: 0, y: 7, buttons: 0, moved: false }]);
    // Let go: now the window under it hears, and no other.
    let over = at.to(one.x + 6, one.y + 7, 0, &l);
    assert_eq!(over, [Action::Tell { number: 1, x: 6, y: 7, buttons: 0, moved: true }]);
    // Over a title, the pane or the console's line, nobody does.
    for (x, y) in [(one.x + 6, one.y - 2), (10, HEIGHT - 5), (10, 5)] {
        assert_eq!(at.to(x, y, 0, &l), [], "{x} {y}");
    }
}

#[test]
fn a_press_chooses_the_pane_and_a_title_dragged_swaps() {
    let windows = [1, 2];
    let l = layout(&windows);
    let (one, two) = (content(0), content(1));
    assert_eq!(l.hit(one.x + 1, one.y - 1), Hit::Title(1));
    assert_eq!(l.hit(two.x + 1, two.y + 1), Hit::Content(2));
    assert_eq!(l.hit(3, HEIGHT - 3), Hit::Pane);
    assert_eq!(l.hit(3, 3), Hit::Nothing);
    let mut at = At::new();
    let top = l.pane_top();
    at.to(40, top + 20, 0, &l);
    assert_eq!(at.to(40, top + 20, LEFT, &l), [
        Action::Focus(Focus::Shell),
        Action::Pane { x: 40, y: 20, buttons: LEFT, pressed: true }
    ]);
    assert_eq!(at.to(48, top + 20, LEFT, &l), [Action::Pane { x: 48, y: 20, buttons: LEFT, pressed: false }]);
    assert_eq!(at.to(48, top + 20, 0, &l), [Action::Pane { x: 48, y: 20, buttons: 0, pressed: false }]);
    // The title of the first, let go over the second.
    at.to(one.x + 20, one.y - 5, 0, &l);
    assert_eq!(at.to(one.x + 20, one.y - 5, LEFT, &l), [Action::Focus(Focus::Window(1))]);
    assert_eq!(at.to(two.x + 20, two.y + 5, LEFT, &l), [], "nothing while held");
    assert_eq!(at.to(two.x + 20, two.y + 5, 0, &l), [Action::Swap(1, 2)]);
    // Let go on itself, or on the pane: nothing changes places.
    for (x, y) in [(one.x + 30, one.y - 5), (20, HEIGHT - 5)] {
        at.to(one.x + 20, one.y - 5, 0, &l);
        at.to(one.x + 20, one.y - 5, LEFT, &l);
        at.to(x, y, LEFT, &l);
        assert_eq!(at.to(x, y, 0, &l), []);
    }
}

#[test]
fn what_is_held_does_nothing_to_another() {
    let windows = [1, 2];
    let l = layout(&windows);
    let two = content(1);
    let mut at = At::new();
    at.to(two.x + 10, two.y + 20, 0, &l);
    at.to(two.x + 10, two.y + 20, LEFT, &l);
    // The window goes while the button is down: its place is another's now,
    // which hears nothing of this press, not even its end.
    let left = [1];
    let after = layout(&left);
    assert_eq!(at.to(two.x + 11, two.y + 20, LEFT, &after), []);
    assert_eq!(at.to(two.x + 12, two.y + 20, 0, &after), []);
    // Pressed while the text was shown, and still down when the windows are.
    let mut mouse = Mouse::new();
    mouse.unseen(motion(0, 0, LEFT), &l);
    assert_eq!(mouse.report(motion(1, 0, LEFT), &l), [None, None]);
    assert_eq!(mouse.report(motion(1, 0, 0), &l), [None, None]);
}

#[test]
fn a_mouse_that_goes_lets_go() {
    let windows = [1, 2];
    let l = layout(&windows);
    let one = content(0);
    let mut at = At::new();
    at.to(one.x + 3, one.y + 4, 0, &l);
    at.to(one.x + 3, one.y + 4, LEFT, &l);
    let gone: Vec<Action> =
        at.mouse.report(Pointer { gone: true, ..Pointer::default() }, &l).into_iter().flatten().collect();
    assert_eq!(gone, [Action::Tell { number: 1, x: 3, y: 4, buttons: 0, moved: false }]);
    assert_eq!(at.mouse.arrow(WIDTH), None);
}

#[test]
fn a_patch_keeps_its_part_of_what_is_written() {
    let rect = Rect::new(2, 1, 3, 2);
    let mut pixels = [9; 6];
    let mut patch = Patch::new(&mut pixels, rect, 8).expect("fits");
    for y in 0..4u32 {
        let line: Vec<u32> = (0..8).map(|x| y * 10 + x).collect();
        patch.write(y as usize * 8, &line);
    }
    patch.write(8 + 3, &[77]);
    assert_eq!(pixels, [12, 77, 14, 22, 23, 24]);
    let arrow = Arrow { x: 5, y: 5, scale: 2 };
    assert!(arrow.bounds().width * arrow.bounds().height <= ARROW_PIXELS);
    assert_eq!(arrow.at(5, 5), Some(0), "the tip");
    assert_eq!(arrow.at(4, 5), None);
    // The third line of the arrow is black, white, black.
    assert_eq!(arrow.at(7, 9), Some(0x00ff_ffff));
    assert_eq!(arrow.at(9, 9), Some(0));
}

#[test]
fn one_picture_is_laid_on_another_colour_by_colour() {
    let mut under = [0x0000_0000, 0x00ff_ffff, 0x0010_2030];
    console::draw::blend(&mut under, &[0x00ff_ffff, 0x0000_0000, 0x0030_4050], 128);
    assert_eq!(under, [0x007f_7f7f, 0x007f_7f7f, 0x0020_3040]);
    // Nothing of it, and all of it.
    console::draw::blend(&mut under, &[0x0011_2233; 3], 0);
    assert_eq!(under[2], 0x0020_3040);
    console::draw::blend(&mut under, &[0x0011_2233; 3], 999);
    assert_eq!(under, [0x0011_2233; 3]);
}
