//! The server's state for one console. The program around it receives the
//! messages, keeps the reply object of a waiting reader and the capability of
//! a watch, and moves bytes to and from a UART.

use crate::line::{LineDiscipline, LineEvent, Read};
use crate::protocol::{
    Chunk, DESK_BADGE, DEVICE_BADGE, DecodeError, Device, Error, KEYS_BADGE, MOUSE_BADGE, Message, Mode, Op, Pointer, Reply, Request, Size,
    WINDOW_BADGE,
};

/// What is to be done with a message before anything else is, by the badge it
/// came through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    /// Scan codes from the USB keyboard's driver.
    Keys(Chunk),
    /// The screen program's picture, whose memory the message carries.
    Picture { bytes: u64, width: u32, height: u32 },
    /// The lender says who has the terminal.
    Holder(Chunk),
    /// What the mouse did: take it and answer [`Reply::Pointed`].
    Pointer(Pointer),
    /// What the root task asks of a device on an unnamed port.
    Device(Device),
    /// Answer this and do nothing else.
    Refused(Reply),
    /// Neither: a client's.
    Client,
}

/// Whether `badge` is a program's window's.
pub fn is_window(badge: u64) -> bool {
    badge & WINDOW_BADGE != 0
}

/// Which badge may ask what:
///
/// - a window's ([`WINDOW_BADGE`]): nothing yet. Every request is refused: it
///   writes nothing on the text face, reads nothing typed, watches nothing and
///   hands over no stream (docs/design-ui.md 2.3);
/// - [`KEYS_BADGE`]: [`Request::Keys`] and nothing else, so it reads nothing;
/// - [`DESK_BADGE`]: [`Request::Picture`] and nothing else;
/// - [`MOUSE_BADGE`]: [`Request::Pointer`] and nothing else;
/// - [`DEVICE_BADGE`]: [`Request::Device`] and nothing else;
/// - no other badge sends any of those, and only the lender, with no badge,
///   says who has the terminal ([`Request::Holder`]).
pub fn gate(badge: u64, message: &Message) -> Gate {
    let refused = || {
        let op = match Request::decode(message) {
            Ok(request) => Some(request.op()),
            Err(DecodeError::Protocol | DecodeError::Operation) => None,
            Err(_) => op_of(message),
        };
        Gate::Refused(Reply::Failed {
            op,
            error: Error::Malformed,
        })
    };
    if is_window(badge) {
        return refused();
    }
    match Request::decode(message) {
        Ok(Request::Keys(codes)) if badge == KEYS_BADGE => Gate::Keys(codes),
        Ok(Request::Picture { bytes, width, height }) if badge == DESK_BADGE => {
            Gate::Picture { bytes, width, height }
        }
        Ok(Request::Pointer(pointer)) if badge == MOUSE_BADGE => Gate::Pointer(pointer),
        Ok(Request::Device(device)) if badge == DEVICE_BADGE => Gate::Device(device),
        _ if [KEYS_BADGE, DESK_BADGE, MOUSE_BADGE, DEVICE_BADGE].contains(&badge) => refused(),
        // Whatever is wrong with it, it is not another's to send.
        Err(DecodeError::Protocol) => Gate::Client,
        Ok(Request::Holder(name)) if badge == 0 => Gate::Holder(name),
        _ if matches!(op_of(message), Some(Op::Keys | Op::Picture | Op::Holder | Op::Pointer | Op::Device)) => refused(),
        _ => Gate::Client,
    }
}

/// Signal `bits` on the notification `to`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Signal<W> {
    pub to: W,
    pub bits: u64,
}

/// What the program does after one message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Handled<W> {
    /// The answer to this message. `None`: it is a read that waits, so the
    /// reply object is kept.
    pub reply: Option<Reply>,
    /// The answer to the read that was waiting before this message.
    pub reader: Option<Reply>,
    /// A capability the console no longer wants: delete it.
    pub release: Option<W>,
}

/// What the program does after one typed byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Typed<W> {
    /// The answer to the read that was waiting.
    pub reader: Option<Reply>,
    pub signal: Option<Signal<W>>,
}

/// The per-console counts of docs/terminal.md section 5 that the console can
/// know.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub dropped: u64,
    pub resets: u64,
    /// Interrupt keys that ended a waiting read.
    pub interrupts_read: u64,
    /// Interrupt keys that signalled the watch.
    pub interrupts_watch: u64,
    /// Interrupt keys kept for the next read, as nobody heard them.
    pub interrupts_kept: u64,
}

#[derive(Clone, Copy, Debug)]
struct Watch<W> {
    to: W,
    interrupt: u64,
    size: u64,
}

/// One console. `W` names a notification capability, a slot for instance.
///
/// Output goes to a sink that takes all of a slice or returns false, such as
/// [`Ring::push_all`](crate::Ring::push_all) on the transmit buffer.
#[derive(Clone, Debug)]
pub struct Console<W> {
    line: LineDiscipline,
    /// The `max` of the read that waits.
    waiting: Option<u8>,
    watch: Option<Watch<W>>,
    /// The interrupt key was pressed when no read waited and no watch took
    /// it: the next read is answered with it.
    interrupted: bool,
    size: Size,
    bytes_in: u64,
    bytes_out: u64,
    resets: u64,
    interrupts: [u64; 3],
}

impl<W: Copy> Console<W> {
    pub fn new(size: Size) -> Self {
        Console {
            line: LineDiscipline::new(),
            waiting: None,
            watch: None,
            interrupted: false,
            size,
            bytes_in: 0,
            bytes_out: 0,
            resets: 0,
            interrupts: [0; 3],
        }
    }

    pub fn mode(&self) -> Mode {
        self.line.mode()
    }

    /// Whether a line is begun in the editor: line mode, and not ended.
    pub fn is_editing(&self) -> bool {
        !self.line.editing().is_empty()
    }

    /// Whether a read waits, and so a reply object is held.
    pub fn is_reading(&self) -> bool {
        self.waiting.is_some()
    }

    /// Whether Ctrl-C has somebody to signal while nobody reads.
    pub fn is_watched(&self) -> bool {
        self.watch.is_some()
    }

    pub fn counters(&self) -> Counters {
        Counters {
            bytes_in: self.bytes_in,
            bytes_out: self.bytes_out,
            dropped: self.line.dropped(),
            resets: self.resets,
            interrupts_read: self.interrupts[0],
            interrupts_watch: self.interrupts[1],
            interrupts_kept: self.interrupts[2],
        }
    }

    /// Handles a received message. `cap` is the capability it carried, if it
    /// carried one. A message that is refused changes nothing.
    pub fn handle(
        &mut self,
        message: &Message,
        cap: Option<W>,
        output: &mut dyn FnMut(&[u8]) -> bool,
    ) -> Handled<W> {
        let mut handled = Handled {
            reply: None,
            reader: None,
            release: None,
        };
        let request = match Request::decode(message) {
            // The message says it carries what the program says it does.
            Ok(request) if usize::from(message.caps) == usize::from(cap.is_some()) => request,
            refused => {
                let op = match refused {
                    Ok(request) => Some(request.op()),
                    Err(DecodeError::Protocol | DecodeError::Operation) => None,
                    Err(_) => op_of(message),
                };
                handled.reply = Some(Reply::Failed {
                    op,
                    error: Error::Malformed,
                });
                handled.release = cap;
                return handled;
            }
        };
        handled.reply = match request {
            // The program asks `gate` first and never brings one here.
            Request::Keys(_) => Some(Reply::Failed {
                op: Some(Op::Keys),
                error: Error::Malformed,
            }),
            // The program's own to do: it never brings one here.
            Request::Stream
            | Request::Drain { .. }
            | Request::Picture { .. }
            | Request::Holder(_)
            | Request::Pointer(_)
            | Request::Device(_) => {
                handled.release = cap;
                Some(Reply::Failed {
                    op: Some(request.op()),
                    error: Error::Malformed,
                })
            }
            Request::Write(data) => Some(Reply::Written(self.text(data.as_bytes(), output) as u8)),
            Request::Read { max } => {
                if self.waiting.is_some() {
                    Some(Reply::Failed {
                        op: Some(Op::Read),
                        error: Error::Busy,
                    })
                } else if core::mem::take(&mut self.interrupted) {
                    Some(Reply::Input {
                        data: Chunk::default(),
                        end: false,
                        interrupted: true,
                    })
                } else {
                    let now = self.take(max);
                    if now.is_none() {
                        self.waiting = Some(max);
                    }
                    now
                }
            }
            Request::Mode(mode) => {
                let before = self.line.mode();
                self.line.set_mode(mode);
                // Raw mode has no interrupt.
                self.interrupted &= !mode.raw;
                handled.reader = self.wake();
                Some(Reply::Mode(before))
            }
            Request::Size => Some(Reply::Size(self.size)),
            Request::Watch { interrupt, size } => {
                let new = cap.map(|to| Watch {
                    to,
                    interrupt,
                    size,
                });
                handled.release = core::mem::replace(&mut self.watch, new).map(|w| w.to);
                Some(Reply::Watching)
            }
            Request::Reset => {
                // Input not yet read stays; every setting goes.
                if self.waiting.take().is_some() {
                    handled.reader = Some(Reply::Failed {
                        op: Some(Op::Read),
                        error: Error::Cancelled,
                    });
                }
                self.line.set_mode(Mode::default());
                // What was pressed was for the holder before.
                self.interrupted = false;
                handled.release = self.watch.take().map(|w| w.to);
                self.resets = self.resets.saturating_add(1);
                Some(Reply::Reset)
            }
        };
        handled
    }

    /// Takes one byte from the terminal.
    ///
    /// The interrupt key ends a waiting read, which tells the holder that is
    /// reading; with no read waiting, the watch is signalled; with no watch
    /// that takes it, it is kept and ends the next read at once.
    pub fn typed(&mut self, byte: u8, output: &mut dyn FnMut(&[u8]) -> bool) -> Typed<W> {
        self.bytes_in = self.bytes_in.saturating_add(1);
        let mut sent = 0;
        let event = self.line.input(byte, &mut |bytes| {
            let taken = output(bytes);
            if taken {
                sent += bytes.len() as u64;
            }
            taken
        });
        self.bytes_out = self.bytes_out.saturating_add(sent);
        let mut typed = Typed {
            reader: None,
            signal: None,
        };
        match event {
            LineEvent::Interrupt if self.waiting.is_some() => {
                self.waiting = None;
                self.interrupts[0] = self.interrupts[0].saturating_add(1);
                typed.reader = Some(Reply::Input {
                    data: Chunk::default(),
                    end: false,
                    interrupted: true,
                });
            }
            LineEvent::Interrupt => {
                typed.signal = self.watch.and_then(|w| signal(w.to, w.interrupt));
                // A program between its prompt and its read is not reading
                // yet: without this the key would be lost and the read that
                // follows would wait as if it had not been pressed.
                self.interrupted = typed.signal.is_none();
                let kept = usize::from(self.interrupted);
                self.interrupts[1 + kept] = self.interrupts[1 + kept].saturating_add(1);
            }
            LineEvent::None => typed.reader = self.wake(),
        }
        typed
    }

    /// The transport says the terminal's size is now this.
    pub fn resized(&mut self, size: Size) -> Option<Signal<W>> {
        if size == self.size {
            return None;
        }
        self.size = size;
        self.watch.and_then(|w| signal(w.to, w.size))
    }

    /// Writes `bytes`, as a write message or a stream brings them, and
    /// returns how many the sink took. In line mode a `\n` goes out as
    /// `\r\n`, both or neither.
    pub fn text(&mut self, bytes: &[u8], output: &mut dyn FnMut(&[u8]) -> bool) -> usize {
        let mut taken = 0;
        for &byte in bytes {
            let out: &[u8] = if byte == b'\n' && !self.line.mode().raw {
                b"\r\n"
            } else {
                core::slice::from_ref(&byte)
            };
            if !output(out) {
                break;
            }
            self.bytes_out = self.bytes_out.saturating_add(out.len() as u64);
            taken += 1;
        }
        taken
    }

    fn take(&mut self, max: u8) -> Option<Reply> {
        let (data, end) = match self.line.read(usize::from(max))? {
            Read::Data(data) => (data, false),
            Read::End => (Chunk::default(), true),
        };
        Some(Reply::Input {
            data,
            end,
            interrupted: false,
        })
    }

    /// Answers the waiting read if there is now input.
    fn wake(&mut self) -> Option<Reply> {
        let reply = self.take(self.waiting?)?;
        self.waiting = None;
        Some(reply)
    }
}

fn signal<W>(to: W, bits: u64) -> Option<Signal<W>> {
    (bits != 0).then_some(Signal { to, bits })
}

/// The operation a refused message of this protocol names, if it is one.
fn op_of(message: &Message) -> Option<Op> {
    Op::from_byte(message.info & 0xff)
}
