//! What `usbread` does with a call: one session, for one caller, on one disk.

use alloc::vec;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use nacre_fat::{Device, Error, Fault, File, Volume};

use crate::{flag, op, split_path, Entry, Facts, Status, BUFFER, MAX_PATH, NO_NEXT, PIECE, REQUEST_NS, VERSION};

/// The caller's buffer of [`BUFFER`] bytes. It is the caller's memory, so any
/// copy may find it gone. Dropping it gives it back.
pub trait Buffer {
    /// The first `into.len()` bytes of the buffer.
    fn copy_in(&mut self, into: &mut [u8]) -> Result<(), ()>;
    /// `from` to the start of the buffer.
    fn copy_out(&mut self, from: &[u8]) -> Result<(), ()>;
}

/// A disk that may take several calls for one read, and asks `go` before
/// each: a call it says no to is not begun, and the read is a fault.
pub trait Stepped: Device {
    /// As [`Device::read`].
    fn read_while(&mut self, block: u64, into: &mut [u8], go: &mut dyn FnMut() -> bool) -> Result<(), Fault>;
}

/// The deadline of the request that is being answered, and whether it was the
/// reason something failed.
pub struct Limit<'a> {
    clock: &'a dyn Fn() -> u64,
    at: Cell<u64>,
    /// A call to the disk was not begun, for the deadline had passed.
    gave_up: Cell<bool>,
}

impl<'a> Limit<'a> {
    /// With `clock` in nanoseconds.
    pub fn new(clock: &'a dyn Fn() -> u64) -> Self {
        Limit { clock, at: Cell::new(0), gave_up: Cell::new(false) }
    }

    /// A request begins.
    fn start(&self) {
        self.at.set((self.clock)().saturating_add(REQUEST_NS));
        self.gave_up.set(false);
    }
}

/// The disk as the FAT code sees it: after the deadline no call to it is
/// begun, the read is a fault, and why is remembered.
pub struct Timed<'a, D> {
    disk: &'a RefCell<D>,
    limit: &'a Limit<'a>,
}

impl<D: Stepped> Device for Timed<'_, D> {
    fn block_bytes(&self) -> usize {
        self.disk.borrow().block_bytes()
    }

    fn blocks(&self) -> u64 {
        self.disk.borrow().blocks()
    }

    fn read(&mut self, block: u64, into: &mut [u8]) -> Result<(), Fault> {
        let limit = self.limit;
        self.disk.borrow_mut().read_while(block, into, &mut || {
            let go = (limit.clock)() < limit.at.get();
            if !go {
                limit.gave_up.set(true);
            }
            go
        })
    }

    // A stick is never written, whatever is asked.
    fn write(&mut self, _: u64, _: &[u8]) -> Result<(), Fault> {
        Err(Fault)
    }

    fn flush(&mut self) -> Result<(), Fault> {
        Err(Fault)
    }
}

/// The one session.
struct Session<'a, D: Stepped, B> {
    /// The badge that opened it.
    badge: u64,
    buffer: B,
    volume: Volume<Timed<'a, D>>,
    file: Option<File>,
}

/// One `usbread`.
pub struct Server<'a, D: Stepped, B> {
    disk: &'a RefCell<D>,
    limit: &'a Limit<'a>,
    /// Its session number, new for each start and never 0.
    number: u64,
    /// The USB port its stick is on, 0 where it is not said.
    port: u64,
    session: Option<Session<'a, D, B>>,
    /// Holds what goes to or from the buffer, [`BUFFER`] bytes.
    bytes: Vec<u8>,
}

fn status_of(error: Error, limit: &Limit) -> Status {
    match error {
        Error::Device if limit.gave_up.get() => Status::GaveUp,
        Error::Device => Status::Failed,
        Error::NoVolume => Status::NoVolume,
        Error::Ntfs => Status::Ntfs,
        Error::ExFat => Status::ExFat,
        Error::Fat16 => Status::Fat16,
        Error::Fat12 => Status::Fat12,
        Error::BitLocker => Status::BitLocker,
        Error::Several => Status::Several,
        Error::SystemPartition => Status::BootStick,
        Error::Sector => Status::Sector,
        Error::Name => Status::BadName,
        Error::NotFound => Status::NotFound,
        Error::TooLarge => Status::TooLarge,
        // What is left of them is of a table or a chain, or of a write,
        // which nothing here does.
        _ => Status::Damaged,
    }
}

impl<'a, D: Stepped, B: Buffer> Server<'a, D, B> {
    /// `number` is one no other `usbread` of this boot had: the time it
    /// started at is one.
    pub fn new(disk: &'a RefCell<D>, limit: &'a Limit<'a>, number: u64) -> Self {
        Server { disk, limit, number: number.max(1), port: 0, session: None, bytes: vec![0; BUFFER] }
    }

    /// The USB port the stick is on, which `OPEN` says.
    pub fn set_port(&mut self, port: u64) {
        self.port = port;
    }

    /// Ends the session, if there is one, and gives its buffer back: for a
    /// caller of this that needs its place before the next `OPEN`.
    pub fn end(&mut self) {
        self.session = None;
    }

    /// Whether the volume can be read, for whoever chooses among sticks
    /// (`docs/design-one-kernel.md` 3.6): what an `OPEN` now would say. No
    /// session is made or touched.
    pub fn probe(&self) -> Status {
        self.limit.start();
        let device = Timed { disk: self.disk, limit: self.limit };
        match Volume::open(device).and_then(|mut volume| volume.dirty()) {
            Ok(_) => Status::Ok,
            Err(error) => status_of(error, self.limit),
        }
    }

    /// Answers one call: the status, and the words. `brought` is the buffer
    /// of the capability that came with it, if one did and it could be mapped;
    /// whatever is not kept is dropped.
    pub fn handle(&mut self, badge: u64, label: u32, words: [u64; 4], brought: Option<B>) -> (Status, [u64; 4]) {
        self.limit.start();
        let done = match label {
            op::OPEN => self.open(badge, words, brought),
            op::LIST | op::FILE | op::READ | op::CLOSE => self.in_session(badge, label, words),
            _ => Err(Status::Invalid),
        };
        let port = if label == op::OPEN { self.port } else { 0 };
        match done {
            Ok(words) => (Status::Ok, words),
            Err(status) => (status, [0, 0, 0, port]),
        }
    }

    fn open(&mut self, badge: u64, words: [u64; 4], brought: Option<B>) -> Result<[u64; 4], Status> {
        if words[0] != VERSION {
            return Err(Status::Invalid);
        }
        let mut buffer = brought.ok_or(Status::BadBuffer)?;
        // The one before is gone whatever becomes of this one.
        self.session = None;
        let device = Timed { disk: self.disk, limit: self.limit };
        let mut volume = Volume::open(device).map_err(|error| status_of(error, self.limit))?;
        let dirty = volume.dirty().map_err(|error| status_of(error, self.limit))?;
        let facts = facts(&mut volume).map_err(|error| status_of(error, self.limit))?;
        let facts = facts.encode().ok_or(Status::Damaged)?;
        buffer.copy_out(&facts).map_err(|()| Status::BadBuffer)?;
        self.session = Some(Session { badge, buffer, volume, file: None });
        Ok([self.number, if dirty { 0 } else { flag::CLEAN }, facts.len() as u64, self.port])
    }

    fn in_session(&mut self, badge: u64, label: u32, words: [u64; 4]) -> Result<[u64; 4], Status> {
        let session = self.session.as_mut().ok_or(Status::NoSession)?;
        if words[0] != self.number || session.badge != badge {
            return Err(Status::NoSession);
        }
        let done = match label {
            op::LIST => list(session, &mut self.bytes, words[1], words[2], self.limit),
            op::FILE => file(session, &mut self.bytes, words[1], self.limit),
            op::READ => read(session, &mut self.bytes, words[1], words[2], self.limit),
            _ => {
                self.session = None;
                return Ok([0; 4]);
            }
        };
        // A buffer that was taken back is not tried again.
        if done == Err(Status::BadBuffer) {
            self.session = None;
        }
        done
    }
}

/// What the volume and its partition say of themselves.
fn facts<D: Device>(volume: &mut Volume<D>) -> Result<Facts, Error> {
    let label = volume.label()?.map_or_else(Vec::new, |label| label.to_vec());
    let partition = volume.partition()?;
    let (guid, partition) = match partition {
        // An all-zero GUID tells nothing apart.
        Some(part) => ((part.unique_guid != [0; 16]).then_some(part.unique_guid), part.name),
        None => (None, Default::default()),
    };
    Ok(Facts { serial: volume.serial(), sector: volume.sector_bytes(), sectors: volume.sectors(), guid, label, partition })
}

/// The path of `length` bytes at the start of the buffer, into `bytes`.
fn path<'b, B: Buffer>(buffer: &mut B, bytes: &'b mut [u8], length: u64) -> Result<Vec<&'b str>, Status> {
    if length > MAX_PATH as u64 {
        return Err(Status::BadName);
    }
    let bytes = &mut bytes[..length as usize];
    buffer.copy_in(bytes).map_err(|()| Status::BadBuffer)?;
    split_path(bytes).ok_or(Status::BadName)
}

fn list<D: Stepped, B: Buffer>(
    session: &mut Session<D, B>,
    bytes: &mut [u8],
    length: u64,
    from: u64,
    limit: &Limit,
) -> Result<[u64; 4], Status> {
    let from = u32::try_from(from).map_err(|_| Status::Invalid)?;
    let names = path(&mut session.buffer, bytes, length)?;
    let piece = session.volume.list(&names, from, PIECE).map_err(|error| status_of(error, limit))?;
    let mut out = Vec::new();
    for listed in &piece.entries {
        // `fat` gives no name over `NAME_MAX`.
        let mut entry = Entry::new(listed.name(), listed.size, listed.folder, listed.findable).ok_or(Status::Damaged)?;
        if let Some(long) = listed.long_name() {
            entry = entry.with_long(long).ok_or(Status::Damaged)?;
        }
        entry.encode(&mut out);
    }
    session.buffer.copy_out(&out).map_err(|()| Status::BadBuffer)?;
    Ok([piece.entries.len() as u64, out.len() as u64, piece.next.map_or(NO_NEXT, u64::from), 0])
}

fn file<D: Stepped, B: Buffer>(
    session: &mut Session<D, B>,
    bytes: &mut [u8],
    length: u64,
    limit: &Limit,
) -> Result<[u64; 4], Status> {
    // Whatever becomes of this, the one before is not the open file.
    session.file = None;
    let names = path(&mut session.buffer, bytes, length)?;
    let file = session.volume.open_file(&names).map_err(|error| status_of(error, limit))?;
    let size = file.size();
    session.file = Some(file);
    Ok([u64::from(size), 0, 0, 0])
}

fn read<D: Stepped, B: Buffer>(
    session: &mut Session<D, B>,
    bytes: &mut [u8],
    offset: u64,
    wanted: u64,
    limit: &Limit,
) -> Result<[u64; 4], Status> {
    let file = session.file.as_ref().ok_or(Status::NoFile)?;
    let offset = u32::try_from(offset).map_err(|_| Status::Invalid)?;
    let wanted = wanted.min(BUFFER as u64) as usize;
    let got = session.volume.read_at(file, offset, &mut bytes[..wanted]).map_err(|error| status_of(error, limit))?;
    session.buffer.copy_out(&bytes[..got]).map_err(|()| Status::BadBuffer)?;
    Ok([got as u64, 0, 0, 0])
}
