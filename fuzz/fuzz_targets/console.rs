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
/// told only of places inside its window, and only a press chooses one.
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
    let (mut mouse, mut held) = (Mouse::new(), false);
    for (n, bytes) in rest.chunks(4).enumerate() {
        // Windows come and go under the pointer.
        let windows = &numbers[..(usize::from(*count) + n / 7) % 9];
        let layout = Layout { width, area, line, windows };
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
                Action::Focus(_) => assert!(pressed),
                Action::Tell { number, x, y, .. } => {
                    assert!(windows.contains(&number));
                    assert!(usize::from(x) < width && usize::from(y) < area);
                }
                Action::Swap(a, b) => assert!(a != b && windows.contains(&a) && windows.contains(&b)),
                Action::Pane { x, .. } => assert!(x < width),
            }
        }
        if let Some(arrow) = mouse.arrow(width) {
            assert!(arrow.x < width && arrow.y < line + area);
        }
    }
}
