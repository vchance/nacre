//! The console protocol (docs/terminal.md section 3) as IPC messages.
//!
//! A message is the label in the info word, four data words and capabilities.
//! The label is `PROTOCOL << 16 | error << 8 | operation`. A request has error
//! 0; a reply has bit 7 of the operation set and, in the error byte, 0 or an
//! [`Error`].
//!
//! | operation | request words | caps | reply words |
//! |---|---|---|---|
//! | 1 write | length, 24 bytes | 0 | bytes taken |
//! | 2 read | most bytes wanted (1..=24) | 0 | length \| flags << 32, 24 bytes |
//! | 3 mode | [`Mode`] bits | 0 | the mode before |
//! | 4 size | | 0 | rows, columns |
//! | 5 watch | interrupt bits, size bits | 0 or 1 | |
//! | 6 reset | | 0 | |
//! | 7 keys | length, 24 bytes of scan codes | 0 | caps lock on |
//! | 8 stream | the memory's bytes | 1 | |
//! | 9 drain | then: 0, 1 close, 2 drop | 0 | bytes not taken |
//! | 10 picture | session, the memory's bytes, width \| height << 32 | 1 | |
//! | 11 holder | session << 32 \| length, 24 bytes of a name | 0 | |
//!
//! `picture` is the screen program's alone ([`DESK_BADGE`],
//! docs/design-ui.md 2.2) and `holder` the lender's alone: the name of the
//! program that has the terminal, empty when none has, for the console's own
//! line. A session is the one there is, 0.
//!
//! `stream` hands the console a ring of text ([`crate::stream`],
//! docs/design-console-stream.md), and `drain` has it take what the rings
//! hold.
//!
//! `keys` is not a client's: only the USB keyboard's driver sends it, through
//! the capability badged [`KEYS_BADGE`], and that badge may ask nothing else
//! ([`crate::gate`]).
//!
//! Bytes are packed little-endian into words 1 to 3. Encoding is canonical:
//! every word, byte and bit not used is zero, and decoding refuses a message
//! where one is not.

use abi::{MESSAGE_WORDS, info};

/// The top half of every label: "CO".
pub const PROTOCOL: u64 = 0x434f;
/// The most bytes one write or read carries.
pub const DATA: usize = (MESSAGE_WORDS - 1) * 8;
/// Set in the operation byte of a reply.
const REPLY: u64 = 0x80;
/// Read reply flags, in the top half of word 0.
const END: u64 = 1;
const INTERRUPTED: u64 = 2;

/// The badge of the capability the root task gives the USB keyboard's driver,
/// and the only one that may send [`Request::Keys`]. A badge is set once, so
/// no capability that is lent to a program (badged already) can be made into
/// one; only who holds a capability with no badge could, and that is the root
/// task and the shell, which are what is typed to.
pub const KEYS_BADGE: u64 = 2;

/// The badge of the capability the root task gives the screen program, which
/// may send [`Request::Picture`] and nothing else.
pub const DESK_BADGE: u64 = 3;

/// The badge of the capability the root task gives the USB mouse's driver,
/// and the only one that may send [`Request::Pointer`], which is all it may
/// send: it moves and presses, and reads nothing.
pub const MOUSE_BADGE: u64 = 4;

/// The badge of the capability the root task keeps for the USB supervisor
/// itself, and the only one that may send [`Request::Device`], which is all it
/// may send: no driver is given it.
pub const DEVICE_BADGE: u64 = 5;

/// What a mouse did since it last said: how far it moved, in its own counts,
/// to the right and down, and the buttons that are down now (bit 0 the left, 1
/// the right, 2 the middle). `gone`: there is no mouse now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pointer {
    pub dx: i16,
    pub dy: i16,
    pub buttons: u8,
    pub gone: bool,
}

/// What the root task asks and says of a keyboard or a mouse on a port the
/// boot options do not name (docs/design-usb.md 5.2; [`ask`](crate::ask)). It
/// is sent with [`DEVICE_BADGE`]. `what` is one of the numbers of [`device`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Device {
    pub what: u8,
    /// A mouse; else a keyboard.
    pub mouse: bool,
    /// Another of the kind is in use, which a `yes` puts aside.
    pub replaces: bool,
    /// The port path's word.
    pub place: u32,
}

/// The numbers of a [`Device`] and of [`Reply::Device`]'s state.
pub mod device {
    /// Is there a keyboard? The state is [`NONE`], [`PENDING`] or [`THERE`].
    pub const KEYBOARDS: u8 = 0;
    /// Say that the one at `place` is used, without a question.
    pub const SAY: u8 = 1;
    /// Put the question. The state is [`OPEN`].
    pub const ASK: u8 = 2;
    /// What became of it: [`NONE`], [`OPEN`], [`YES`] or [`NO`]. An answer is
    /// given once.
    pub const POLL: u8 = 3;
    /// Nobody is to answer it any more: its device has left.
    pub const WITHDRAW: u8 = 4;

    pub const NONE: u8 = 0;
    pub const PENDING: u8 = 1;
    pub const THERE: u8 = 2;
    pub const OPEN: u8 = 1;
    pub const YES: u8 = 2;
    pub const NO: u8 = 3;
}

/// The bit of every badge of a program's window (docs/design-ui.md 2.3): a
/// range of their own, so that no window's number is a lent console's badge or
/// the keys'. Nothing it may ask exists yet: every request is refused.
pub const WINDOW_BADGE: u64 = 1 << 63;

/// The one session there is (docs/design-ui.md 8a.1).
pub const SESSION: u64 = 0;

/// A message as it is sent or received.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Message {
    /// The info word. Decoding looks only at its label: the flags are the
    /// kernel's.
    pub info: u64,
    pub words: [u64; MESSAGE_WORDS],
    /// How many capabilities it carries.
    pub caps: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Write = 1,
    Read = 2,
    Mode = 3,
    Size = 4,
    Watch = 5,
    Reset = 6,
    Keys = 7,
    Stream = 8,
    Drain = 9,
    Picture = 10,
    Holder = 11,
    Pointer = 12,
    Device = 13,
}

impl Op {
    pub(crate) fn from_byte(byte: u64) -> Option<Op> {
        [
            Op::Write,
            Op::Read,
            Op::Mode,
            Op::Size,
            Op::Watch,
            Op::Reset,
            Op::Keys,
            Op::Stream,
            Op::Drain,
            Op::Picture,
            Op::Holder,
            Op::Pointer,
            Op::Device,
        ]
        .into_iter()
        .find(|&op| op as u64 == byte)
    }
}

/// Why a request failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The console could not decode the request.
    Malformed = 1,
    /// Another read is already waiting on this console.
    Busy = 2,
    /// The console was reset while the request waited.
    Cancelled = 3,
}

/// Why a message is not one of this protocol's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// Another protocol's label.
    Protocol,
    /// No such operation.
    Operation,
    /// The wrong number of capabilities.
    Capabilities,
    /// A value out of range, or an unused word, byte or bit not zero.
    Value,
}

/// Up to [`DATA`] bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Chunk {
    len: u8,
    /// Zero past `len`.
    bytes: [u8; DATA],
}

impl Chunk {
    /// The first [`DATA`] bytes of `from`, or all of it if it is shorter.
    pub fn take(from: &[u8]) -> Chunk {
        let len = from.len().min(DATA);
        let mut bytes = [0; DATA];
        bytes[..len].copy_from_slice(&from[..len]);
        Chunk {
            len: len as u8,
            bytes,
        }
    }

    /// Appends a byte; false if the chunk is full.
    pub fn push(&mut self, byte: u8) -> bool {
        let Some(slot) = self.bytes.get_mut(usize::from(self.len)) else {
            return false;
        };
        *slot = byte;
        self.len += 1;
        true
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }

    pub fn len(&self) -> usize {
        usize::from(self.len)
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(crate) fn encode(&self, words: &mut [u64; MESSAGE_WORDS]) {
        for (word, bytes) in words[1..].iter_mut().zip(self.bytes.chunks_exact(8)) {
            let mut le = [0; 8];
            le.copy_from_slice(bytes);
            *word = u64::from_le_bytes(le);
        }
    }

    pub(crate) fn decode(len: u64, words: &[u64; MESSAGE_WORDS]) -> Result<Chunk, DecodeError> {
        if len > DATA as u64 {
            return Err(DecodeError::Value);
        }
        let mut bytes = [0; DATA];
        for (word, bytes) in words[1..].iter().zip(bytes.chunks_exact_mut(8)) {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
        if bytes[len as usize..].iter().any(|&b| b != 0) {
            return Err(DecodeError::Value);
        }
        Ok(Chunk {
            len: len as u8,
            bytes,
        })
    }
}

/// How input is handled. The default, and what a reset returns to, is line
/// mode with echo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode {
    /// Bytes as they arrive, instead of edited lines. Also stops the console
    /// turning a written `\n` into `\r\n`.
    pub raw: bool,
    pub echo: bool,
}

impl Default for Mode {
    fn default() -> Self {
        Mode {
            raw: false,
            echo: true,
        }
    }
}

impl Mode {
    pub const RAW: Mode = Mode {
        raw: true,
        echo: false,
    };

    fn bits(self) -> u64 {
        u64::from(self.raw) | u64::from(self.echo) << 1
    }

    fn from_bits(bits: u64) -> Result<Mode, DecodeError> {
        if bits > 3 {
            return Err(DecodeError::Value);
        }
        Ok(Mode {
            raw: bits & 1 != 0,
            echo: bits & 2 != 0,
        })
    }
}

/// Rows and columns; 0 means unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Size {
    pub rows: u16,
    pub columns: u16,
}

/// What becomes of the lent rings in a `drain`. Only the capability with no
/// badge may ask for anything but `Stay`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Then {
    /// They stay.
    Stay = 0,
    /// They give what they hold now, and go.
    Close = 1,
    /// They go, and what they hold is not put out.
    Drop = 2,
}

/// What a client asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    /// Output bytes. The reply says how many were taken.
    Write(Chunk),
    /// Wait for input, taking at most `max` bytes (1 to [`DATA`]; values
    /// outside are brought inside when encoded).
    Read {
        max: u8,
    },
    Mode(Mode),
    Size,
    /// Register the notification whose capability the message carries, to be
    /// signalled with `interrupt` when the interrupt key is pressed and with
    /// `size` when the size changes. 0 asks for neither signal. With both 0
    /// the message carries no capability and the registration is dropped.
    Watch {
        interrupt: u64,
        size: u64,
    },
    /// Return every setting to its default: sent by a lender once it has
    /// revoked what it lent.
    Reset,
    /// Scan codes of set 1 from a keyboard that is not the console's own.
    Keys(Chunk),
    /// The memory the message carries is a ring of text, of
    /// [`stream::BYTES`](crate::stream::BYTES).
    Stream,
    /// Take what the rings hold, and then as [`Then`] says.
    Drain {
        then: Then,
    },
    /// The memory the message carries, of `bytes` bytes, is the screen
    /// program's picture of `width` by `height` pixels
    /// ([`picture`](crate::picture)).
    Picture {
        bytes: u64,
        width: u32,
        height: u32,
    },
    /// The program that has the terminal is `name`; empty when none has.
    Holder(Chunk),
    /// What a mouse that is not the console's own did.
    Pointer(Pointer),
    /// Of a keyboard or mouse on a port that is not named.
    Device(Device),
}

/// What the console answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    /// Fewer than asked means the output buffer is full: send the rest again.
    Written(u8),
    /// In line mode `data` is a line ending in `\n`, or part of one. `end`
    /// is the user's end of input, `interrupted` the interrupt key; with
    /// either, `data` is empty.
    Input {
        data: Chunk,
        end: bool,
        interrupted: bool,
    },
    /// The mode there was before.
    Mode(Mode),
    Size(Size),
    Watching,
    Reset,
    /// The keys were taken; `caps_lock` is the lock's state after them, for
    /// the keyboard's lamp.
    Keys {
        caps_lock: bool,
    },
    /// The ring is taken on.
    Streaming,
    /// What the rings held was taken, but for `pending` bytes, which the port
    /// had no room for.
    Drained {
        pending: u32,
    },
    /// The picture was taken on.
    Pictured,
    /// The name was noted.
    Held,
    /// The pointer's report was taken.
    Pointed,
    /// The state, by [`device`], and how many of the USB keyboard's codes have
    /// typed something since the console started.
    Device {
        state: u8,
        typed: u32,
    },
    /// `op` is `None` if the request's operation was not known.
    Failed {
        op: Option<Op>,
        error: Error,
    },
}

fn label(op: u64, error: u64) -> u64 {
    PROTOCOL << 16 | error << 8 | op
}

/// The operation and error bytes of a label of this protocol.
fn split_label(message: &Message) -> Result<(u64, u64), DecodeError> {
    let label = message.info & info::LABEL;
    if label >> 16 != PROTOCOL {
        return Err(DecodeError::Protocol);
    }
    Ok((label & 0xff, label >> 8 & 0xff))
}

fn zero(words: &[u64]) -> Result<(), DecodeError> {
    if words.iter().all(|&w| w == 0) {
        Ok(())
    } else {
        Err(DecodeError::Value)
    }
}

impl Request {
    pub fn op(&self) -> Op {
        match self {
            Request::Write(_) => Op::Write,
            Request::Read { .. } => Op::Read,
            Request::Mode(_) => Op::Mode,
            Request::Size => Op::Size,
            Request::Watch { .. } => Op::Watch,
            Request::Reset => Op::Reset,
            Request::Keys(_) => Op::Keys,
            Request::Stream => Op::Stream,
            Request::Drain { .. } => Op::Drain,
            Request::Picture { .. } => Op::Picture,
            Request::Holder(_) => Op::Holder,
            Request::Pointer(_) => Op::Pointer,
            Request::Device(_) => Op::Device,
        }
    }

    /// The client's side. A [`Request::Watch`] with a signal to deliver has
    /// `caps` 1: the caller puts the notification's slot in the slots word.
    pub fn encode(&self) -> Message {
        let mut words = [0; MESSAGE_WORDS];
        let mut caps = 0;
        match *self {
            Request::Write(data) | Request::Keys(data) => {
                words[0] = data.len() as u64;
                data.encode(&mut words);
            }
            Request::Read { max } => words[0] = u64::from(max).clamp(1, DATA as u64),
            Request::Mode(mode) => words[0] = mode.bits(),
            Request::Watch { interrupt, size } => {
                words[0] = interrupt;
                words[1] = size;
                caps = u8::from(interrupt | size != 0);
            }
            Request::Size | Request::Reset => {}
            Request::Stream => {
                words[0] = crate::stream::BYTES as u64;
                caps = 1;
            }
            Request::Drain { then } => words[0] = then as u64,
            Request::Picture { bytes, width, height } => {
                words = [SESSION, bytes, u64::from(width) | u64::from(height) << 32, 0];
                caps = 1;
            }
            Request::Holder(name) => {
                words[0] = name.len() as u64 | SESSION << 32;
                name.encode(&mut words);
            }
            Request::Pointer(p) => {
                words[0] = u64::from(p.dx as u16)
                    | u64::from(p.dy as u16) << 16
                    | u64::from(p.buttons) << 32
                    | u64::from(p.gone) << 40;
            }
            Request::Device(d) => {
                words[0] = u64::from(d.what) | u64::from(d.mouse) << 8 | u64::from(d.replaces) << 9;
                words[1] = u64::from(d.place);
            }
        }
        Message {
            info: label(self.op() as u64, 0),
            words,
            caps,
        }
    }

    /// The server's side.
    pub fn decode(message: &Message) -> Result<Request, DecodeError> {
        let (op, error) = split_label(message)?;
        let op = Op::from_byte(op).ok_or(DecodeError::Operation)?;
        if error != 0 {
            return Err(DecodeError::Value);
        }
        let w = &message.words;
        let caps = u8::from(op == Op::Watch && w[0] | w[1] != 0 || op == Op::Stream || op == Op::Picture);
        if message.caps != caps {
            return Err(DecodeError::Capabilities);
        }
        Ok(match op {
            Op::Write => Request::Write(Chunk::decode(w[0], w)?),
            Op::Keys => Request::Keys(Chunk::decode(w[0], w)?),
            Op::Read => {
                zero(&w[1..])?;
                if !(1..=DATA as u64).contains(&w[0]) {
                    return Err(DecodeError::Value);
                }
                Request::Read { max: w[0] as u8 }
            }
            Op::Mode => {
                zero(&w[1..])?;
                Request::Mode(Mode::from_bits(w[0])?)
            }
            Op::Size => {
                zero(w)?;
                Request::Size
            }
            Op::Watch => {
                zero(&w[2..])?;
                Request::Watch {
                    interrupt: w[0],
                    size: w[1],
                }
            }
            Op::Reset => {
                zero(w)?;
                Request::Reset
            }
            Op::Stream => {
                zero(&w[1..])?;
                if w[0] != crate::stream::BYTES as u64 {
                    return Err(DecodeError::Value);
                }
                Request::Stream
            }
            Op::Drain => {
                zero(&w[1..])?;
                let then = match w[0] {
                    0 => Then::Stay,
                    1 => Then::Close,
                    2 => Then::Drop,
                    _ => return Err(DecodeError::Value),
                };
                Request::Drain { then }
            }
            Op::Picture => {
                zero(&w[3..])?;
                if w[0] != SESSION {
                    return Err(DecodeError::Value);
                }
                Request::Picture {
                    bytes: w[1],
                    width: w[2] as u32,
                    height: (w[2] >> 32) as u32,
                }
            }
            Op::Holder => {
                if w[0] >> 32 != SESSION {
                    return Err(DecodeError::Value);
                }
                Request::Holder(Chunk::decode(w[0] & 0xffff_ffff, w)?)
            }
            Op::Pointer => {
                zero(&w[1..])?;
                let buttons = (w[0] >> 32) as u8;
                if w[0] >> 41 != 0 || buttons > 7 {
                    return Err(DecodeError::Value);
                }
                Request::Pointer(Pointer {
                    dx: w[0] as u16 as i16,
                    dy: (w[0] >> 16) as u16 as i16,
                    buttons,
                    gone: w[0] >> 40 != 0,
                })
            }
            Op::Device => {
                zero(&w[2..])?;
                let what = w[0] as u8;
                if w[0] >> 10 != 0 || what > device::WITHDRAW {
                    return Err(DecodeError::Value);
                }
                Request::Device(Device {
                    what,
                    mouse: w[0] >> 8 & 1 != 0,
                    replaces: w[0] >> 9 & 1 != 0,
                    place: u32::try_from(w[1]).map_err(|_| DecodeError::Value)?,
                })
            }
        })
    }
}

impl Reply {
    /// The server's side.
    pub fn encode(&self) -> Message {
        let mut words = [0; MESSAGE_WORDS];
        let mut error = 0;
        let op = match *self {
            Reply::Written(n) => {
                words[0] = u64::from(n).min(DATA as u64);
                Some(Op::Write)
            }
            Reply::Input {
                data,
                end,
                interrupted,
            } => {
                let mut flags = 0;
                if end {
                    flags |= END;
                }
                if interrupted {
                    flags |= INTERRUPTED;
                }
                words[0] = data.len() as u64 | flags << 32;
                data.encode(&mut words);
                Some(Op::Read)
            }
            Reply::Mode(mode) => {
                words[0] = mode.bits();
                Some(Op::Mode)
            }
            Reply::Size(size) => {
                words[0] = u64::from(size.rows);
                words[1] = u64::from(size.columns);
                Some(Op::Size)
            }
            Reply::Watching => Some(Op::Watch),
            Reply::Reset => Some(Op::Reset),
            Reply::Keys { caps_lock } => {
                words[0] = u64::from(caps_lock);
                Some(Op::Keys)
            }
            Reply::Streaming => Some(Op::Stream),
            Reply::Drained { pending } => {
                words[0] = u64::from(pending);
                Some(Op::Drain)
            }
            Reply::Pictured => Some(Op::Picture),
            Reply::Held => Some(Op::Holder),
            Reply::Pointed => Some(Op::Pointer),
            Reply::Device { state, typed } => {
                words[0] = u64::from(state);
                words[1] = u64::from(typed);
                Some(Op::Device)
            }
            Reply::Failed { op, error: e } => {
                error = e as u64;
                op
            }
        };
        Message {
            info: label(REPLY | op.map_or(0, |op| op as u64), error),
            words,
            caps: 0,
        }
    }

    /// The client's side.
    pub fn decode(message: &Message) -> Result<Reply, DecodeError> {
        let (op, error) = split_label(message)?;
        if op & REPLY == 0 {
            return Err(DecodeError::Operation);
        }
        if message.caps != 0 {
            return Err(DecodeError::Capabilities);
        }
        let op = match op & !REPLY {
            0 => None,
            byte => Some(Op::from_byte(byte).ok_or(DecodeError::Operation)?),
        };
        let w = &message.words;
        if error != 0 {
            let error = [Error::Malformed, Error::Busy, Error::Cancelled]
                .into_iter()
                .find(|&e| e as u64 == error)
                .ok_or(DecodeError::Value)?;
            zero(w)?;
            return Ok(Reply::Failed { op, error });
        }
        Ok(match op.ok_or(DecodeError::Operation)? {
            Op::Write => {
                zero(&w[1..])?;
                if w[0] > DATA as u64 {
                    return Err(DecodeError::Value);
                }
                Reply::Written(w[0] as u8)
            }
            Op::Read => {
                let data = Chunk::decode(w[0] & 0xffff_ffff, w)?;
                let flags = w[0] >> 32;
                if flags > INTERRUPTED || flags != 0 && !data.is_empty() {
                    return Err(DecodeError::Value);
                }
                Reply::Input {
                    data,
                    end: flags == END,
                    interrupted: flags == INTERRUPTED,
                }
            }
            Op::Mode => {
                zero(&w[1..])?;
                Reply::Mode(Mode::from_bits(w[0])?)
            }
            Op::Size => {
                zero(&w[2..])?;
                let small = |v| u16::try_from(v).map_err(|_| DecodeError::Value);
                Reply::Size(Size {
                    rows: small(w[0])?,
                    columns: small(w[1])?,
                })
            }
            Op::Watch => {
                zero(w)?;
                Reply::Watching
            }
            Op::Reset => {
                zero(w)?;
                Reply::Reset
            }
            Op::Keys => {
                zero(&w[1..])?;
                if w[0] > 1 {
                    return Err(DecodeError::Value);
                }
                Reply::Keys { caps_lock: w[0] == 1 }
            }
            Op::Stream => {
                zero(w)?;
                Reply::Streaming
            }
            Op::Drain => {
                zero(&w[1..])?;
                Reply::Drained {
                    pending: u32::try_from(w[0]).map_err(|_| DecodeError::Value)?,
                }
            }
            Op::Picture => {
                zero(w)?;
                Reply::Pictured
            }
            Op::Holder => {
                zero(w)?;
                Reply::Held
            }
            Op::Pointer => {
                zero(w)?;
                Reply::Pointed
            }
            Op::Device => {
                zero(&w[2..])?;
                if w[0] > u64::from(device::NO) {
                    return Err(DecodeError::Value);
                }
                Reply::Device {
                    state: w[0] as u8,
                    typed: u32::try_from(w[1]).map_err(|_| DecodeError::Value)?,
                }
            }
        })
    }
}

/// The writes that carry all of `bytes`, for a client to send in turn. It
/// sends again whatever a [`Reply::Written`] did not take.
pub fn writes(bytes: &[u8]) -> impl Iterator<Item = Request> + '_ {
    bytes
        .chunks(DATA)
        .map(|chunk| Request::Write(Chunk::take(chunk)))
}
