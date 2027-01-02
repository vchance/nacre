//! What the person chose to do in the space (docs/design-ui.md 9f), on its way
//! from the shell's drawing thread to the shell's prompt.

/// An act: a command of the shell's, by its parts and not as text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Deed {
    /// `undo` with this run's number.
    Undo(u32),
}

/// The one act that waits, and whether the prompt does. An act is for the
/// prompt that waited when it was chosen, and for no later one: whatever else
/// that prompt gets, the act is gone, so that an Enter pressed later brings up
/// no question that nobody expects any more.
#[derive(Debug, Default)]
pub struct Chosen {
    waits: bool,
    deed: Option<Deed>,
}

impl Chosen {
    pub const fn new() -> Chosen {
        Chosen { waits: false, deed: None }
    }

    /// The shell is about to read at its prompt, with no part of a line before
    /// (`free`), or to read something else.
    pub fn open(&mut self, free: bool) {
        *self = Chosen { waits: free, deed: None };
    }

    /// The person chose `deed`: whether it waits for the prompt now. If so the
    /// prompt is to be ended with an empty line.
    pub fn offer(&mut self, deed: Deed) -> bool {
        self.deed = self.waits.then_some(deed);
        self.waits
    }

    /// The prompt could not be ended: the act is gone.
    pub fn withdraw(&mut self) {
        self.deed = None;
    }

    /// The read came back, with `line` if it brought one: the act that is to be
    /// done now. Only an empty line brings one, and nothing waits after it.
    pub fn close(&mut self, line: Option<&[u8]>) -> Option<Deed> {
        let deed = self.deed.filter(|_| line == Some(b"\n"));
        *self = Chosen::new();
        deed
    }
}
