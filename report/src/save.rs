//! Choosing the stick's volume and writing one report to it.

use nacre_fat::{find, Device, Error, Fault, Place, Volume};

use crate::{Name, Status, MAX_REPORT};

/// The file in a volume's root that says reports may be written to it.
pub const MARKER: &str = "NACRE.RPT";
/// The most names tried for one report.
pub const MAX_NAMES: u32 = 1000;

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
/// its root, if it may be written now. Nothing is written.
pub fn choose(disk: &mut impl Disk) -> Result<Place, Why> {
    let mut chosen = None;
    let mut refused = None;
    for place in find(disk)? {
        // A computer boots from it: never a report's place.
        if place.kind.is_efi_system() {
            continue;
        }
        match Volume::open_at(&mut *disk, place).and_then(|mut volume| volume.size(&[MARKER])) {
            Ok(_) if chosen.is_some() => return Err(Status::Several.into()),
            Ok(_) => chosen = Some(place),
            Err(Error::Device) => return Err(Error::Device.into()),
            Err(Error::NotFound) => {}
            Err(error) => refused = Some(Why::from(error)),
        }
    }
    let Some(place) = chosen else {
        return Err(refused.unwrap_or_else(|| Status::NoStick.into()));
    };
    let refused_by_driver = disk.read_only();
    let mut volume = Volume::open_at(&mut *disk, place)?;
    if refused_by_driver || volume.place().read_only {
        return Err(Status::ReadOnly.into());
    }
    if volume.dirty()? {
        return Err(Error::Dirty.into());
    }
    Ok(volume.place())
}

/// Writes `text` as a new file named `name`, or the next free name after it,
/// and reads it back. The name it has, once it is on the medium and the same.
pub fn save(disk: &mut impl Disk, name: Name, text: &[u8]) -> Result<Name, Why> {
    let place = choose(disk)?;
    // The driver then refuses a write outside the partition, whatever a
    // fault here or in the FAT code asked for.
    disk.narrow(place.start, place.blocks).map_err(|_| Why::from(Error::Device))?;
    let saved = write(disk, place, name, text);
    let widened = disk.widen().map_err(|_| Why::from(Error::Device));
    let saved = saved?;
    // The file is on the medium whether or not the session opened again.
    let _ = widened;
    Ok(saved)
}

fn write(disk: &mut impl Disk, place: Place, name: Name, text: &[u8]) -> Result<Name, Why> {
    let mut volume = Volume::open_at(&mut *disk, place)?;
    let mut saved = None;
    for n in 0..MAX_NAMES {
        let Some(next) = name.numbered(n) else { continue };
        // `create` and nothing else: it replaces no file, and writes no
        // volume that is not clean. It returns after its last flush.
        match volume.create(&[next.as_str()], text) {
            Ok(()) => {
                saved = Some(next);
                break;
            }
            Err(Error::Exists) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let saved = saved.ok_or(Why::from(Status::NoName))?;
    // Opened again: what is compared comes from the disk, not from memory.
    let mut volume = Volume::open_at(disk, place)?;
    match volume.read(&[saved.as_str()], MAX_REPORT) {
        Ok(back) if back == text => Ok(saved),
        Ok(_) | Err(Error::TooLarge) => Err(Status::Mismatch.into()),
        Err(error) => Err(error.into()),
    }
}
