//! The one report that is open, and the calls on it.

use alloc::vec::Vec;

use crate::save::{choose, save, Disk, Why};
use crate::{
    op, Name, Status, CHUNK, IDLE_NS, MAX_ALL_REPORTS, MAX_REPORT, MAX_REPORTS, MAX_WAITING, SENDER_PREFIX,
    SUPERVISOR_BADGE, TOTAL_NS,
};

struct Open {
    badge: u64,
    name: Name,
    text: Vec<u8>,
    /// When its sender last said anything.
    at: u64,
    /// When its sender first opened a report it has not finished.
    since: u64,
}

/// The report being sent, at most one.
#[derive(Default)]
pub struct Inbox {
    open: Option<Open>,
    /// Each badge whose report has not ended, with when it first opened it.
    since: Vec<(u64, u64)>,
    /// The reports each badge but root's has had counted.
    counts: Vec<(u64, u32)>,
}

/// Whether `badge`'s time is over. Root's never is.
fn late(badge: u64, since: u64, now: u64) -> bool {
    badge != SUPERVISOR_BADGE && now.saturating_sub(since) >= TOTAL_NS
}

fn plain(byte: u8) -> bool {
    matches!(byte, b' '..=b'~' | b'\n' | b'\r' | b'\t')
}

impl Inbox {
    /// Nothing open.
    pub const fn new() -> Self {
        Inbox { open: None, since: Vec::new(), counts: Vec::new() }
    }

    fn first_opened(&self, badge: u64) -> Option<u64> {
        self.since.iter().find(|(of, _)| *of == badge).map(|&(_, at)| at)
    }

    /// Counts one report against `badge`'s [`MAX_REPORTS`] and everyone's
    /// [`MAX_ALL_REPORTS`]: one that was saved, or refused for its own text.
    pub fn count(&mut self, badge: u64) {
        if badge == SUPERVISOR_BADGE {
            return;
        }
        match self.counts.iter_mut().find(|(of, _)| *of == badge) {
            Some((_, count)) => *count += 1,
            None => self.counts.push((badge, 1)),
        }
    }

    fn used_up(&self, badge: u64) -> bool {
        let own = self.counts.iter().find(|(of, _)| *of == badge).map_or(0, |&(_, count)| count);
        let all: u32 = self.counts.iter().map(|&(_, count)| count).sum();
        badge != SUPERVISOR_BADGE && (own >= MAX_REPORTS || all >= MAX_ALL_REPORTS)
    }

    /// Forgets when `badge`'s report began: it has ended.
    fn ended(&mut self, badge: u64) {
        self.since.retain(|(of, _)| *of != badge);
    }

    /// Whether `badge` could open a report now. A sender's own earlier report
    /// is replaced; another's only once it has been idle for [`IDLE_NS`] or
    /// its time is over. Root has no time and no count.
    pub fn free_for(&self, badge: u64, now: u64) -> Status {
        match self.first_opened(badge) {
            Some(since) if late(badge, since, now) => return Status::TooSlow,
            None if badge != SUPERVISOR_BADGE && self.since.len() >= MAX_WAITING => return Status::Busy,
            _ => {}
        }
        if self.used_up(badge) {
            return Status::TooMany;
        }
        let held = self.open.as_ref().is_some_and(|open| {
            open.badge != badge && now.saturating_sub(open.at) < IDLE_NS && !late(open.badge, open.since, now)
        });
        if held {
            Status::Busy
        } else {
            Status::Ok
        }
    }

    /// Begins `badge`'s report.
    pub fn open(&mut self, badge: u64, name: Name, now: u64) -> Status {
        let free = self.free_for(badge, now);
        if free != Status::Ok {
            return free;
        }
        let since = self.first_opened(badge).unwrap_or_else(|| {
            if badge != SUPERVISOR_BADGE {
                self.since.push((badge, now));
            }
            now
        });
        self.open = Some(Open { badge, name, text: Vec::new(), at: now, since });
        Status::Ok
    }

    /// Adds to `badge`'s report. A piece that is refused ends the report: it
    /// is never written with a hole in it.
    pub fn append(&mut self, badge: u64, piece: &[u8], now: u64) -> Status {
        let Some(open) = self.open.as_mut().filter(|open| open.badge == badge) else {
            return Status::NotOpen;
        };
        let status = if late(badge, open.since, now) {
            Status::TooSlow
        } else if piece.len() > MAX_REPORT - open.text.len() {
            Status::TooLong
        } else if !piece.iter().all(|&byte| plain(byte)) {
            Status::BadText
        } else {
            open.text.extend_from_slice(piece);
            open.at = now;
            return Status::Ok;
        };
        self.open = None;
        // Refused for what it sent: that report has ended, and counts.
        if status != Status::TooSlow {
            self.ended(badge);
            self.count(badge);
        }
        status
    }

    /// `badge`'s finished report, which is then no longer open. It is counted
    /// only once it is saved ([`Inbox::count`]).
    pub fn take(&mut self, badge: u64, now: u64) -> Result<(Name, Vec<u8>), Status> {
        let open = self.open.take_if(|open| open.badge == badge).ok_or(Status::NotOpen)?;
        if late(badge, open.since, now) {
            return Err(Status::TooSlow);
        }
        self.ended(badge);
        Ok((open.name, open.text))
    }

    /// Gives up `badge`'s report and forgets its time, whether or not one is
    /// open. Whether one was.
    pub fn drop_of(&mut self, badge: u64) -> bool {
        self.ended(badge);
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
        // No capability to send here has no badge: one that does is a mistake
        // of whoever handed it out.
        if badge == 0 {
            return (Status::Invalid, NONE);
        }
        match label {
            op::OPEN => {
                let text = bytes(&words[1..3]);
                let name = usize::try_from(words[0]).ok().filter(|&n| n <= 16).and_then(|n| Name::new(&text[..n]));
                let Some(name) = name.filter(|name| badge == SUPERVISOR_BADGE || name.as_str().starts_with(SENDER_PREFIX))
                else {
                    return (Status::BadName, NONE);
                };
                let free = self.inbox.free_for(badge, now);
                if free != Status::Ok {
                    return (free, NONE);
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
                let (name, text) = match self.inbox.take(badge, now) {
                    Ok(report) => report,
                    Err(status) => return (status, NONE),
                };
                said(format_args!("writing {}, {} bytes", name.as_str(), text.len()));
                match save(disk, name, &text) {
                    Ok(saved) => {
                        self.inbox.count(badge);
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
