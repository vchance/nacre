//! The mouse's pointer (docs/design-ui.md 2.4, stage 5): where it is, which
//! window or the shell's pane it is over, who is told, and the arrow. Pure:
//! the console keeps one, and no program can ask it anything or move it.
//!
//! **A press goes where the console's own layout says**, whatever the picture
//! shows. **A window's program learns of the pointer only while it is over the
//! window's content, or while a button that went down there is held**, and
//! then in the content's own pixels, cut to its edges.

use crate::draw::Rect;
use crate::protocol::Pointer as Report;
use crate::render::Surface;
use crate::window::{self, Focus};

/// The button that selects and moves.
pub const LEFT: u8 = 1;

/// The arrow, in dots: `X` black, `.` white. Its tip, the top left dot, is
/// where the pointer is.
const ARROW: [&[u8]; 17] = [
    b"X",
    b"XX",
    b"X.X",
    b"X..X",
    b"X...X",
    b"X....X",
    b"X.....X",
    b"X......X",
    b"X.......X",
    b"X........X",
    b"X.....XXXXX",
    b"X..X..X",
    b"X.X X..X",
    b"XX  X..X",
    b"X    X..X",
    b"     X..X",
    b"      XX",
];
const ARROW_WIDE: usize = 11;
/// The most pixels of one line of the arrow.
pub const ARROW_SPAN: usize = ARROW_WIDE * 4;
/// The most pixels the arrow's rectangle holds.
pub const ARROW_PIXELS: usize = ARROW_SPAN * ARROW.len() * 4;

/// The arrow as it lies on the screen, at a whole number of pixels to a dot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Arrow {
    pub x: usize,
    pub y: usize,
    pub scale: usize,
}

impl Arrow {
    /// The pixels it may cover.
    pub fn bounds(self) -> Rect {
        Rect::new(self.x, self.y, ARROW_WIDE * self.scale, ARROW.len() * self.scale)
    }

    /// The colour of the arrow at `x`, `y`, if it covers that pixel. Black and
    /// white are the same whatever the screen's order of colours.
    pub fn at(self, x: usize, y: usize) -> Option<u32> {
        let column = x.checked_sub(self.x)?.checked_div(self.scale)?;
        let row = y.checked_sub(self.y)?.checked_div(self.scale)?;
        match ARROW.get(row)?.get(column)? {
            b'X' => Some(0),
            b'.' => Some(0x00ff_ffff),
            _ => None,
        }
    }
}

/// A part of the screen put together in memory: what is written to it inside
/// `rect` is kept, in lines of `rect.width`, and the rest is dropped.
pub struct Patch<'a> {
    pixels: &'a mut [u32],
    rect: Rect,
    stride: usize,
}

impl<'a> Patch<'a> {
    /// `stride` is the screen's; `pixels` holds at least `rect`'s.
    pub fn new(pixels: &'a mut [u32], rect: Rect, stride: usize) -> Option<Patch<'a>> {
        (stride > 0 && rect.width.checked_mul(rect.height)? <= pixels.len()).then_some(Patch { pixels, rect, stride })
    }
}

impl Surface for Patch<'_> {
    /// `pixels` is of one line of the screen.
    fn write(&mut self, at: usize, pixels: &[u32]) {
        let (x, y) = (at % self.stride, at / self.stride);
        let line = Rect::new(x, y, pixels.len(), 1);
        let Some(part) = line.intersection(self.rect) else {
            return;
        };
        let to = (part.y - self.rect.y) * self.rect.width + part.x - self.rect.x;
        self.pixels[to..to + part.width].copy_from_slice(&pixels[part.x - x..part.x - x + part.width]);
    }
}

/// What the console's part of the screen shows.
#[derive(Clone, Copy, Debug)]
pub struct Layout<'a> {
    pub width: usize,
    /// The height below the console's line, and the line's.
    pub area: usize,
    pub line: usize,
    /// The windows, in the order of their tiles.
    pub windows: &'a [u32],
    /// The space is shown, and no window.
    pub space: bool,
}

/// What is under a place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    Nothing,
    /// What a window's program draws.
    Content(u32),
    /// A window's title and frame, which are Nacre's.
    Title(u32),
    /// The shell's pane and the strip over it.
    Pane,
    /// The picture of the space.
    Space,
}

impl Layout<'_> {
    fn scale(&self) -> usize {
        font::scale(self.width)
    }

    fn tiles(&self) -> usize {
        window::tiles_height(self.width, self.area, self.line)
    }

    /// The tile of window `number`, in the area below the line.
    fn tile(&self, number: u32) -> Option<Rect> {
        let index = self.windows.iter().position(|&w| w == number)?;
        Some(window::outer(self.width, self.tiles(), self.windows.len(), index))
    }

    pub fn hit(&self, x: usize, y: usize) -> Hit {
        let Some(y) = y.checked_sub(self.line) else {
            return Hit::Nothing;
        };
        if self.space {
            return Hit::Space;
        }
        if self.windows.is_empty() {
            return Hit::Nothing;
        }
        if y >= self.tiles() {
            return Hit::Pane;
        }
        let inside = |r: Rect| r.intersection(Rect::new(x, y, 1, 1)).is_some();
        for &number in self.windows {
            if let Some(tile) = self.tile(number)
                && inside(tile)
            {
                return match inside(window::content(tile, self.scale())) {
                    true => Hit::Content(number),
                    false => Hit::Title(number),
                };
            }
        }
        Hit::Nothing
    }

    /// `x`, `y` in the content of window `number`, cut to its edges.
    fn within(&self, number: u32, x: usize, y: usize) -> Option<(u16, u16)> {
        let inner = window::content(self.tile(number)?, self.scale());
        let cut = |v: usize, from: usize, size: usize| v.saturating_sub(from).min(size.saturating_sub(1)) as u16;
        Some((cut(x, inner.x, inner.width), cut(y.saturating_sub(self.line), inner.y, inner.height)))
    }

    /// The first line of pixels of the shell's pane's text.
    pub fn pane_top(&self) -> usize {
        self.line + self.tiles() + window::edge(self.scale())
    }
}

/// What the console is to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// A button went down on a window or on the pane: it has the keys now.
    Focus(Focus),
    /// Tell window `number`: `x`, `y` in its content, and the buttons down.
    /// `moved`: only the place is new, so that it may be dropped.
    Tell { number: u32, x: u16, y: u16, buttons: u8, moved: bool },
    /// A button that went down in the pane is held, or was let go: where the
    /// pointer is in pixels from the pane's top left. `pressed`: it just went
    /// down.
    Pane { x: usize, y: usize, buttons: u8, pressed: bool },
    /// A title was dragged onto another window: the two change places.
    Swap(u32, u32),
    /// The left button went down in the space, at this pixel below the line.
    /// The shell hears of nothing else the mouse does there.
    Space { x: u16, y: u16 },
}

/// Where a button that is held went down.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Grab {
    #[default]
    None,
    Content(u32),
    Title(u32),
    Pane,
    /// On nothing, or on something that is no longer there: nothing hears of
    /// it until every button is up.
    Nobody,
}

/// The most things one report can ask of the console.
pub const ACTIONS: usize = 2;

#[derive(Clone, Copy, Debug, Default)]
pub struct Mouse {
    x: usize,
    y: usize,
    buttons: u8,
    there: bool,
    grab: Grab,
}

impl Mouse {
    pub const fn new() -> Mouse {
        Mouse { x: 0, y: 0, buttons: 0, there: false, grab: Grab::None }
    }

    /// The arrow, while there is a mouse.
    pub fn arrow(&self, width: usize) -> Option<Arrow> {
        self.there.then_some(Arrow { x: self.x, y: self.y, scale: font::scale(width) })
    }

    /// Moves by a report. The first puts the pointer in the middle and moves
    /// it from there. A count of the mouse's is a dot of the font.
    fn moved(&mut self, report: Report, layout: &Layout<'_>) -> bool {
        let (width, height) = (layout.width, layout.line + layout.area);
        if !self.there {
            (self.x, self.y, self.there) = (width / 2, height / 2, true);
        }
        let go = |from: usize, by: i16, size: usize| {
            let by = isize::from(by) * layout.scale() as isize;
            from.saturating_add_signed(by).min(size.saturating_sub(1))
        };
        let before = (self.x, self.y);
        (self.x, self.y) = (go(self.x, report.dx, width), go(self.y, report.dy, height));
        before != (self.x, self.y)
    }

    /// While the text is shown: the pointer moves unseen and does nothing, and
    /// a button held then does nothing later.
    pub fn unseen(&mut self, report: Report, layout: &Layout<'_>) {
        if report.gone {
            *self = Mouse::new();
            return;
        }
        self.moved(report, layout);
        self.buttons = report.buttons;
        self.grab = if report.buttons == 0 { Grab::None } else { Grab::Nobody };
    }

    /// The face changed: whatever is held now does nothing.
    pub fn let_go(&mut self) {
        if self.buttons != 0 {
            self.grab = Grab::Nobody;
        }
    }

    /// One report while the picture is shown.
    pub fn report(&mut self, report: Report, layout: &Layout<'_>) -> [Option<Action>; ACTIONS] {
        let mut actions = [None; ACTIONS];
        let mut count = 0;
        let mut act = |action| {
            if let Some(into) = actions.get_mut(count) {
                *into = Some(action);
                count += 1;
            }
        };
        let gone = report.gone;
        let moved = !gone && self.moved(report, layout);
        let buttons = if gone { 0 } else { report.buttons };
        let changed = buttons != self.buttons;
        let pressed = self.buttons == 0 && buttons != 0;
        self.buttons = buttons;
        let (x, y) = (self.x, self.y);
        if pressed {
            self.grab = match layout.hit(x, y) {
                Hit::Content(number) => {
                    act(Action::Focus(Focus::Window(number)));
                    Grab::Content(number)
                }
                Hit::Title(number) => {
                    act(Action::Focus(Focus::Window(number)));
                    Grab::Title(number)
                }
                Hit::Pane => {
                    act(Action::Focus(Focus::Shell));
                    Grab::Pane
                }
                Hit::Space => {
                    if buttons & LEFT != 0 {
                        act(Action::Space { x: x as u16, y: y.saturating_sub(layout.line) as u16 });
                    }
                    Grab::Nobody
                }
                Hit::Nothing => Grab::Nobody,
            };
        }
        match self.grab {
            Grab::Content(number) => match layout.within(number, x, y) {
                Some((x, y)) if moved || changed => {
                    act(Action::Tell { number, x, y, buttons, moved: !changed });
                }
                Some(_) => {}
                None => self.grab = Grab::Nobody,
            },
            Grab::Title(number) => {
                if buttons == 0
                    && !gone
                    && layout.windows.contains(&number)
                    && let Hit::Content(other) | Hit::Title(other) = layout.hit(x, y)
                    && other != number
                {
                    act(Action::Swap(number, other));
                }
            }
            Grab::Pane => {
                if moved || changed {
                    let y = y.saturating_sub(layout.pane_top());
                    act(Action::Pane { x, y, buttons, pressed });
                }
            }
            // Over a window with nothing held: its program hears.
            Grab::None => {
                if moved
                    && let Hit::Content(number) = layout.hit(x, y)
                    && let Some((x, y)) = layout.within(number, x, y)
                {
                    act(Action::Tell { number, x, y, buttons: 0, moved: true });
                }
            }
            Grab::Nobody => {}
        }
        if buttons == 0 {
            self.grab = Grab::None;
        }
        if gone {
            self.there = false;
        }
        actions
    }
}
