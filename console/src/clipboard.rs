//! The copied text (docs/design-ui.md 2.6), which the console holds: no
//! program can read it, and none learns that something was copied elsewhere.
//! Only the person's chords move it. **Whatever was copied, what is pasted is
//! printable text on one line**: no Enter, no Esc, no control byte, so that a
//! program that answers a copy with a command cannot have it run.

/// The most bytes held. A paste into a window goes through its ring of
/// events, eight bytes a record, which this leaves room in.
pub const MOST: usize = 256;
/// How long a window that was asked to copy has to answer.
pub const ANSWER: u64 = 5_000_000_000;
/// How long the text is held.
pub const KEPT: u64 = 600_000_000_000;

pub struct Clipboard {
    text: [u8; MOST],
    len: usize,
    taken_at: u64,
    /// The window that was asked, and when.
    asked: Option<(u32, u64)>,
}

impl Default for Clipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl Clipboard {
    pub const fn new() -> Self {
        Clipboard { text: [0; MOST], len: 0, taken_at: 0, asked: None }
    }

    /// Window `number` was asked to copy at `now`.
    pub fn ask(&mut self, number: u32, now: u64) {
        self.asked = Some((number, now));
    }

    /// Whether window `number` may answer a copy at `now`: once, if it was
    /// the last asked and not too long ago.
    pub fn answers(&mut self, number: u32, now: u64) -> bool {
        match self.asked {
            Some((asked, then)) if asked == number && now.saturating_sub(then) <= ANSWER => {
                self.asked = None;
                true
            }
            _ => false,
        }
    }

    /// Holds `text`, of which what cannot be pasted is left out: a line end
    /// or a tab is a blank, and every other byte that is not printable ASCII
    /// is gone.
    pub fn hold(&mut self, text: &[u8], now: u64) {
        self.len = 0;
        for &byte in text {
            let byte = match byte {
                b'\t' | b'\n' | b'\r' => b' ',
                b' '..=b'~' => byte,
                _ => continue,
            };
            let Some(into) = self.text.get_mut(self.len) else {
                break;
            };
            *into = byte;
            self.len += 1;
        }
        self.taken_at = now;
        // What was asked for before is not to replace it.
        self.asked = None;
    }

    /// What a paste at `now` types.
    pub fn text(&mut self, now: u64) -> &[u8] {
        if now.saturating_sub(self.taken_at) > KEPT {
            self.len = 0;
        }
        &self.text[..self.len]
    }

    pub fn is_held(&self) -> bool {
        self.len != 0
    }
}
