//! The screen program's picture with windows in it (docs/design-ui.md 2.3):
//! a ground, and for each window its frame, its title and the program's own
//! pixels. The same on the host, which draws what the tests compare with.

use crate::draw::{Canvas, Rect, still};
use crate::window;

const GROUND: u32 = 0x0e_2a30;
/// The frame of a window, and the strip over the shell's pane.
pub const FRAME: u32 = 0x35_7a85;
const BARE: u32 = 0x00_0000;
const WORDS: u32 = 0xe8_f4f2;
/// The frame of the window that has the keys, which the console draws.
pub const FOCUS: u32 = 0xff_c040;
/// Pixels of a program's picture copied at a time.
const RUN: usize = 512;

/// What is said of one window.
#[derive(Clone, Copy)]
pub struct Title<'a> {
    pub number: u32,
    pub name: &'a [u8],
}

/// Writes `N  name` and returns its length. A byte that is not printable
/// ASCII is a `?`.
fn titled(title: Title<'_>, out: &mut [u8; 40]) -> usize {
    let mut digits = [0; 10];
    let mut first = digits.len();
    let mut number = title.number;
    loop {
        first -= 1;
        digits[first] = b'0' + (number % 10) as u8;
        number /= 10;
        if number == 0 {
            break;
        }
    }
    let name = title.name.iter().map(|&b| if matches!(b, b' '..=b'~') { b } else { b'?' });
    let mut len = 0;
    for byte in digits[first..].iter().copied().chain(*b"  ").chain(name) {
        if let Some(into) = out.get_mut(len) {
            *into = byte;
            len += 1;
        }
    }
    len
}

/// Draws what is inside `clip`. With no window the whole still picture is
/// drawn instead. `row` gives the pixels of window `index`'s own picture from
/// `x`, `y` into its buffer and says how many there were.
pub fn compose(
    canvas: &mut Canvas<'_>,
    titles: &[Title<'_>],
    clip: Rect,
    row: &mut dyn FnMut(usize, usize, usize, &mut [u32]) -> usize,
) {
    if titles.is_empty() {
        canvas.unclip();
        still(canvas);
        return;
    }
    let (width, area) = canvas.size();
    let scale = font::scale(width);
    canvas.clip(clip);
    canvas.fill(clip, GROUND);
    // The tiles are above the shell's pane, which the console draws.
    let height = window::tiles_height(width, area, crate::bar::height(width));
    let mut buffer = [0; RUN];
    for (index, &title) in titles.iter().enumerate() {
        let outer = window::outer(width, height, titles.len(), index);
        if outer.intersection(clip).is_none() {
            continue;
        }
        // A pixel of ground between two frames.
        let framed = Rect::new(outer.x + scale, outer.y + scale, outer.width.saturating_sub(2 * scale), outer.height.saturating_sub(2 * scale));
        canvas.fill(framed, FRAME);
        let inner = window::content(outer, scale);
        canvas.fill(inner, BARE);
        let mut text = [0; 40];
        let len = titled(title, &mut text);
        let fits = (inner.width / (font::WIDTH * scale)).min(len);
        if let Ok(text) = core::str::from_utf8(&text[..fits]) {
            canvas.text(inner.x, outer.y + 5 * scale, text, scale, WORDS);
        }
        let Some(part) = inner.intersection(clip) else {
            continue;
        };
        for y in part.y..part.y + part.height {
            let mut x = part.x;
            while x < part.x + part.width {
                let want = RUN.min(part.x + part.width - x);
                let got = row(index, x - inner.x, y - inner.y, &mut buffer[..want]).min(want);
                canvas.blit(x, y, &buffer[..got]);
                if got < want {
                    break;
                }
                x += want;
            }
        }
    }
    canvas.unclip();
}

/// The four sides of the frame that says a window has the keys, in the
/// picture's own pixels: inside the tile `outer`, around its content, over
/// the frame the screen program drew.
pub fn focus(outer: Rect, scale: usize) -> [Rect; 4] {
    let r = Rect::new(outer.x + scale, outer.y + scale, outer.width.saturating_sub(2 * scale), outer.height.saturating_sub(2 * scale));
    let thick = 2 * scale;
    [
        Rect::new(r.x, r.y, r.width, thick),
        Rect::new(r.x, (r.y + r.height).saturating_sub(thick), r.width, thick),
        Rect::new(r.x, r.y, thick, r.height),
        Rect::new((r.x + r.width).saturating_sub(thick), r.y, thick, r.height),
    ]
}
