//! `off` in the shell (`docs/terminal.md`, "Before the power goes"): what the
//! root task answers when the shell has asked it to finish the files and make
//! the disk ready for the power to go, and what the shell makes of it. The
//! answer is the bits of a notification.

/// The root task has answered: set in every answer, as no bits are no answer.
const ANSWERED: u64 = 1;
/// The file service made all it still held durable, and nothing was lost before.
const FINISHED: u64 = 2;
/// Something it had accepted may be lost.
const LOST: u64 = 1 << 5;
const DISK_SHIFT: u32 = 2;
const DISK_MASK: u64 = 7;

/// What became of the files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Files {
    /// Nothing confirmed it.
    Unconfirmed,
    /// All that the file service accepted since the start is durable.
    Finished,
    /// What it holds may be durable, but it was opened again since the start: after a
    /// failure, or because it or the disk's driver was started again. Something it had
    /// accepted may have been dropped then.
    Lost,
}

/// What the disk's driver answered when it was asked to shut down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asked {
    /// It did it.
    Done,
    /// It has nothing to shut down.
    Unsupported,
    /// Anything else: an error, no answer in time, or no driver to ask.
    Failed,
}

/// What became of the disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disk {
    /// Nothing confirmed it.
    Unconfirmed,
    /// A disk that knows no shutdown: it was flushed.
    Flushed,
    /// A drive that was flushed, and said that it is shut down.
    ShutDown,
    /// A drive whose driver has no way to write: it is left as it was found, and is not told.
    Unwritten,
    /// A disk that offers no flush and reports no cache: there was nothing to ask it for.
    NoFlush,
}

impl Disk {
    /// `nvme`: the drive knows a shutdown; `writes`: its driver can write; `flushes`:
    /// what the driver said of the disk ([`flushes`]); `first`: it is the driver that
    /// was started first. A driver knows of a write or a flush that failed, and then
    /// does not confirm; one that was started later knows nothing of those before it.
    pub const fn after(asked: Asked, nvme: bool, writes: bool, flushes: Option<bool>, first: bool) -> Self {
        match (asked, nvme, writes) {
            (Asked::Unsupported, true, false) => Disk::Unwritten,
            _ if !first => Disk::Unconfirmed,
            (Asked::Done, true, _) => Disk::ShutDown,
            // `block` flushes before it says that there is no more to do.
            (Asked::Unsupported, false, _) => match flushes {
                Some(true) => Disk::Flushed,
                Some(false) => Disk::NoFlush,
                None => Disk::Unconfirmed,
            },
            _ => Disk::Unconfirmed,
        }
    }
}

/// Whether the disk has a flush, from what its driver says of it. `None` is not
/// known: the driver did not say, or the disk has a cache and no way to flush it.
pub const fn flushes(said: Option<(bool, bool)>) -> Option<bool> {
    match said {
        Some((true, _)) => Some(true),
        Some((false, false)) => Some(false),
        Some((false, true)) | None => None,
    }
}

/// The answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    /// What became of the files.
    pub files: Files,
    /// What became of the disk.
    pub disk: Disk,
}

impl Report {
    /// As the bits of a notification.
    pub const fn bits(self) -> u64 {
        let files = match self.files {
            Files::Unconfirmed => 0,
            Files::Finished => FINISHED,
            Files::Lost => LOST,
        };
        ANSWERED | files | (self.disk as u64) << DISK_SHIFT
    }

    /// From them; `None` if they are no answer.
    pub const fn of(bits: u64) -> Option<Self> {
        if bits & ANSWERED == 0 {
            return None;
        }
        let disk = match bits >> DISK_SHIFT & DISK_MASK {
            1 => Disk::Flushed,
            2 => Disk::ShutDown,
            3 => Disk::Unwritten,
            4 => Disk::NoFlush,
            _ => Disk::Unconfirmed,
        };
        let files = match bits & (FINISHED | LOST) {
            FINISHED => Files::Finished,
            LOST => Files::Lost,
            _ => Files::Unconfirmed,
        };
        Some(Self { files, disk })
    }

    /// Whether the power may go: only if every part was confirmed.
    pub const fn safe(self) -> bool {
        matches!(self.files, Files::Finished) && !matches!(self.disk, Disk::Unconfirmed)
    }

    /// Whether a write or a flush of the disk may have failed: what a command said it
    /// had done after that is in doubt.
    pub const fn in_doubt(self) -> bool {
        matches!(self.files, Files::Lost) || matches!(self.disk, Disk::Unconfirmed)
    }

    /// What is said of the files, and of the disk.
    pub const fn lines(self) -> [&'static str; 2] {
        [
            match self.files {
                Files::Unconfirmed => "the file system did NOT confirm that it finished",
                Files::Finished => "the files are finished",
                Files::Lost => "a change may be LOST: the files or the disk failed or restarted since the start",
            },
            match self.disk {
                Disk::Unconfirmed => "the disk did NOT confirm that it is ready",
                Disk::Flushed => "the disk is flushed",
                Disk::ShutDown => "the drive is flushed and shut down",
                Disk::Unwritten => "nothing was written to the drive; it is not told",
                Disk::NoFlush => "the disk has no flush, and reports no cache that needs one",
            },
        ]
    }
}

/// Where the shell is with it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    /// Files are as they always were.
    #[default]
    On,
    /// The root task was asked, and has not answered.
    Asked,
    /// It has.
    Answered(Report),
}

/// What `off` is to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Ask the root task, then wait for its answer.
    Ask,
    /// It was asked before: only wait.
    Wait,
    /// Say again what was answered.
    Again(Report),
}

impl State {
    /// `off` was typed. The root task is asked once in a boot.
    pub const fn step(self) -> Step {
        match self {
            State::On => Step::Ask,
            State::Asked => Step::Wait,
            State::Answered(report) => Step::Again(report),
        }
    }

    /// Whether commands on files are refused: from the moment it was asked, and
    /// whatever the answer.
    pub const fn files_off(self) -> bool {
        !matches!(self, State::On)
    }
}

/// A test's word in the boot options, in the test build alone: where the disk's
/// driver, or the file service, ends, or what else goes wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Fault {
    /// As the shell asks: it is restarted, and `off` waits for that.
    Restart = 1,
    /// As the file service is to finish.
    Files = 2,
    /// Once the files are finished, before it is asked to shut down.
    Shutdown = 3,
    /// The file service, once it has let the first question wait: in the middle
    /// of its checkpoint, on a disk that is slow to flush.
    Service = 4,
    /// The driver, at the same place: under the file service's checkpoint.
    Sync = 5,
    /// Nothing ends: the root task cannot give its answer.
    Answer = 6,
    /// The driver, as the file service is asked to take a partition into the
    /// volume (`docs/design-strands.md` 7.1).
    JoinDriver = 7,
    /// The file service, asked that, before it has written anything.
    JoinBefore = 8,
    /// The file service, once the partition is a part, before it says so.
    JoinAfter = 9,
    /// The driver, in the middle of it: as the partition's label is to be
    /// written. The partition gets a number of the test's, [`JOIN_MARK`], that
    /// the driver finds in the label.
    JoinWriting = 10,
}

/// How that number begins.
pub const JOIN_MARK: [u8; 8] = *b"END.JOIN";

impl Fault {
    /// The one that `options` name.
    pub fn parse(options: &[u8]) -> Option<Self> {
        options.split(u8::is_ascii_whitespace).find_map(|word| match word {
            b"off-ends=restart" => Some(Fault::Restart),
            b"off-ends=files" => Some(Fault::Files),
            b"off-ends=shutdown" => Some(Fault::Shutdown),
            b"off-ends=service" => Some(Fault::Service),
            b"off-ends=sync" => Some(Fault::Sync),
            b"off-ends=answer" => Some(Fault::Answer),
            b"join-ends=driver" => Some(Fault::JoinDriver),
            b"join-ends=before" => Some(Fault::JoinBefore),
            b"join-ends=after" => Some(Fault::JoinAfter),
            b"join-ends=writing" => Some(Fault::JoinWriting),
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILES: [Files; 3] = [Files::Unconfirmed, Files::Finished, Files::Lost];
    const DISKS: [Disk; 5] = [Disk::Unconfirmed, Disk::Flushed, Disk::ShutDown, Disk::Unwritten, Disk::NoFlush];

    #[test]
    fn an_answer_comes_back_as_it_was_given() {
        for files in FILES {
            for disk in DISKS {
                let report = Report { files, disk };
                assert_eq!(Report::of(report.bits()), Some(report));
            }
        }
        assert_eq!(Report::of(0), None);
        assert_eq!(Report::of(FINISHED | 2 << DISK_SHIFT), None);
    }

    #[test]
    fn safe_only_when_both_parts_were_confirmed() {
        for disk in DISKS {
            assert!(!Report { files: Files::Unconfirmed, disk }.safe());
            assert!(!Report { files: Files::Lost, disk }.safe());
            assert_eq!(Report { files: Files::Finished, disk }.safe(), disk != Disk::Unconfirmed);
        }
    }

    #[test]
    fn in_doubt_if_a_flush_may_have_failed() {
        for files in FILES {
            for disk in DISKS {
                let report = Report { files, disk };
                assert_eq!(report.in_doubt(), files == Files::Lost || disk == Disk::Unconfirmed);
                assert!(!(report.safe() && report.in_doubt()));
            }
        }
    }

    #[test]
    fn what_the_drivers_answers_come_to() {
        for (nvme, writes) in [(false, false), (false, true), (true, false), (true, true)] {
            for flushes in [None, Some(false), Some(true)] {
                assert_eq!(Disk::after(Asked::Failed, nvme, writes, flushes, true), Disk::Unconfirmed);
            }
        }
        assert_eq!(Disk::after(Asked::Done, true, true, Some(true), true), Disk::ShutDown);
        assert_eq!(Disk::after(Asked::Unsupported, false, true, Some(true), true), Disk::Flushed);
        // No flush was made: it is not said that one was.
        assert_eq!(Disk::after(Asked::Unsupported, false, true, Some(false), true), Disk::NoFlush);
        assert_eq!(Disk::after(Asked::Unsupported, false, true, None, true), Disk::Unconfirmed);
        assert_eq!(Disk::after(Asked::Unsupported, true, false, Some(true), true), Disk::Unwritten);
        // A driver that writes and does not shut its drive down is not believed;
        // nor is virtio-blk's if it says that it did what it cannot.
        assert_eq!(Disk::after(Asked::Unsupported, true, true, Some(true), true), Disk::Unconfirmed);
        assert_eq!(Disk::after(Asked::Done, false, true, Some(true), true), Disk::Unconfirmed);
    }

    #[test]
    fn a_later_driver_does_not_speak_for_the_one_before() {
        for (asked, nvme) in [(Asked::Done, true), (Asked::Unsupported, false)] {
            assert_ne!(Disk::after(asked, nvme, true, Some(true), true), Disk::Unconfirmed);
            assert_eq!(Disk::after(asked, nvme, true, Some(true), false), Disk::Unconfirmed);
        }
        // Nothing was ever written by a build that cannot.
        assert_eq!(Disk::after(Asked::Unsupported, true, false, Some(true), false), Disk::Unwritten);
    }

    #[test]
    fn a_cache_that_cannot_be_flushed_is_not_no_cache() {
        assert_eq!(flushes(Some((true, true))), Some(true));
        assert_eq!(flushes(Some((true, false))), Some(true));
        assert_eq!(flushes(Some((false, false))), Some(false));
        assert_eq!(flushes(Some((false, true))), None);
        assert_eq!(flushes(None), None);
    }

    #[test]
    fn root_is_asked_once_and_files_stay_off() {
        let report = Report { files: Files::Unconfirmed, disk: Disk::Unconfirmed };
        assert_eq!((State::On.step(), State::On.files_off()), (Step::Ask, false));
        assert_eq!((State::Asked.step(), State::Asked.files_off()), (Step::Wait, true));
        let answered = State::Answered(report);
        assert_eq!((answered.step(), answered.files_off()), (Step::Again(report), true));
    }

    #[test]
    fn the_test_words() {
        assert_eq!(Fault::parse(b"usb-keyboard=2\r\noff-ends=files\n"), Some(Fault::Files));
        assert_eq!(Fault::parse(b"off-ends=restart"), Some(Fault::Restart));
        assert_eq!(Fault::parse(b"off-ends=shutdown"), Some(Fault::Shutdown));
        assert_eq!(Fault::parse(b"off-ends=service"), Some(Fault::Service));
        assert_eq!(Fault::parse(b"off-ends=sync"), Some(Fault::Sync));
        assert_eq!(Fault::parse(b"off-ends=answer"), Some(Fault::Answer));
        for none in [&b""[..], b"off", b"off-ends=", b"xoff-ends=files", b"off-ends=filesx"] {
            assert_eq!(Fault::parse(none), None);
        }
    }
}
