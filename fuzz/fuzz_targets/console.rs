//! Feeds a console arbitrary messages and typed bytes: it must never panic,
//! must accept only canonical messages, and must keep its buffers bounded.
//!
//! Run with `cargo +nightly fuzz run console` from the repository root.
#![no_main]

#[path = "../../console/tests/common/invariants.rs"]
mod invariants;

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    invariants::decoding(&invariants::message(data));
    invariants::session(data);
    invariants::keyboard(data);
    invariants::terminal(data);
    invariants::picture(data);
    invariants::windows(data);
    pointer(data);
});

/// A hostile mouse's reports through to the console's pointer
/// (docs/design-ui.md, stage 5): the arrow stays on the screen, a program is
/// told only of places inside its window, and only a press chooses one. The
/// space comes and goes under it too: there a press is the shell's, by its
/// place, and nothing else is anybody's.
fn pointer(data: &[u8]) {
    use console::pointer::{Action, Layout, Mouse};
    use console::protocol::Pointer;
    let [count, size, rest @ ..] = data else {
        return;
    };
    let width = 640 + usize::from(*size) * 16;
    let line = console::bar::height(width);
    let area = 400 + usize::from(*size) * 4;
    let numbers = [1, 2, 3, 4, 5, 6, 7, 8];
    let (mut mouse, mut held, mut was_space) = (Mouse::new(), false, false);
    for (n, bytes) in rest.chunks(4).enumerate() {
        // The face changes under the pointer, as the key changes it: what is
        // held then is let go.
        let space = bytes[0] & 0x80 != 0 && (usize::from(*count >> 4) + n / 3) % 3 == 0;
        if space != was_space {
            mouse.let_go();
            was_space = space;
        }
        // Windows come and go under the pointer; the space has none.
        let shown = if space { 0 } else { (usize::from(*count) + n / 7) % 9 };
        let windows = &numbers[..shown];
        let layout = Layout { width, area, line, windows, space };
        let Some(motion) = nacre_usb::hid::mouse_report(bytes) else {
            continue;
        };
        let last = bytes.get(3).copied().unwrap_or(0);
        let (dx, dy) = (i16::from(motion.dx) * i16::from(last), i16::from(motion.dy) * i16::from(last));
        let report = Pointer { dx, dy, buttons: motion.buttons, gone: last == 0xff };
        if last == 0xfe {
            mouse.unseen(report, &layout);
            held = !report.gone && report.buttons != 0;
            continue;
        }
        let pressed = !held && !report.gone && report.buttons != 0;
        held = !report.gone && report.buttons != 0;
        for action in mouse.report(report, &layout).into_iter().flatten() {
            match action {
                Action::Focus(_) => assert!(pressed && !space),
                Action::Tell { number, x, y, .. } => {
                    assert!(!space && windows.contains(&number));
                    assert!(usize::from(x) < width && usize::from(y) < area);
                }
                Action::Swap(a, b) => assert!(!space && a != b && windows.contains(&a) && windows.contains(&b)),
                Action::Pane { x, .. } => assert!(!space && x < width),
                Action::Space { x, y } => {
                    assert!(space && pressed && report.buttons & 1 != 0);
                    assert!(usize::from(x) < width && usize::from(y) < area);
                }
            }
        }
        if let Some(arrow) = mouse.arrow(width) {
            assert!(arrow.x < width && arrow.y < line + area);
        }
    }
}
