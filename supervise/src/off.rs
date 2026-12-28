//! `off` in the shell (`docs/terminal.md`, "Before the power goes"): what the
//! root task answers when the shell has asked it to finish the files and make
//! the disk ready for the power to go, and what the shell makes of it. The
//! answer is the bits of a notification.

/// The root task has answered: set in every answer, as no bits are no answer.
const ANSWERED: u64 = 1;
/// The file service made all it had accepted durable.
const FINISHED: u64 = 2;
const DISK_SHIFT: u32 = 2;
const DISK_MASK: u64 = 3;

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
}

impl Disk {
    /// `nvme`: the drive knows a shutdown; `writes`: its driver can write.
    pub const fn after(asked: Asked, nvme: bool, writes: bool) -> Self {
        match (asked, nvme, writes) {
            (Asked::Done, true, _) => Disk::ShutDown,
            // `block` flushes before it says that there is no more to do.
            (Asked::Unsupported, false, _) => Disk::Flushed,
            (Asked::Unsupported, true, false) => Disk::Unwritten,
            _ => Disk::Unconfirmed,
        }
    }
}

/// The answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    /// All the file service had accepted is durable.
    pub finished: bool,
    /// What became of the disk.
    pub disk: Disk,
}

impl Report {
    /// As the bits of a notification.
    pub const fn bits(self) -> u64 {
        ANSWERED | if self.finished { FINISHED } else { 0 } | (self.disk as u64) << DISK_SHIFT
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
            _ => Disk::Unconfirmed,
        };
        Some(Self { finished: bits & FINISHED != 0, disk })
    }

    /// Whether the power may go: only if every part was confirmed.
    pub const fn safe(self) -> bool {
        self.finished && !matches!(self.disk, Disk::Unconfirmed)
    }

    /// What is said of the files, and of the disk.
    pub const fn lines(self) -> [&'static str; 2] {
        [
            if self.finished { "the files are finished" } else { "the file system did NOT confirm that it finished" },
            match self.disk {
                Disk::Unconfirmed => "the disk did NOT confirm that it is ready",
                Disk::Flushed => "the disk is flushed",
                Disk::ShutDown => "the drive is flushed and shut down",
                Disk::Unwritten => "nothing was written to the drive; it is not told",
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
/// driver ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Fault {
    /// As the shell asks: it is restarted, and `off` waits for that.
    Restart = 1,
    /// As the file service is to finish.
    Files = 2,
    /// Once the files are finished, before it is asked to shut down.
    Shutdown = 3,
}

impl Fault {
    /// The one that `options` name.
    pub fn parse(options: &[u8]) -> Option<Self> {
        options.split(u8::is_ascii_whitespace).find_map(|word| match word {
            b"off-ends=restart" => Some(Fault::Restart),
            b"off-ends=files" => Some(Fault::Files),
            b"off-ends=shutdown" => Some(Fault::Shutdown),
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DISKS: [Disk; 4] = [Disk::Unconfirmed, Disk::Flushed, Disk::ShutDown, Disk::Unwritten];

    #[test]
    fn an_answer_comes_back_as_it_was_given() {
        for finished in [false, true] {
            for disk in DISKS {
                let report = Report { finished, disk };
                assert_eq!(Report::of(report.bits()), Some(report));
            }
        }
        assert_eq!(Report::of(0), None);
        assert_eq!(Report::of(FINISHED | 2 << DISK_SHIFT), None);
    }

    #[test]
    fn safe_only_when_both_parts_were_confirmed() {
        for disk in DISKS {
            assert!(!Report { finished: false, disk }.safe());
            assert_eq!(Report { finished: true, disk }.safe(), disk != Disk::Unconfirmed);
        }
    }

    #[test]
    fn what_the_drivers_answers_come_to() {
        for (nvme, writes) in [(false, false), (false, true), (true, false), (true, true)] {
            assert_eq!(Disk::after(Asked::Failed, nvme, writes), Disk::Unconfirmed);
        }
        assert_eq!(Disk::after(Asked::Done, true, true), Disk::ShutDown);
        assert_eq!(Disk::after(Asked::Unsupported, false, true), Disk::Flushed);
        assert_eq!(Disk::after(Asked::Unsupported, true, false), Disk::Unwritten);
        // A driver that writes and does not shut its drive down is not believed;
        // nor is virtio-blk's if it says that it did what it cannot.
        assert_eq!(Disk::after(Asked::Unsupported, true, true), Disk::Unconfirmed);
        assert_eq!(Disk::after(Asked::Done, false, true), Disk::Unconfirmed);
    }

    #[test]
    fn root_is_asked_once_and_files_stay_off() {
        let report = Report { finished: false, disk: Disk::Unconfirmed };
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
        for none in [&b""[..], b"off", b"off-ends=", b"xoff-ends=files", b"off-ends=filesx"] {
            assert_eq!(Fault::parse(none), None);
        }
    }
}
