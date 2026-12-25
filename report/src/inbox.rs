//! The one report that is open, and the calls on it.

use alloc::vec::Vec;

use crate::save::{choose, save, Disk, Why};
use crate::{op, Name, Status, CHUNK, IDLE_NS, MAX_REPORT, SUPERVISOR_BADGE};

struct Open {
    badge: u64,
    name: Name,
    text: Vec<u8>,
    /// When its sender last said anything.
    at: u64,
}

/// The report being sent, at most one.
#[derive(Default)]
pub struct Inbox {
    open: Option<Open>,
}

fn plain(byte: u8) -> bool {
    matches!(byte, b' '..=b'~' | b'\n' | b'\r' | b'\t')
}

impl Inbox {
    /// Nothing open.
    pub const fn new() -> Self {
        Inbox { open: None }
    }

    /// Whether `badge` could open a report now. A sender's own earlier report
    /// is replaced; another's only once it has been idle for [`IDLE_NS`].
    pub fn free_for(&self, badge: u64, now: u64) -> bool {
        self.open.as_ref().is_none_or(|open| open.badge == badge || now.saturating_sub(open.at) >= IDLE_NS)
    }

    /// Begins `badge`'s report.
    pub fn open(&mut self, badge: u64, name: Name, now: u64) -> Status {
        if !self.free_for(badge, now) {
            return Status::Busy;
        }
        self.open = Some(Open { badge, name, text: Vec::new(), at: now });
        Status::Ok
    }

    /// Adds to `badge`'s report. A piece that is refused ends the report: it
    /// is never written with a hole in it.
    pub fn append(&mut self, badge: u64, piece: &[u8], now: u64) -> Status {
        let Some(open) = self.open.as_mut().filter(|open| open.badge == badge) else {
            return Status::NotOpen;
        };
        let status = if piece.len() > MAX_REPORT - open.text.len() {
            Status::TooLong
        } else if !piece.iter().all(|&byte| plain(byte)) {
            Status::BadText
        } else {
            open.text.extend_from_slice(piece);
            open.at = now;
            return Status::Ok;
        };
        self.open = None;
        status
    }

    /// `badge`'s finished report, which is then no longer open.
    pub fn take(&mut self, badge: u64) -> Option<(Name, Vec<u8>)> {
        let open = self.open.take_if(|open| open.badge == badge)?;
        Some((open.name, open.text))
    }

    /// Gives up `badge`'s report, if it has one open.
    pub fn drop_of(&mut self, badge: u64) -> bool {
        self.open.take_if(|open| open.badge == badge).is_some()
    }
}

/// The calls of the interface, on a disk.
#[derive(Default)]
pub struct Server {
    inbox: Inbox,
}

/// The bytes of `words`, little end first.
fn bytes(words: &[u64]) -> [u8; CHUNK] {
    let mut out = [0; CHUNK];
    for (chunk, word) in out.chunks_mut(8).zip(words) {
        chunk.copy_from_slice(&word.to_le_bytes());
    }
    out
}

impl Server {
    /// With nothing open.
    pub const fn new() -> Self {
        Server { inbox: Inbox::new() }
    }

    /// One call of `badge`: the answer's status and words. `said` is given
    /// what a log should say: names, counts and fixed text only.
    pub fn handle(
        &mut self,
        disk: &mut impl Disk,
        badge: u64,
        label: u32,
        words: [u64; 4],
        now: u64,
        said: &mut dyn FnMut(core::fmt::Arguments),
    ) -> (Status, [u64; 4]) {
        const NONE: [u64; 4] = [0; 4];
        match label {
            op::OPEN => {
                let text = bytes(&words[1..3]);
                let name = usize::try_from(words[0]).ok().filter(|&n| n <= 16).and_then(|n| Name::new(&text[..n]));
                let Some(name) = name else {
                    return (Status::BadName, NONE);
                };
                if !self.inbox.free_for(badge, now) {
                    return (Status::Busy, NONE);
                }
                // A stick that cannot take it is said now, not after the work.
                if let Err(why) = choose(disk) {
                    say_why(name, why, said);
                    return (why.status, NONE);
                }
                (self.inbox.open(badge, name, now), NONE)
            }
            op::APPEND => {
                let text = bytes(&words[1..4]);
                let Some(piece) = usize::try_from(words[0]).ok().filter(|&n| n != 0).and_then(|n| text.get(..n)) else {
                    return (Status::Invalid, NONE);
                };
                let status = self.inbox.append(badge, piece, now);
                if matches!(status, Status::TooLong | Status::BadText) {
                    said(format_args!("a report was refused: {}", status.say()));
                }
                (status, NONE)
            }
            op::FINISH => {
                let Some((name, text)) = self.inbox.take(badge) else {
                    return (Status::NotOpen, NONE);
                };
                said(format_args!("writing {}, {} bytes", name.as_str(), text.len()));
                match save(disk, name, &text) {
                    Ok(saved) => {
                        said(format_args!("saved {}, {} bytes, read back and the same", saved.as_str(), text.len()));
                        let mut out = [0; 16];
                        out[..saved.as_str().len()].copy_from_slice(saved.as_str().as_bytes());
                        let mut words = [saved.as_str().len() as u64, 0, 0, text.len() as u64];
                        for (word, chunk) in words[1..3].iter_mut().zip(out.chunks(8)) {
                            *word = chunk.iter().rev().fold(0, |word, &byte| word << 8 | u64::from(byte));
                        }
                        (Status::Ok, words)
                    }
                    Err(why) => {
                        say_why(name, why, said);
                        (why.status, NONE)
                    }
                }
            }
            op::DROP if badge == SUPERVISOR_BADGE => {
                if self.inbox.drop_of(words[0]) {
                    said(format_args!("a report whose sender ended was given up: no file"));
                }
                (Status::Ok, NONE)
            }
            _ => (Status::Invalid, NONE),
        }
    }
}

fn say_why(name: Name, why: Why, said: &mut dyn FnMut(core::fmt::Arguments)) {
    match why.volume {
        Some(volume) => said(format_args!("{} not saved: {} ({volume})", name.as_str(), why.status.say())),
        None => said(format_args!("{} not saved: {}", name.as_str(), why.status.say())),
    }
}
