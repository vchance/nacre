//! The console protocol (docs/terminal.md) over this program's system calls:
//! the conversion of messages both sides need, and the client.

use console::protocol::{self, Reply, Request, writes, Then};

use crate::{Error, Message, NEVER, NO_SLOT, call};

/// The badge of the capability a parent lends: what it is derived with. The
/// console takes a `Watch` through a capability with no badge as the lender's
/// own, which the interrupt key always signals (docs/terminal.md).
pub const LENT: u64 = 1;
const _: () = assert!(LENT != protocol::KEYS_BADGE);
/// The lender's request for the console's counters, outside the protocol: the
/// answer has the same label and the words bytes in, bytes out, input dropped
/// and resets.
pub const STATS: u32 = 1;
/// In the first word of that request: the answer's words are instead the
/// interrupt keys that ended a read, signalled a watch and were kept for the
/// next read.
pub const INTERRUPTS: u64 = 1;
/// In the first word of that request: the answer's words are instead how long
/// the last picture of half the screen's lines or more took to draw and the
/// longest of them, in microseconds, and how many there have been; then the
/// microseconds from the last key in the space to what it changed, 0 for none.
pub const PICTURES: u64 = 2;
/// In the first word of that request: the answer's words are instead how many
/// writes came as messages, the bytes they gave, and how many times the
/// console has woken for a message or a time of its own.
pub const TEXT: u64 = 3;
/// In the first word of that request: the answer's words are instead the
/// times the console took text from rings, the bytes of it, and the rings it
/// has taken on and refused.
pub const STREAMS: u64 = 4;
/// In the first word of that request: the answer's words are instead the
/// width and height in pixels of the console's part of the screen, its pixels
/// per line and the bytes of its pixels; all 0 where there is no screen.
pub const SCREEN: u64 = 5;
/// In the first word of that request: the answer's words are instead the
/// microseconds the blanking at the start took, one copy of the whole part
/// from memory right after it, and the last copies of the whole of the screen
/// program's picture and of the space's (0 where there was none).
pub const SCREEN_TIMES: u64 = 6;
/// In the first word of that request: the answer's words are instead the
/// microseconds the copy of the space's last frame took, whole or not, and
/// the pixels of the screen it wrote.
pub const SPACE_FRAME: u64 = 7;

/// A protocol message as a message to send, carrying the capability in `cap`.
pub fn to_message(m: &protocol::Message, cap: Option<u64>) -> Message {
    let message = Message::new(m.info as u32, m.words);
    match cap {
        Some(slot) if m.caps == 1 => message.with_capabilities(&[slot as u16], false),
        _ => message,
    }
}

/// A message received, as the protocol sees it, and the slot of the capability
/// that came with it.
pub fn from_message(m: &Message) -> (protocol::Message, Option<u64>) {
    let cap = (m.slots[0] != NO_SLOT).then_some(u64::from(m.slots[0]));
    let message = protocol::Message {
        info: u64::from(m.label),
        words: m.words,
        caps: u8::from(cap.is_some()),
    };
    (message, cap)
}

/// What a read gave.
#[derive(Clone, Copy, Debug)]
pub enum Input {
    /// A line ending in `\n`, or part of one.
    Data(protocol::Chunk),
    /// The user's end of input.
    End,
    /// The interrupt key.
    Interrupted,
}

/// A console held by capability.
#[derive(Clone, Copy)]
pub struct Client {
    pub endpoint: u64,
}

/// Why a console call failed: the call itself, as when the console was taken
/// back, or the console refused it.
#[derive(Clone, Copy, Debug)]
pub enum Failed {
    Call(Error),
    Refused(protocol::Error),
    Garbled,
}

impl Client {
    fn ask(&self, request: Request, cap: Option<u64>) -> Result<Reply, Failed> {
        self.ask_until(request, cap, NEVER)
    }

    fn ask_until(&self, request: Request, cap: Option<u64>, deadline: u64) -> Result<Reply, Failed> {
        let message = to_message(&request.encode(), cap);
        let answer = call(self.endpoint, &message, 0, deadline).map_err(Failed::Call)?;
        match Reply::decode(&from_message(&answer).0) {
            Ok(Reply::Failed { error, .. }) => Err(Failed::Refused(error)),
            Ok(reply) => Ok(reply),
            Err(_) => Err(Failed::Garbled),
        }
    }

    pub fn write(&self, bytes: &[u8]) -> Result<(), Failed> {
        for request in writes(bytes) {
            let Request::Write(chunk) = request else {
                continue;
            };
            let mut rest = chunk.as_bytes();
            while !rest.is_empty() {
                match self.ask(Request::Write(protocol::Chunk::take(rest)), None)? {
                    // Fewer than asked: the console's buffer is full.
                    Reply::Written(n) => rest = &rest[usize::from(n).min(rest.len())..],
                    _ => return Err(Failed::Garbled),
                }
            }
        }
        Ok(())
    }

    pub fn read(&self) -> Result<Input, Failed> {
        self.read_until(NEVER)
    }

    /// [`Self::read`], given up at `deadline`. **The console still has the
    /// read then**, and gives it what comes next, which is lost: a
    /// [`Self::reset`] ends it.
    pub fn read_until(&self, deadline: u64) -> Result<Input, Failed> {
        let max = protocol::DATA as u8;
        match self.ask_until(Request::Read { max }, None, deadline)? {
            Reply::Input {
                interrupted: true, ..
            } => Ok(Input::Interrupted),
            Reply::Input { end: true, .. } => Ok(Input::End),
            Reply::Input { data, .. } => Ok(Input::Data(data)),
            _ => Err(Failed::Garbled),
        }
    }

    /// Sets how input is handled, until the next reset.
    pub fn mode(&self, mode: protocol::Mode) -> Result<(), Failed> {
        self.ask(Request::Mode(mode), None).map(drop)
    }

    /// The terminal's rows and columns; 0 by 0 where it cannot say.
    pub fn size(&self) -> Result<(u16, u16), Failed> {
        match self.ask(Request::Size, None)? {
            Reply::Size(size) => Ok((size.rows, size.columns)),
            _ => Err(Failed::Refused(protocol::Error::Malformed)),
        }
    }

    /// Registers the notification in `notification` for the interrupt key,
    /// with `bits`.
    pub fn watch(&self, notification: u64, bits: u64) -> Result<(), Failed> {
        let request = Request::Watch {
            interrupt: bits,
            size: 0,
        };
        self.ask(request, Some(notification)).map(drop)
    }

    pub fn reset(&self) -> Result<(), Failed> {
        self.ask(Request::Reset, None).map(drop)
    }

    /// Hands the console the ring in the memory in `slot`
    /// (`console::stream`).
    pub fn stream(&self, slot: u64) -> Result<(), Failed> {
        match self.ask(Request::Stream, Some(slot))? {
            Reply::Streaming => Ok(()),
            _ => Err(Failed::Garbled),
        }
    }

    /// Says the program `name` has the terminal, or with "" that none has,
    /// for the console's line; for the lender.
    pub fn holder(&self, name: &str) -> Result<(), Failed> {
        match self.ask(Request::Holder(protocol::Chunk::take(name.as_bytes())), None)? {
            Reply::Held => Ok(()),
            _ => Err(Failed::Garbled),
        }
    }

    /// Has the console take what the rings hold: how many bytes it could not.
    /// What `then` says besides [`Then::Stay`] is the lender's.
    pub fn drain(&self, then: Then) -> Result<u32, Failed> {
        match self.ask(Request::Drain { then }, None)? {
            Reply::Drained { pending } => Ok(pending),
            _ => Err(Failed::Garbled),
        }
    }

    /// Bytes in, bytes out, input dropped and resets; for the lender.
    pub fn stats(&self) -> Result<[u64; 4], Failed> {
        self.counters(0)
    }

    /// Interrupt keys that ended a read, signalled a watch and were kept for
    /// the next read; for the lender.
    pub fn interrupts(&self) -> Result<[u64; 3], Failed> {
        let [read, watch, kept, _] = self.counters(INTERRUPTS)?;
        Ok([read, watch, kept])
    }

    /// The last and the longest time of a picture of half the screen's lines
    /// or more, in microseconds, and how many there were, and the time from
    /// the last key in the space to the screen; for the lender.
    pub fn pictures(&self) -> Result<[u64; 4], Failed> {
        self.counters(PICTURES)
    }

    /// Writes that came as messages, their bytes, and the console's
    /// wake-ups; for the lender.
    pub fn text(&self) -> Result<[u64; 3], Failed> {
        let [messages, bytes, wakes, _] = self.counters(TEXT)?;
        Ok([messages, bytes, wakes])
    }

    /// Times text was taken from rings, its bytes, and the rings taken on
    /// and refused; for the lender.
    pub fn streams(&self) -> Result<[u64; 4], Failed> {
        self.counters(STREAMS)
    }

    /// The console's part of the screen ([`SCREEN`]: width, height, pixels
    /// per line, bytes) and the microseconds its blanking and a copy of it
    /// took ([`SCREEN_TIMES`]); for the lender.
    pub fn screen(&self) -> Result<([u64; 4], [u64; 4]), Failed> {
        Ok((self.counters(SCREEN)?, self.counters(SCREEN_TIMES)?))
    }

    /// Microseconds the copy of the space's last frame took, and its pixels;
    /// for the lender.
    pub fn space_frame(&self) -> Result<[u64; 2], Failed> {
        let [took, pixels, ..] = self.counters(SPACE_FRAME)?;
        Ok([took, pixels])
    }

    fn counters(&self, which: u64) -> Result<[u64; 4], Failed> {
        let request = Message::new(STATS, [which, 0, 0, 0]);
        let answer = call(self.endpoint, &request, 0, NEVER).map_err(Failed::Call)?;
        if answer.label == STATS {
            Ok(answer.words)
        } else {
            Err(Failed::Garbled)
        }
    }
}

/// Formatted output to the console; text that cannot be written is lost.
impl core::fmt::Write for Client {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.write(s.as_bytes()).map_err(|_| core::fmt::Error)
    }
}
