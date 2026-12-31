//! Choosing the stick's volume and writing one report to it.

use nacre_fat::{find_capped, Device, Error, Fault, Place, Volume};

use crate::{Name, Status, MAX_REPORT};

pub use nacre_stick::MARKER;

/// The most names tried for one report.
pub const MAX_NAMES: u32 = 1000;
/// The most names tried that only `create` finds taken (another file's long
/// name): each costs a pass over the directory, which a stick made for it
/// could ask a thousand of.
pub const MAX_CLASHES: u32 = 8;
/// The most entry slots of a GPT this program takes: the usual table has 128.
pub const MAX_PARTITIONS: usize = 128;

/// A disk as `usbfat` holds it: a device whose writes the driver can be asked
/// to keep inside one partition.
pub trait Disk: Device {
    /// From now on only these blocks, until [`Disk::widen`]. The driver
    /// refuses the rest.
    fn narrow(&mut self, start: u64, blocks: u64) -> Result<(), Fault>;
    /// The whole disk again.
    fn widen(&mut self) -> Result<(), Fault>;
    /// Whether the driver takes no writes at all, as for a stick whose
    /// switch is set.
    fn read_only(&self) -> bool;
    /// Whether the last flush failed because the disk has none to give: the
    /// driver said so, not that one failed.
    fn cannot_flush(&self) -> bool;
    /// Asks the driver again what the disk is. An error if it did not answer
    /// or the disk is no longer the one the session began on.
    fn refresh(&mut self) -> Result<(), Fault>;
}

/// Why a report is not on the stick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Why {
    /// What the sender is told.
    pub status: Status,
    /// What the FAT library said, for the log.
    pub volume: Option<Error>,
}

impl From<Status> for Why {
    fn from(status: Status) -> Self {
        Why { status, volume: None }
    }
}

impl From<Error> for Why {
    fn from(error: Error) -> Self {
        let status = match error {
            Error::Device => Status::Failed,
            Error::ReadOnly => Status::ReadOnly,
            Error::Dirty | Error::Chain | Error::CrossLinked | Error::FatsDiffer => Status::NeedsCheck,
            Error::Full | Error::Searched => Status::Full,
            Error::TooLarge => Status::TooLong,
            Error::Name => Status::BadName,
            _ => Status::NoStick,
        };
        Why { status, volume: Some(error) }
    }
}

/// The one volume that is not an EFI system partition and has [`MARKER`] in
/// its root, if it may be written now. Nothing is written, but the disk is
/// asked to flush: one that cannot is refused here, before a write would leave
/// it marked as dirty.
pub fn choose(disk: &mut impl Disk) -> Result<Place, Why> {
    disk.refresh().map_err(|_| Why::from(Error::Device))?;
    let mut chosen = None;
    let mut refused = None;
    let mut boot = false;
    for place in find_capped(disk, MAX_PARTITIONS)? {
        let marker = Volume::open_at(&mut *disk, place).and_then(|mut volume| volume.size(&[MARKER]));
        // A computer boots from it: never a report's place.
        if place.kind.is_efi_system() {
            boot |= marker.is_ok();
            continue;
        }
        match marker {
            Ok(_) if chosen.is_some() => return Err(Status::Several.into()),
            Ok(_) => chosen = Some(place),
            Err(Error::Device) => return Err(Error::Device.into()),
            Err(Error::NotFound) => {}
            Err(error) => refused = Some(Why::from(error)),
        }
    }
    let Some(place) = chosen else {
        let none = if boot { Status::BootStick } else { Status::NoStick };
        return Err(refused.unwrap_or_else(|| none.into()));
    };
    let refused_by_driver = disk.read_only();
    let mut volume = Volume::open_at(&mut *disk, place)?;
    if refused_by_driver || volume.place().read_only {
        return Err(Status::ReadOnly.into());
    }
    if volume.dirty()? {
        return Err(Error::Dirty.into());
    }
    let place = volume.place();
    if disk.flush().is_err() {
        let why = if disk.cannot_flush() { Status::NoFlush } else { Status::Failed };
        return Err(why.into());
    }
    Ok(place)
}

/// Writes `text` as a new file named `name`, or the next free name after it,
/// and reads it back. The name it has, once it is on the medium and the same.
pub fn save(disk: &mut impl Disk, name: Name, text: &[u8]) -> Result<Name, Why> {
    let place = choose(disk)?;
    inside(disk, place, |disk| write(disk, place, name, text))
}

/// Does `write` with the session narrowed to `place`, and says of a failure
/// after a write was asked for that the stick may have changed.
pub(crate) fn inside<D: Disk, T>(
    disk: &mut D,
    place: Place,
    write: impl FnOnce(&mut Watched<'_, D>) -> Result<T, Why>,
) -> Result<T, Why> {
    // The driver then refuses a write outside the partition, whatever a
    // fault here or in the FAT code asked for.
    if disk.narrow(place.start, place.blocks).is_err() {
        // The answer may be what was lost, and the session narrow.
        let _ = disk.widen();
        return Err(Error::Device.into());
    }
    let mut watched = Watched { disk: &mut *disk, wrote: false };
    let saved = write(&mut watched);
    let wrote = watched.wrote;
    // The file is on the medium whether or not the session opens again.
    let _ = disk.widen();
    saved.map_err(|why| match why.status {
        Status::Mismatch => why,
        _ if wrote => Why { status: Status::Broken, ..why },
        _ => why,
    })
}

/// A disk that notes whether a write to it was asked for: one whose answer is
/// lost, or that failed, may have changed the stick.
pub(crate) struct Watched<'a, D> {
    disk: &'a mut D,
    wrote: bool,
}

impl<D: Device> Device for Watched<'_, D> {
    fn block_bytes(&self) -> usize {
        self.disk.block_bytes()
    }

    fn blocks(&self) -> u64 {
        self.disk.blocks()
    }

    fn read(&mut self, block: u64, into: &mut [u8]) -> Result<(), Fault> {
        self.disk.read(block, into)
    }

    fn write(&mut self, block: u64, from: &[u8]) -> Result<(), Fault> {
        self.wrote = true;
        self.disk.write(block, from)
    }

    fn flush(&mut self) -> Result<(), Fault> {
        self.disk.flush()
    }
}

fn write(disk: &mut impl Device, place: Place, name: Name, text: &[u8]) -> Result<Name, Why> {
    let mut volume = Volume::open_at(&mut *disk, place)?;
    // One look at the directory, not one for each name that is taken.
    let taken = volume.root_names()?;
    let mut saved = None;
    let mut clashes = 0;
    for n in 0..MAX_NAMES {
        let Some(next) = name.numbered(n) else { continue };
        if taken.binary_search(&next.short()).is_ok() {
            continue;
        }
        // `create` and nothing else: it replaces no file, and writes no
        // volume that is not clean. It returns after its last flush.
        match volume.create(&[next.as_str()], text) {
            Ok(()) => {
                saved = Some(next);
                break;
            }
            // Another file has it as its long name.
            Err(Error::Exists) => {
                clashes += 1;
                if clashes == MAX_CLASHES {
                    break;
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    let saved = saved.ok_or(Why::from(Status::NoName))?;
    // Opened again: what is compared comes from the disk, not from memory.
    // From here the file is written: whatever is wrong is said of it.
    let back = Volume::open_at(disk, place).and_then(|mut volume| volume.read(&[saved.as_str()], MAX_REPORT));
    match back {
        Ok(back) if back == text => Ok(saved),
        Ok(_) => Err(Status::Mismatch.into()),
        Err(error @ Error::Device) => Err(error.into()),
        Err(error) => Err(Why { status: Status::Mismatch, volume: Some(error) }),
    }
}
