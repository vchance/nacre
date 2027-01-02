//! One session over a fake device. The device accepts the request layout
//! of virtio 1.2 section 5.2 and completes it. It does not emulate registers.

use alloc::vec;
use alloc::vec::Vec;

use crate::admit::{features_of, Mark, Negotiated, Offer};
use crate::call::{self, admit, info_record, info_words, reply_of, Action, Limits, INFO_BYTES};
use crate::virtio::{
    header, read_header, sector_of, descriptor, DESC_NEXT, DESC_WRITE, HEADER_BYTES, ID_BYTES,
    MAX_TRANSFER, S_IOERR, S_OK, S_UNSUPP, T_DISCARD, T_FLUSH, T_GET_ID, T_IN, T_OUT,
};

/// What a request answers. `Medium` names the logical block the request
/// started at: the device reports the request, not a byte inside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Done.
    Ok,
    /// The request is malformed. Nothing was done.
    Invalid,
    /// Discard, write zeroes, zones, events, sanitize, and FUA. Virtio 1.2
    /// section 5.2 has no FUA flag, so a write that asks for one is this.
    Unsupported,
    /// A second session. This slice serves one.
    Full,
    /// The device is read-only, or it has a volatile cache and no flush.
    ReadOnly,
    /// The medium failed the request, at this logical block.
    Medium(u64),
    /// A read was not done, and nothing says that the medium is why: the next
    /// may pass.
    Failed,
    /// The device is gone. A timeout retires it the same way: this driver
    /// cannot reset a function.
    Gone,
    /// A vectored call's list was refused (`nacre_blk::plan`): nothing was
    /// posted. Not [`Status::Invalid`], which also says "no session here" and so,
    /// to a client, that the driver instance was replaced.
    BadList,
}

/// What `INFO` answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    /// Logical block, 512 or 4096.
    pub logical: u32,
    /// Physical block. Topology is not negotiated, so this equals `logical`.
    pub physical: u32,
    /// Capacity in logical blocks.
    pub blocks: u64,
    /// The most bytes one request may move.
    pub max_transfer: u64,
    /// How many requests the one queue holds.
    pub depth: u16,
    /// `VIRTIO_BLK_F_CONFIG_WCE` and the writeback byte.
    pub volatile_cache: bool,
    /// `VIRTIO_BLK_F_FLUSH` was negotiated.
    pub flush: bool,
    /// Always false: virtio 1.2 section 5.2 defines no FUA flag.
    pub fua: bool,
    /// `VIRTIO_BLK_F_RO`.
    pub read_only: bool,
    /// Writes and flushes are refused even if `read_only` is false.
    pub writes_refused: bool,
    /// The kernel's mark.
    pub mark: Mark,
    /// The device's identity, `VIRTIO_BLK_T_GET_ID`, twenty bytes.
    pub identity: [u8; ID_BYTES],
}

impl Info {
    /// What `INFO` answers a client that may not write, and what its calls are
    /// admitted against: exactly a read-only disk, so that `WRITE`, `WRITEV`
    /// and `FLUSH` are refused as they are there. The rest is the disk's.
    pub const fn without_writes(mut self) -> Info {
        self.read_only = true;
        self.writes_refused = true;
        self.volatile_cache = false;
        self.flush = false;
        self.fua = false;
        self
    }
}

#[cfg(test)]
mod without_writes_tests {
    use super::*;
    use crate::{admit, answer, info_flag, info_words, op, reply_of, Limits, Status};

    fn writable() -> Info {
        Info {
            logical: 512,
            physical: 512,
            blocks: 100,
            max_transfer: 4096,
            depth: 1,
            volatile_cache: true,
            flush: true,
            fua: false,
            read_only: false,
            writes_refused: false,
            mark: Mark::Confined,
            identity: [0; ID_BYTES],
        }
    }

    fn limits(info: &Info) -> Limits {
        Limits {
            logical: info.logical,
            blocks: info.blocks,
            window: 4096,
            max_transfer: info.max_transfer,
            writes_refused: info.writes_refused,
            flush: info.flush,
            open: true,
            gone: false,
            range_start: 0,
            range_blocks: info.blocks,
            range_write: !info.writes_refused,
        }
    }

    #[test]
    fn a_client_without_the_right_is_refused_as_on_a_read_only_disk() {
        let none = writable().without_writes();
        let flags = info_words(&none)[3];
        let refused = info_flag::READ_ONLY | info_flag::WRITES_REFUSED;
        assert_eq!(flags & (refused | info_flag::FLUSH | info_flag::VOLATILE), refused);
        assert_eq!(reply_of(Status::ReadOnly).0, answer::READ_ONLY);
        for (label, words) in [(op::WRITE, [0, 1, 0, 0]), (op::WRITEV, [1, 0, 0, 0]), (op::FLUSH, [0; 4])] {
            assert_eq!(admit(&limits(&none), label, words), Err(Status::ReadOnly), "{label}");
            assert!(admit(&limits(&writable()), label, words).is_ok(), "{label}");
        }
        assert_eq!(admit(&limits(&none), op::DERIVE, [0, 1, 1, 0]), Err(Status::ReadOnly));
        assert!(admit(&limits(&none), op::READ, [0, 1, 0, 0]).is_ok());
    }
}

/// A block device in memory. Completes one request's descriptor chain.
pub struct Disk {
    logical: u32,
    data: Vec<u8>,
    /// Logical blocks of writes that completed and are not yet covered by
    /// a completed flush, in the order they completed.
    pending: Vec<u64>,
    /// Logical blocks covered by completed flushes, in order.
    durable: Vec<u64>,
    /// A logical block whose next read or write is a medium error.
    fail: Option<u64>,
    identity: [u8; ID_BYTES],
    negotiated: Negotiated,
    depth: u16,
    gone: bool,
}

impl Disk {
    /// `storage` is the device's bytes, a whole number of logical blocks.
    pub fn new(
        mark: Mark,
        offer: Offer,
        storage: Vec<u8>,
        identity: [u8; ID_BYTES],
        depth: u16,
    ) -> Result<Self, crate::admit::Refuse> {
        let negotiated = features_of(mark, offer)?;
        if storage.len() % negotiated.logical as usize != 0 || depth == 0 {
            return Err(crate::admit::Refuse::BlockSize);
        }
        Ok(Self {
            logical: negotiated.logical,
            data: storage,
            pending: Vec::new(),
            durable: Vec::new(),
            fail: None,
            identity,
            negotiated,
            depth,
            gone: false,
        })
    }

    /// The next access to `block` completes as a medium error.
    pub fn fail_at(&mut self, block: u64) {
        self.fail = Some(block);
    }

    /// Later requests answer [`Status::Gone`].
    pub fn retire(&mut self) {
        self.gone = true;
    }

    /// Logical blocks a completed flush has covered, in completion order.
    pub fn durable(&self) -> &[u64] {
        &self.durable
    }

    fn blocks(&self) -> u64 {
        self.data.len() as u64 / u64::from(self.logical)
    }

    /// Walks a descriptor chain laid out in `memory`. Addresses in the
    /// descriptors are offsets into `memory`. At most four descriptors.
    pub fn perform(&mut self, memory: &mut [u8], chain: usize) -> Status {
        if self.gone {
            return Status::Gone;
        }
        let Some(mut request) = chain_of(memory, chain) else {
            return Status::Invalid;
        };
        let Some((kind, sector)) = read_header(&request.header) else {
            return Status::Invalid;
        };
        let status = self.apply(kind, sector, request.data.as_deref_mut());
        if let Some(at) = request.status_at {
            if at < memory.len() {
                memory[at] = match status {
                    Status::Ok => S_OK,
                    Status::Unsupported => S_UNSUPP,
                    Status::Medium(_) => S_IOERR,
                    _ => S_IOERR,
                };
            }
        }
        // A read's bytes were written through the data descriptor when
        // `apply` filled `request.data`. Copy them back.
        if let (Status::Ok, Some(data), Some(at)) = (status, request.data, request.data_at) {
            let end = at + data.len();
            if end <= memory.len() {
                memory[at..end].copy_from_slice(&data);
            }
        }
        status
    }

    fn apply(&mut self, kind: u32, sector: u64, data: Option<&mut [u8]>) -> Status {
        if kind == T_DISCARD {
            return Status::Unsupported;
        }
        if kind == T_GET_ID {
            let Some(data) = data else {
                return Status::Invalid;
            };
            let n = data.len().min(ID_BYTES);
            data[..n].copy_from_slice(&self.identity[..n]);
            return Status::Ok;
        }
        if kind == T_FLUSH {
            self.durable.extend(self.pending.drain(..));
            return Status::Ok;
        }
        let per = u64::from(self.logical) / crate::virtio::SECTOR;
        if per == 0 || sector % per != 0 {
            return Status::Invalid;
        }
        let block = sector / per;
        let Some(data) = data else {
            return Status::Invalid;
        };
        if data.len() % self.logical as usize != 0 || data.is_empty() {
            return Status::Invalid;
        }
        let count = data.len() as u64 / u64::from(self.logical);
        if block.checked_add(count).is_none_or(|end| end > self.blocks()) {
            return Status::Invalid;
        }
        if data.len() as u64 > MAX_TRANSFER {
            return Status::Invalid;
        }
        if self.fail == Some(block) {
            self.fail = None;
            return Status::Medium(block);
        }
        let start = block as usize * self.logical as usize;
        let end = start + data.len();
        if kind == T_IN {
            data.copy_from_slice(&self.data[start..end]);
            return Status::Ok;
        }
        if kind == T_OUT {
            self.data[start..end].copy_from_slice(data);
            for i in 0..count {
                self.pending.push(block + i);
            }
            return Status::Ok;
        }
        Status::Unsupported
    }
}

struct Chain {
    header: Vec<u8>,
    data: Option<Vec<u8>>,
    data_at: Option<usize>,
    status_at: Option<usize>,
}

fn chain_of(memory: &[u8], chain: usize) -> Option<Chain> {
    let mut at = chain;
    let mut header = None;
    let mut data = None;
    let mut data_at = None;
    let mut status_at = None;
    for _ in 0..4 {
        let desc = memory.get(at..at + 16)?;
        let addr = u64::from_le_bytes(desc[..8].try_into().ok()?) as usize;
        let len = u32::from_le_bytes(desc[8..12].try_into().ok()?) as usize;
        let flags = u16::from_le_bytes(desc[12..14].try_into().ok()?);
        let next = u16::from_le_bytes(desc[14..16].try_into().ok()?) as usize;
        let bytes = memory.get(addr..addr + len)?.to_vec();
        if header.is_none() && len == HEADER_BYTES && flags & DESC_WRITE == 0 {
            header = Some(bytes);
        } else if len == 1 && flags & DESC_WRITE != 0 {
            status_at = Some(addr);
        } else if data.is_none() {
            data_at = Some(addr);
            data = Some(bytes);
        } else {
            return None;
        }
        if flags & DESC_NEXT == 0 {
            break;
        }
        at = next;
    }
    Some(Chain {
        header: header?,
        data,
        data_at,
        status_at,
    })
}

/// The one session. A second [`Service::open`] is [`Status::Full`].
pub struct Service {
    disk: Disk,
    open: bool,
    /// Bytes `OPEN` named. `None` for a session opened by [`Service::open`],
    /// whose buffer is whatever slice the call passes.
    window: Option<u64>,
    range_start: u64,
    range_blocks: u64,
    range_write: bool,
    /// A vectored call posts this many extents and then answers `AGAIN`: the
    /// driver's budget (`VECTOR_BUDGET_NS`) spent, as a test sets it.
    budget_extents: Option<usize>,
}

impl Service {
    /// Refuses the device, with no session, when section 3 says to.
    pub fn start(
        mark: Mark,
        offer: Offer,
        storage: Vec<u8>,
        identity: [u8; ID_BYTES],
        depth: u16,
    ) -> Result<Self, crate::admit::Refuse> {
        let disk = Disk::new(mark, offer, storage, identity, depth)?;
        let range_blocks = disk.blocks();
        Ok(Self {
            disk,
            open: false,
            window: None,
            range_start: 0,
            range_blocks,
            range_write: true,
            budget_extents: None,
        })
    }

    fn limits(&self) -> Limits {
        Limits {
            logical: self.disk.logical,
            blocks: self.disk.blocks(),
            window: self.window.unwrap_or(MAX_TRANSFER),
            max_transfer: MAX_TRANSFER,
            writes_refused: self.disk.negotiated.writes_refused(),
            flush: self.disk.negotiated.flush,
            open: self.open,
            gone: self.disk.gone,
            range_start: self.range_start,
            range_blocks: self.range_blocks,
            range_write: self.range_write && !self.disk.negotiated.writes_refused(),
        }
    }

    /// One call. `buf` is the payload of a read or a write, and receives
    /// the `INFO` record when it is long enough. A session opened here
    /// admits a transfer only up to the pages named in `OPEN`.
    pub fn call(&mut self, label: u32, words: [u64; 4], buf: &mut [u8]) -> (u32, [u64; 4]) {
        let action = match admit(&self.limits(), label, words) {
            Ok(action) => action,
            Err(status) => return reply_of(status),
        };
        match action {
            Action::Open { bytes } => {
                self.open = true;
                self.window = Some(bytes);
                reply_of(Status::Ok)
            }
            Action::Info => {
                let info = self.info();
                if buf.len() >= INFO_BYTES {
                    buf[..INFO_BYTES].copy_from_slice(&info_record(&info));
                }
                (call::answer::OK, info_words(&info))
            }
            Action::Read { block, bytes, .. } => {
                if buf.len() != bytes as usize {
                    return reply_of(Status::Invalid);
                }
                reply_of(self.read(block, words[1], buf).err().unwrap_or(Status::Ok))
            }
            Action::Write { block, bytes, .. } => {
                if buf.len() != bytes as usize {
                    return reply_of(Status::Invalid);
                }
                reply_of(self.write(block, words[1], buf, false).err().unwrap_or(Status::Ok))
            }
            Action::Flush => reply_of(self.flush().err().unwrap_or(Status::Ok)),
            Action::Vector { write, count } => self.vector(write, count, buf),
            Action::Narrow { start, blocks, write } => {
                self.range_start = start;
                self.range_blocks = blocks;
                self.range_write = write;
                reply_of(Status::Ok)
            }
        }
    }

    /// A vectored call: `buf` is the session's buffer, whose first page is the
    /// list. The list is copied out and admitted whole before any extent is
    /// performed, and the extents are then performed one after the other (the
    /// drivers have several in flight; what is answered is the same). A failing extent ends the call, and its index is
    /// in word 1 of the answer.
    fn vector(&mut self, write: bool, count: u64, buf: &mut [u8]) -> (u32, [u64; 4]) {
        let Some(needed) = crate::vector::list_bytes(count) else {
            return reply_of(Status::Invalid);
        };
        if buf.len() < needed {
            return reply_of(Status::Invalid);
        }
        let list = buf[..needed].to_vec();
        let plan = match crate::vector::plan(&self.limits(), write, count, &list) {
            Ok(plan) => plan,
            Err(status) => return reply_of(status),
        };
        if plan.list().iter().any(|e| (e.offset + u64::from(e.bytes)) as usize > buf.len()) {
            return reply_of(Status::Invalid);
        }
        for (index, e) in plan.list().iter().enumerate() {
            if index > 0 && self.budget_extents.is_some_and(|n| index >= n.max(1)) {
                let mut words = [0; 4];
                words[1] = index as u64;
                return (call::answer::AGAIN, words);
            }
            let part = &mut buf[e.offset as usize..(e.offset + u64::from(e.bytes)) as usize];
            let done = if write {
                self.write(e.block, e.count, part, false)
            } else {
                self.read(e.block, e.count, part)
            };
            if let Err(status) = done {
                let (label, mut words) = reply_of(status);
                words[1] = index as u64;
                return (label, words);
            }
        }
        reply_of(Status::Ok)
    }

    /// Makes every vectored call stop after `extents` extents (at least one is
    /// always done) with `AGAIN` and the index of the first not posted.
    pub fn stop_batches_after(&mut self, extents: Option<usize>) {
        self.budget_extents = extents;
    }

    /// What the device holds (blocks written so far, flushed or not).
    pub fn image(&self) -> &[u8] {
        &self.disk.data
    }

    /// Opens the one session.
    pub fn open(&mut self) -> Result<(), Status> {
        if self.disk.gone {
            return Err(Status::Gone);
        }
        if self.open {
            return Err(Status::Full);
        }
        self.open = true;
        Ok(())
    }

    /// What the device is. Usable without a session: `INFO` is also how a
    /// client decides not to write.
    pub fn info(&self) -> Info {
        let n = self.disk.negotiated;
        Info {
            logical: n.logical,
            physical: n.physical,
            blocks: self.disk.blocks(),
            max_transfer: MAX_TRANSFER,
            depth: self.disk.depth,
            volatile_cache: n.volatile_cache,
            flush: n.flush,
            fua: n.fua,
            read_only: n.read_only,
            writes_refused: n.writes_refused(),
            mark: n.mark,
            identity: self.disk.identity,
        }
    }

    /// Reads `count` logical blocks at `block` into `buf`.
    pub fn read(&mut self, block: u64, count: u64, buf: &mut [u8]) -> Result<(), Status> {
        self.io(T_IN, block, count, buf)
    }

    /// Writes `count` logical blocks at `block`. `fua` is refused: virtio
    /// 1.2 section 5.2 has no such flag.
    pub fn write(&mut self, block: u64, count: u64, buf: &mut [u8], fua: bool) -> Result<(), Status> {
        if fua {
            self.alive()?;
            return Err(Status::Unsupported);
        }
        if self.disk.negotiated.writes_refused() {
            self.alive()?;
            return Err(Status::ReadOnly);
        }
        self.io(T_OUT, block, count, buf)
    }

    /// Makes durable every write that has already completed.
    pub fn flush(&mut self) -> Result<(), Status> {
        self.alive()?;
        if !self.open {
            return Err(Status::Invalid);
        }
        if self.disk.negotiated.writes_refused() {
            return Err(Status::ReadOnly);
        }
        if !self.disk.negotiated.flush {
            return Err(Status::Unsupported);
        }
        let mut memory = request_memory(T_FLUSH, 0, &[]);
        let status = self.disk.perform(&mut memory, 0);
        done(status)
    }

    /// Not negotiated.
    pub fn discard(&mut self) -> Result<(), Status> {
        self.alive()?;
        Err(Status::Unsupported)
    }

    /// The blocks a completed flush covered.
    pub fn durable(&self) -> &[u64] {
        self.disk.durable()
    }

    /// The next access of `block` is a medium error.
    pub fn fail_at(&mut self, block: u64) {
        self.disk.fail_at(block);
    }

    /// The device is gone.
    pub fn retire(&mut self) {
        self.disk.retire();
    }

    fn alive(&self) -> Result<(), Status> {
        if self.disk.gone {
            Err(Status::Gone)
        } else {
            Ok(())
        }
    }

    fn io(&mut self, kind: u32, block: u64, count: u64, buf: &mut [u8]) -> Result<(), Status> {
        self.alive()?;
        if !self.open {
            return Err(Status::Invalid);
        }
        let logical = u64::from(self.disk.logical);
        let Some(bytes) = count.checked_mul(logical) else {
            return Err(Status::Invalid);
        };
        if count == 0 || bytes > MAX_TRANSFER || buf.len() as u64 != bytes {
            return Err(Status::Invalid);
        }
        let Some(sector) = sector_of(block, self.disk.logical) else {
            return Err(Status::Invalid);
        };
        let mut memory = request_memory(kind, sector, buf);
        let status = self.disk.perform(&mut memory, 0);
        if status == Status::Ok && kind == T_IN {
            // Descriptors, then the header, then the payload.
            let data_at = 3 * 16 + HEADER_BYTES;
            buf.copy_from_slice(&memory[data_at..data_at + buf.len()]);
        }
        done(status)
    }
}

fn done(status: Status) -> Result<(), Status> {
    if status == Status::Ok {
        Ok(())
    } else {
        Err(status)
    }
}

/// Header, then payload, then the status byte, then three descriptors at
/// the front... descriptors need to point at the payload, so the layout is
/// descriptors first (3 * 16), then header, data, status.
fn request_memory(kind: u32, sector: u64, data: &[u8]) -> Vec<u8> {
    let desc = 3 * 16;
    let header_at = desc;
    let data_at = header_at + HEADER_BYTES;
    let status_at = data_at + data.len();
    let mut memory = vec![0; status_at + 1];
    memory[status_at] = 0xff;
    memory[header_at..header_at + HEADER_BYTES].copy_from_slice(&header(kind, sector));
    if !data.is_empty() {
        memory[data_at..status_at].copy_from_slice(data);
    }
    let data_flags = DESC_NEXT | if kind == T_IN { DESC_WRITE } else { 0 };
    // Flush and anything with no payload: header then status. The status
    // byte is device-written either way.
    if data.is_empty() {
        memory[0..16].copy_from_slice(&descriptor(header_at as u64, HEADER_BYTES as u32, DESC_NEXT, 16));
        memory[16..32].copy_from_slice(&descriptor(status_at as u64, 1, DESC_WRITE, 0));
    } else {
        memory[0..16].copy_from_slice(&descriptor(header_at as u64, HEADER_BYTES as u32, DESC_NEXT, 16));
        memory[16..32].copy_from_slice(&descriptor(data_at as u64, data.len() as u32, data_flags, 32));
        memory[32..48].copy_from_slice(&descriptor(status_at as u64, 1, DESC_WRITE, 0));
    }
    memory
}
