//! What `usbread` does with a call: the shell's one session and the programs'
//! grants of folders, on one disk. A badge says which a caller is.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use nacre_fat::{Device, Error, Fault, File, Volume};

use crate::{
    flag, op, split_path, Entry, Facts, Status, BUFFER, GRANTS, MAX_DEPTH, MAX_PATH, NO_NEXT, PAUSE_NS, PIECE, PROGRAM_NS,
    PROGRAM_READS, REQUEST_NS, ROOTS, SHELL_TURN_NS, VERSION, ATTACH_OLDEST,
};

/// The badge of the shell's capability.
const SHELL: u64 = 0;

/// The buffers a [`Server`] holds at once, and one for the one that comes:
/// the places [`Server::takes`] answers are below this.
pub const BUFFERS: usize = GRANTS + 1;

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
    /// A call to the disk was not begun, for the deadline had passed or the
    /// request had made all it may.
    gave_up: Cell<bool>,
    /// The calls the request may still begin.
    reads: Cell<u32>,
}

impl<'a> Limit<'a> {
    /// With `clock` in nanoseconds.
    pub fn new(clock: &'a dyn Fn() -> u64) -> Self {
        Limit { clock, at: Cell::new(0), gave_up: Cell::new(false), reads: Cell::new(u32::MAX) }
    }

    /// A request begins: the shell's, or with `program` a program's, which may
    /// do less.
    fn start(&self, program: bool) {
        let (long, reads) = if program { (PROGRAM_NS, PROGRAM_READS) } else { (REQUEST_NS, u32::MAX) };
        self.at.set((self.clock)().saturating_add(long));
        self.reads.set(reads);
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
            let go = (limit.clock)() < limit.at.get() && limit.reads.get() > 0;
            if go {
                limit.reads.set(limit.reads.get() - 1);
            } else {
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

/// The shell's session.
struct Session<'a, D: Stepped, B> {
    buffer: B,
    volume: Volume<Timed<'a, D>>,
    file: Option<File>,
}

/// What one program was handed.
struct Grant<B> {
    /// The badge of its capability.
    badge: u64,
    /// The place of its buffer, which no other grant has.
    place: usize,
    /// Until then its requests that would read are answered `Later`.
    paused: u64,
    /// The folders, each as its path from the root.
    roots: Vec<String>,
    /// Its buffer, once it has brought one.
    buffer: Option<B>,
    /// The path from the root of the file it has open.
    open: Option<String>,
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
    grants: Vec<Grant<B>>,
    /// The last grant's number.
    granted: u64,
    /// The volume as the programs' requests read it.
    volume: Option<Volume<Timed<'a, D>>>,
    /// One open file of one grant, so that one chain at most is held for all
    /// of them: another's read finds its own again.
    file: Option<(u64, File)>,
    /// Until then no program's request that would read is begun: the shell's
    /// turn, or the moment after another's.
    turn: u64,
    /// Holds what goes to or from the buffer, [`BUFFER`] bytes.
    bytes: Vec<u8>,
    /// The file that marks a volume for saves, in a kernel that saves.
    marker: Option<&'static str>,
    /// `SAVE` is refused until this time.
    closed: u64,
    /// `SAVE` was answered `Ok`: this `usbread` makes way.
    leaving: bool,
    /// The stick holds a Pearl partition beside another volume: nothing is opened.
    mixed: bool,
}

fn status_of(error: Error, limit: &Limit) -> Status {
    match error {
        Error::Device if limit.gave_up.get() => Status::GaveUp,
        error => volume_status(error),
    }
}

/// What a reader says of an error of the volume.
pub fn volume_status(error: Error) -> Status {
    match error {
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
        let number = number.max(1);
        let bytes = vec![0; BUFFER];
        Server { disk, limit, number, port: 0, session: None, grants: Vec::new(), granted: 0, volume: None, file: None, turn: 0, bytes, marker: None, closed: 0, leaving: false, mixed: false }
    }

    /// Sorts the stick by its partition table: `Ok(Class::Pearl)` is for the root task to
    /// serve (this server then opens nothing), a mix is refused here for good, and anything
    /// else is the FAT reader's (`Class::Other`). The table is the only thing read, and the
    /// boot sectors of partitions that are neither Pearl nor an EFI system partition.
    pub fn classify(&mut self) -> Result<nacre_fat::Class, Status> {
        self.limit.start(false);
        let class = nacre_fat::classify(&mut Timed { disk: self.disk, limit: self.limit }, usize::MAX)
            .map_err(|error| status_of(error, self.limit))?;
        self.mixed = class == nacre_fat::Class::Mixed;
        Ok(class)
    }

    /// The USB port the stick is on, which `OPEN` says.
    pub fn set_port(&mut self, port: u64) {
        self.port = port;
    }

    /// Lets the shell ask for a save, to a volume with a file `marker` in its
    /// root. Without this `SAVE` is no message of this interface.
    pub fn set_saves(&mut self, marker: &'static str) {
        self.marker = Some(marker);
    }

    /// Lets none be asked for before `until`, in nanoseconds: whoever starts
    /// the drivers knows how often the port may still list the stick.
    pub fn no_saves_before(&mut self, until: u64) {
        self.closed = until;
    }

    /// Whether `usbput` is to take this one's place: it answers nothing more.
    pub fn leaving(&self) -> bool {
        self.leaving
    }

    /// Where a buffer that comes with this call is to be mapped, below
    /// [`BUFFERS`], after what was there is given up; `None` if the call takes
    /// none. Only the shell's `OPEN` ends the shell's session.
    pub fn takes(&mut self, badge: u64, label: u32) -> Option<usize> {
        match (badge, label) {
            (SHELL, op::OPEN) => {
                self.session = None;
                Some(0)
            }
            (SHELL, _) => None,
            (_, op::ATTACH) => {
                let i = self.grants.iter().position(|g| g.badge == badge)?;
                self.grants[i].buffer = None;
                // A grant that is taken away gives its buffer up with it.
                Some(self.grants[i].place)
            }
            _ => None,
        }
    }

    /// Whether the volume can be read, for whoever chooses among sticks
    /// (`docs/design-one-kernel.md` 3.6): what an `OPEN` now would say. No
    /// session is made or touched.
    pub fn probe(&self) -> Status {
        if self.mixed {
            return Status::Mixed;
        }
        self.limit.start(false);
        match self.volume().and_then(|mut volume| volume.dirty()) {
            Ok(_) => Status::Ok,
            Err(error) => status_of(error, self.limit),
        }
    }

    fn volume(&self) -> Result<Volume<Timed<'a, D>>, Error> {
        Volume::open(Timed { disk: self.disk, limit: self.limit })
    }

    /// Answers one call: the status, and the words. `brought` is the buffer
    /// of the capability that came with it, if one did, [`Server::takes`] gave
    /// it a place and it could be mapped; whatever is not kept is dropped.
    pub fn handle(&mut self, badge: u64, label: u32, words: [u64; 4], brought: Option<B>) -> (Status, [u64; 4]) {
        let done = match badge {
            SHELL => self.shell(label, words, brought),
            _ => self.program(badge, label, words, brought),
        };
        let port = if badge == SHELL && label == op::OPEN { self.port } else { 0 };
        match done {
            Ok(words) => (Status::Ok, words),
            Err(Status::TooOften) => (Status::TooOften, [self.closed_for().div_ceil(60_000_000_000), 0, 0, 0]),
            Err(status) => (status, [0, 0, 0, port]),
        }
    }

    fn shell(&mut self, label: u32, words: [u64; 4], brought: Option<B>) -> Result<[u64; 4], Status> {
        if self.leaving {
            return Err(Status::Switching);
        }
        self.limit.start(false);
        let done = match label {
            op::OPEN => self.open(words, brought),
            op::UNGRANT => self.ungrant(words[0]),
            op::LIST | op::FILE | op::READ | op::CLOSE | op::GRANT => self.in_session(label, words),
            op::SAVE if self.marker.is_some() => self.in_session(label, words),
            // For a `usbput` that has made way for this one.
            op::BEGIN | op::PUT | op::COMMIT | op::QUIT if self.marker.is_some() => Err(Status::NoSession),
            _ => Err(Status::Invalid),
        };
        // The shell's next request is likely on its way.
        self.turn = self.turn.max((self.limit.clock)().saturating_add(SHELL_TURN_NS));
        done
    }

    fn open(&mut self, words: [u64; 4], brought: Option<B>) -> Result<[u64; 4], Status> {
        if words[0] != VERSION {
            return Err(Status::Invalid);
        }
        if self.mixed {
            return Err(Status::Mixed);
        }
        let mut buffer = brought.ok_or(Status::BadBuffer)?;
        // The one before is gone whatever becomes of this one.
        self.session = None;
        let mut volume = self.volume().map_err(|error| status_of(error, self.limit))?;
        let dirty = volume.dirty().map_err(|error| status_of(error, self.limit))?;
        let facts = facts(&mut volume).map_err(|error| status_of(error, self.limit))?;
        let facts = facts.encode().ok_or(Status::Damaged)?;
        let mut flags = if dirty { 0 } else { flag::CLEAN };
        // A mark that cannot be read is none.
        if self.marker.is_some_and(|marker| volume.size(&[marker]).is_ok()) {
            flags |= flag::MARKED;
        }
        buffer.copy_out(&facts).map_err(|()| Status::BadBuffer)?;
        self.session = Some(Session { buffer, volume, file: None });
        Ok([self.number, flags, facts.len() as u64, self.port])
    }

    fn in_session(&mut self, label: u32, words: [u64; 4]) -> Result<[u64; 4], Status> {
        let session = self.session.as_mut().ok_or(Status::NoSession)?;
        if words[0] != self.number {
            return Err(Status::NoSession);
        }
        let done = match label {
            op::LIST => path(&mut session.buffer, &mut self.bytes, words[1]).and_then(|names| {
                list(&mut session.volume, &mut session.buffer, &names, words[2], self.limit)
            }),
            op::FILE => {
                // Whatever becomes of this, the one before is not the open file.
                session.file = None;
                path(&mut session.buffer, &mut self.bytes, words[1]).and_then(|names| {
                    let file = session.volume.open_file(&names).map_err(|error| status_of(error, self.limit))?;
                    let size = file.size();
                    session.file = Some(file);
                    Ok([u64::from(size), 0, 0, 0])
                })
            }
            op::READ => session.file.as_ref().ok_or(Status::NoFile).and_then(|file| {
                read(&mut session.volume, &mut session.buffer, &mut self.bytes, file, words[1], words[2], self.limit)
            }),
            op::GRANT => return self.grant(words[1], words[2], words[3]),
            op::SAVE => return self.save(),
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

    /// How long no save may be asked for yet.
    fn closed_for(&self) -> u64 {
        self.closed.saturating_sub((self.limit.clock)())
    }

    /// Makes way for a save, unless what can be seen from here speaks against
    /// it. `usbput` looks at all of it again before it writes.
    fn save(&mut self) -> Result<[u64; 4], Status> {
        let (Some(session), Some(marker)) = (self.session.as_mut(), self.marker) else {
            return Err(Status::Invalid);
        };
        // A grant ends with its `usbread`: none is taken from a program.
        if !self.grants.is_empty() {
            return Err(Status::InUse);
        }
        match session.volume.size(&[marker]) {
            Ok(_) => {}
            Err(Error::NotFound) => return Err(Status::NotMarked),
            Err(error) => return Err(status_of(error, self.limit)),
        }
        if session.volume.place().read_only {
            return Err(Status::WriteProtected);
        }
        if session.volume.dirty().map_err(|error| status_of(error, self.limit))? {
            return Err(Status::NeedsCheck);
        }
        // Last: where the stick itself is the reason, no waiting helps.
        if self.closed_for() > 0 {
            return Err(Status::TooOften);
        }
        (self.session, self.volume, self.file) = (None, None, None);
        self.leaving = true;
        Ok([0; 4])
    }

    /// Makes a grant of the `count` folders whose paths are the first `length`
    /// bytes of the shell's buffer, numbered `badge`: the shell's choice,
    /// so that it can take back a grant whose answer it did not get. Above
    /// every earlier one, and so never a second time.
    fn grant(&mut self, length: u64, count: u64, badge: u64) -> Result<[u64; 4], Status> {
        let session = self.session.as_mut().ok_or(Status::NoSession)?;
        if badge <= self.granted || count == 0 || count > ROOTS as u64 || length > (ROOTS * (2 + MAX_PATH)) as u64 {
            return Err(Status::Invalid);
        }
        let bytes = &mut self.bytes[..length as usize];
        session.buffer.copy_in(bytes).map_err(|()| Status::BadBuffer)?;
        let mut rest = &bytes[..];
        let mut roots = Vec::new();
        for _ in 0..count {
            let (head, after) = rest.split_first_chunk::<2>().ok_or(Status::Invalid)?;
            let (path, after) = after.split_at_checked(usize::from(u16::from_le_bytes(*head))).ok_or(Status::Invalid)?;
            let names = split_path(path).filter(|names| !names.is_empty()).ok_or(Status::BadName)?;
            // It is a folder that is there.
            session.volume.list(&names, 0, 1).map_err(|error| status_of(error, self.limit))?;
            roots.push(names.join("/"));
            rest = after;
        }
        if !rest.is_empty() {
            return Err(Status::Invalid);
        }
        if self.grants.len() >= GRANTS {
            return Err(Status::NoRoom);
        }
        let place = (1..=GRANTS).find(|place| self.grants.iter().all(|g| g.place != *place)).ok_or(Status::NoRoom)?;
        self.granted = badge;
        self.grants.push(Grant { badge, place, paused: 0, roots, buffer: None, open: None });
        Ok([badge, 0, 0, 0])
    }

    fn ungrant(&mut self, badge: u64) -> Result<[u64; 4], Status> {
        let i = self.grants.iter().position(|g| g.badge == badge).ok_or(Status::NoGrant)?;
        self.grants.remove(i);
        if self.file.as_ref().is_some_and(|(of, _)| *of == badge) {
            self.file = None;
        }
        if self.grants.is_empty() {
            self.volume = None;
        }
        Ok([0; 4])
    }

    fn program(&mut self, badge: u64, label: u32, words: [u64; 4], brought: Option<B>) -> Result<[u64; 4], Status> {
        let i = self.grants.iter().position(|g| g.badge == badge).ok_or(Status::NoGrant)?;
        if !matches!(label, op::ATTACH | op::LIST | op::FILE | op::READ | op::CLOSE) {
            return Err(Status::Invalid);
        }
        if label == op::ATTACH {
            if !(ATTACH_OLDEST..=VERSION).contains(&words[0]) {
                return Err(Status::Invalid);
            }
            let buffer = brought.ok_or(Status::BadBuffer)?;
            let grant = &mut self.grants[i];
            (grant.buffer, grant.open) = (Some(buffer), None);
            return Ok([self.number, 0, 0, 0]);
        }
        if words[0] != self.number || self.grants[i].buffer.is_none() {
            return Err(Status::NoSession);
        }
        if label == op::CLOSE {
            let grant = &mut self.grants[i];
            (grant.buffer, grant.open) = (None, None);
            return Ok([0; 4]);
        }
        let began = (self.limit.clock)();
        if began < self.grants[i].paused.max(self.turn) {
            return Err(Status::Later);
        }
        self.limit.start(true);
        let done = self.read_for(i, label, words);
        let ended = (self.limit.clock)();
        self.grants[i].paused = ended.saturating_add(ended.saturating_sub(began).max(PAUSE_NS));
        self.turn = self.turn.max(ended.saturating_add(PAUSE_NS));
        if done == Err(Status::BadBuffer) {
            (self.grants[i].buffer, self.grants[i].open) = (None, None);
        }
        done
    }

    /// A program's `LIST`, `FILE` or `READ`.
    fn read_for(&mut self, i: usize, label: u32, words: [u64; 4]) -> Result<[u64; 4], Status> {
        if self.volume.is_none() {
            self.volume = Some(self.volume().map_err(|error| status_of(error, self.limit))?);
        }
        let (Some(volume), grant) = (self.volume.as_mut(), &mut self.grants[i]) else {
            return Err(Status::Failed);
        };
        let buffer = grant.buffer.as_mut().ok_or(Status::NoSession)?;
        match label {
            op::LIST => {
                let names = below(buffer, &mut self.bytes, words[1], &grant.roots, words[3])?;
                let names: Vec<&str> = names.iter().map(String::as_str).collect();
                list(volume, buffer, &names, words[2], self.limit)
            }
            op::FILE => {
                grant.open = None;
                self.file = None;
                let names = below(buffer, &mut self.bytes, words[1], &grant.roots, words[2])?;
                let parts: Vec<&str> = names.iter().map(String::as_str).collect();
                let file = volume.open_file(&parts).map_err(|error| status_of(error, self.limit))?;
                let size = file.size();
                (grant.open, self.file) = (Some(names.join("/")), Some((grant.badge, file)));
                Ok([u64::from(size), 0, 0, 0])
            }
            _ => {
                let open = grant.open.as_ref().ok_or(Status::NoFile)?;
                if self.file.as_ref().is_none_or(|(of, _)| *of != grant.badge) {
                    self.file = None;
                    let parts: Vec<&str> = open.split('/').collect();
                    let file = volume.open_file(&parts).map_err(|error| status_of(error, self.limit))?;
                    self.file = Some((grant.badge, file));
                }
                let (_, file) = self.file.as_ref().ok_or(Status::NoFile)?;
                read(volume, buffer, &mut self.bytes, file, words[1], words[2], self.limit)
            }
        }
    }
}

/// What the volume and its partition say of themselves.
pub fn facts<D: Device>(volume: &mut Volume<D>) -> Result<Facts, Error> {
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

/// The names from the root of the path of `length` bytes in the buffer,
/// below the `root`-th of `roots`.
fn below<B: Buffer>(buffer: &mut B, bytes: &mut [u8], length: u64, roots: &[String], root: u64) -> Result<Vec<String>, Status> {
    let root = usize::try_from(root).ok().and_then(|n| roots.get(n)).ok_or(Status::Invalid)?;
    let names = path(buffer, bytes, length)?;
    let all: Vec<String> = root.split('/').chain(names).map(String::from).collect();
    if all.len() > MAX_DEPTH {
        return Err(Status::BadName);
    }
    Ok(all)
}

fn list<D: Stepped, B: Buffer>(
    volume: &mut Volume<Timed<'_, D>>,
    buffer: &mut B,
    names: &[&str],
    from: u64,
    limit: &Limit,
) -> Result<[u64; 4], Status> {
    let from = u32::try_from(from).map_err(|_| Status::Invalid)?;
    let piece = volume.list(names, from, PIECE).map_err(|error| status_of(error, limit))?;
    let mut out = Vec::new();
    for listed in &piece.entries {
        // `fat` gives no name over `NAME_MAX`.
        let mut entry = Entry::new(listed.name(), listed.size, listed.folder, listed.findable).ok_or(Status::Damaged)?;
        if let Some(long) = listed.long_name() {
            entry = entry.with_long(long).ok_or(Status::Damaged)?;
        }
        entry.encode(&mut out);
    }
    buffer.copy_out(&out).map_err(|()| Status::BadBuffer)?;
    Ok([piece.entries.len() as u64, out.len() as u64, piece.next.map_or(NO_NEXT, u64::from), 0])
}

fn read<D: Stepped, B: Buffer>(
    volume: &mut Volume<Timed<'_, D>>,
    buffer: &mut B,
    bytes: &mut [u8],
    file: &File,
    offset: u64,
    wanted: u64,
    limit: &Limit,
) -> Result<[u64; 4], Status> {
    let offset = u32::try_from(offset).map_err(|_| Status::Invalid)?;
    let wanted = wanted.min(BUFFER as u64) as usize;
    let got = volume.read_at(file, offset, &mut bytes[..wanted]).map_err(|error| status_of(error, limit))?;
    buffer.copy_out(&bytes[..got]).map_err(|()| Status::BadBuffer)?;
    Ok([got as u64, 0, 0, 0])
}
