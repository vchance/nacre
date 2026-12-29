//! Bring-up and requests (`docs/design-nvme.md` sections 4.2 and 4.3), one
//! request at a time, one I/O queue pair. A request is one extent or several;
//! `read_many` and `write_many` have up to [`DEPTH_MAX`] of their commands in
//! flight at once (`docs/design-s4-queue-depth.md`), everything else one.

use core::sync::atomic::{fence, Ordering};

use crate::cmd::{cns, AdminEntry, Completion, IoEntry};
use crate::gate::{permit, Context, Drive, Gate, Submission};
use crate::inflight::{slot_of, InFlight, SLOTS};
use crate::identify::{ControllerData, NamespaceData, IDENTIFY_READ};
use crate::prp::prps;
use crate::SERIAL_BYTES;

/// The page size given to the controller.
pub const PAGE: usize = 4096;
/// Pages of queue memory: admin SQ and CQ, I/O SQ and CQ, a PRP list for each
/// I/O command in flight and the Identify buffer.
pub const QUEUE_PAGES: usize = 5 + SLOTS;
const ADMIN_SQ: usize = 0;
const ADMIN_CQ: usize = PAGE;
const IO_SQ: usize = 2 * PAGE;
const IO_CQ: usize = 3 * PAGE;
const LISTS: usize = 4 * PAGE;
const DATA: usize = LISTS + SLOTS * PAGE;
/// Entries of the admin queue, at most. It has one command in flight.
const ADMIN_ENTRIES: u32 = 16;
/// Entries of the I/O queue, at most: room for `DEPTH_MAX` commands, since a
/// queue of `n` entries holds `n - 1`.
const IO_ENTRIES: u32 = 32;
/// I/O commands in flight, at most.
pub const DEPTH_MAX: usize = SLOTS;
/// How long one command may take.
const PATIENCE_NS: u64 = nacre_blk::NVME_COMMAND_PATIENCE_NS;
/// How long a Flush may take: a drive with a large volatile cache may need
/// longer than any other command.
pub const FLUSH_PATIENCE_NS: u64 = nacre_blk::NVME_FLUSH_PATIENCE_NS;
/// How long the drive may take to finish a shutdown (`CSTS.SHST`).
pub const SHUTDOWN_PATIENCE_NS: u64 = nacre_blk::NVME_SHUTDOWN_PATIENCE_NS;
/// The most a retire waits for `CSTS.RDY` = 0, whatever `CAP.TO` says (it can
/// say 127 s). Added to the longest of the driver's other waits it stays under
/// what a client waits for the driver (`nacre_blk::DRIVER_CALL_WAIT_NS`).
pub const RETIRE_PATIENCE_MAX_NS: u64 = nacre_blk::NVME_RETIRE_PATIENCE_NS;
/// The largest transfer of the block protocol.
const MOST: u64 = 2 << 20;

mod reg {
    pub const CAP: usize = 0x00;
    pub const CC: usize = 0x14;
    pub const CSTS: usize = 0x1c;
    pub const AQA: usize = 0x24;
    pub const ASQ: usize = 0x28;
    pub const ACQ: usize = 0x30;
    pub const DOORBELLS: usize = 0x1000;
}

const CC_EN: u32 = 1;
/// `CC.SHN` = 01b: a normal shutdown.
const CC_SHN_NORMAL: u32 = 1 << 14;
/// `CSTS.SHST`, bits 3:2; 10b is shutdown processing complete.
const SHST_MASK: u32 = 3 << 2;
const SHST_COMPLETE: u32 = 2 << 2;
/// 64-byte submission and 16-byte completion entries.
const CC_SIZES: u32 = 6 << 16 | 4 << 20;
const RDY: u32 = 1;
const CFS: u32 = 2;

/// What the driver needs of the machine.
pub trait Hw {
    /// A controller register.
    fn read32(&mut self, offset: usize) -> u32;
    /// A controller register.
    fn write32(&mut self, offset: usize, value: u32);
    /// Reads the queue memory, `QUEUE_PAGES` pages.
    fn load(&mut self, at: usize, out: &mut [u8]);
    /// Writes the queue memory.
    fn store(&mut self, at: usize, bytes: &[u8]);
    /// The monotonic clock, nanoseconds.
    fn now(&mut self) -> u64;
    /// Lets time pass, until an interrupt or some while, never past
    /// `deadline`. `turn` counts the calls of one wait: sleep longer as it
    /// grows.
    fn idle(&mut self, deadline: u64, turn: u32);
}

/// A borrowed machine is a machine, so that a program can keep its own to
/// disable the controller again after the `Controller` is gone.
impl<H: Hw> Hw for &mut H {
    fn read32(&mut self, offset: usize) -> u32 {
        (**self).read32(offset)
    }
    fn write32(&mut self, offset: usize, value: u32) {
        (**self).write32(offset, value)
    }
    fn load(&mut self, at: usize, out: &mut [u8]) {
        (**self).load(at, out)
    }
    fn store(&mut self, at: usize, bytes: &[u8]) {
        (**self).store(at, bytes)
    }
    fn now(&mut self) -> u64 {
        (**self).now()
    }
    fn idle(&mut self, deadline: u64, turn: u32) {
        (**self).idle(deadline, turn)
    }
}

/// Why something was not done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The controller cannot be driven, for the reason named. It is retired.
    Unusable(&'static str),
    /// A command or a state change did not finish in time. Retired.
    Timeout,
    /// The controller reports a fatal status (`CSTS.CFS`). Retired.
    Fatal,
    /// The command gate refused the entry. Nothing was submitted.
    Refused,
    /// The drive failed the command, with this status.
    Status(u16),
    /// The request does not fit the namespace or the protocol.
    Invalid,
    /// Retired by an earlier error.
    Gone,
    /// The controller was told to stop (`CC.EN` = 0) and did not report
    /// `CSTS.RDY` = 0 in time, or its registers read all ones: it may still
    /// master memory. The caller must end the program, so that the kernel
    /// turns bus mastering off, before it answers anyone.
    Stuck,
}

/// What a command that failed is to whoever asked for it
/// ([`Error::verdict`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing may be written there: this driver's gate or the drive says so.
    ReadOnly,
    /// The request was refused as it stands.
    Invalid,
    /// The drive failed it.
    Medium,
    /// The controller is retired.
    Retired,
}

/// The statuses with which a drive says a write is not allowed: Namespace is
/// Write Protected (generic, 20h) and Attempted Write to Read Only Range
/// (command specific, 82h).
const WRITE_PROTECTED: [u16; 2] = [0x020, 0x182];

impl Error {
    /// `changes`: the command was a Write or a Flush. Of one, whatever status
    /// the drive gave is its failure: `Invalid` is what a client takes for a
    /// driver that was replaced (`nacre_blk::instance_lost`), and it then
    /// waits for a new one. It is kept for what this driver refused itself.
    /// Of a read, only a media error (status type 2) is one, as before.
    pub fn verdict(self, changes: bool) -> Verdict {
        match self {
            Error::Refused => Verdict::ReadOnly,
            Error::Invalid => Verdict::Invalid,
            Error::Status(status) if changes && WRITE_PROTECTED.contains(&(status & 0x7ff)) => Verdict::ReadOnly,
            Error::Status(status) if changes || status >> 8 & 7 == 2 => Verdict::Medium,
            Error::Status(_) => Verdict::Invalid,
            Error::Unusable(_) | Error::Timeout | Error::Fatal | Error::Gone | Error::Stuck => Verdict::Retired,
        }
    }

    /// `text` as the reason for a failure of a call the program makes itself
    /// (a partition table read, a label read), or `None` if the error is
    /// [`Error::Stuck`]: that is never a reason to go on, and the program
    /// ends itself instead of carrying on without the thing it asked for.
    pub fn reason(self, text: &'static str) -> Option<&'static str> {
        match self {
            Error::Stuck => None,
            _ => Some(text),
        }
    }
}

/// What `CAP` says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    /// Largest queue, in entries.
    pub entries: u32,
    /// Doorbell stride: registers are `4 << stride` bytes apart.
    pub stride: u32,
    /// Longest wait for `CSTS.RDY`, nanoseconds.
    pub timeout_ns: u64,
    /// The NVM command set is offered.
    pub nvm: bool,
    /// The smallest page is above 4 KiB.
    pub large_pages: bool,
}

impl Caps {
    fn read(hw: &mut impl Hw) -> Caps {
        let cap = u64::from(hw.read32(reg::CAP)) | u64::from(hw.read32(reg::CAP + 4)) << 32;
        Caps {
            entries: (cap & 0xffff) as u32 + 1,
            stride: (cap >> 32 & 0xf) as u32,
            timeout_ns: (cap >> 24 & 0xff).max(1) * 500_000_000,
            nvm: cap >> 37 & 1 != 0,
            large_pages: cap >> 48 & 0xf != 0,
        }
    }
}

/// A controller that is disabled: it uses no queue and no memory. DMA may now
/// be set up.
#[derive(Clone, Copy, Debug)]
pub struct Cold(Caps);

fn wait_ready(hw: &mut impl Hw, want: bool, timeout: u64, fatal_stops: bool) -> Result<(), Error> {
    let deadline = hw.now().saturating_add(timeout);
    let mut turn = 0;
    loop {
        let status = hw.read32(reg::CSTS);
        if status == u32::MAX {
            return Err(Error::Unusable("its registers read all ones"));
        }
        if fatal_stops && status & CFS != 0 {
            return Err(Error::Fatal);
        }
        if (status & RDY != 0) == want {
            return Ok(());
        }
        if hw.now() >= deadline {
            return Err(Error::Timeout);
        }
        hw.idle(deadline, turn);
        turn += 1;
    }
}

/// Disables the controller, which firmware may have left enabled with queues
/// of its own. To be done before any DMA is possible.
pub fn disable(hw: &mut impl Hw) -> Result<Cold, Error> {
    let caps = Caps::read(hw);
    if !caps.nvm {
        return Err(Error::Unusable("it has no NVM command set"));
    }
    if caps.large_pages {
        return Err(Error::Unusable("its smallest page is above 4 KiB"));
    }
    if caps.entries < 2 {
        return Err(Error::Unusable("its queues are too small"));
    }
    let config = hw.read32(reg::CC);
    if config & CC_EN != 0 {
        // EN may be cleared once the last enable has been answered.
        if hw.read32(reg::CSTS) & (RDY | CFS) == 0 {
            wait_ready(hw, true, caps.timeout_ns, false)?;
        }
        hw.write32(reg::CC, config & !CC_EN);
    }
    wait_ready(hw, false, caps.timeout_ns, false)?;
    Ok(Cold(caps))
}

/// The namespace served, and what `INFO` says of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Namespace {
    /// The drive, as the gate sees it.
    pub drive: Drive,
    /// The controller's data.
    pub controller: ControllerData,
    /// The largest transfer of one request, bytes.
    pub max_transfer: u64,
}

/// One piece of a request: `bytes` bytes at block `lba`, and page-aligned
/// `buffer` in the device's address space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extent {
    /// The first logical block.
    pub lba: u64,
    /// Whole logical blocks, at most 2 MiB.
    pub bytes: u64,
    /// Where the device finds the buffer.
    pub buffer: u64,
}

/// Why a request of several extents failed. Every extent below `extent` was
/// done, unless the controller is retired or stuck: then none is known. What
/// became of those above it is not known either way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatchError {
    /// The first extent that failed.
    pub extent: usize,
    /// Why.
    pub why: Error,
}

struct Queue {
    number: u16,
    entries: u16,
    sq: usize,
    cq: usize,
    tail: u16,
    head: u16,
    phase: bool,
}

impl Queue {
    fn new(number: u16, entries: u16, sq: usize, cq: usize) -> Queue {
        Queue { number, entries, sq, cq, tail: 0, head: 0, phase: true }
    }
}

/// An enabled controller with one namespace.
pub struct Controller<H> {
    hw: H,
    caps: Caps,
    iova: u64,
    gate: Option<Gate>,
    drive: Option<Drive>,
    admin: Queue,
    io: Queue,
    /// The commands of the I/O queue. Empty between requests.
    flight: InFlight,
    admin_cid: u16,
    max_transfer: u64,
    gone: bool,
    /// The commands of the last call change the drive, or make a change durable.
    changing: bool,
    /// How often a Write or a Flush was not reported done.
    doubts: u64,
}

impl<H: Hw> Controller<H> {
    /// Enables a disabled controller whose queue memory the device reaches at
    /// `iova`, identifies it and its first active namespace, and makes the I/O
    /// queue pair.
    pub fn start(hw: H, cold: Cold, iova: u64, gate: Option<Gate>) -> Result<(Self, Namespace), Error> {
        Self::start_pinned(hw, cold, iova, gate, None)
    }

    /// `start`, and the drive must also be the one `expect` names, if that is
    /// given, whatever the build.
    ///
    /// Who the drive is gets known from Identify, which needs the controller
    /// enabled and the admin queue; it is the first thing asked. When the
    /// serial is not the pinned one (the gate's, in a build that has a gate,
    /// or `expect`), the controller is switched off before another command and
    /// before the I/O queue exists. The namespace, its block size and the
    /// window are judged the same way before the queues are made.
    pub fn start_pinned(
        mut hw: H,
        cold: Cold,
        iova: u64,
        gate: Option<Gate>,
        expect: Option<[u8; SERIAL_BYTES]>,
    ) -> Result<(Self, Namespace), Error> {
        let caps = cold.0;
        // A little at a time: the program's stack is small.
        let zero = [0u8; 256];
        for at in (0..QUEUE_PAGES * PAGE).step_by(zero.len()) {
            hw.store(at, &zero);
        }
        let entries = caps.entries.min(ADMIN_ENTRIES) as u16;
        let io_entries = caps.entries.min(IO_ENTRIES) as u16;
        let size = u32::from(entries - 1);
        hw.write32(reg::AQA, size | size << 16);
        for (at, address) in [(reg::ASQ, iova + ADMIN_SQ as u64), (reg::ACQ, iova + ADMIN_CQ as u64)] {
            hw.write32(at, address as u32);
            hw.write32(at + 4, (address >> 32) as u32);
        }
        fence(Ordering::SeqCst);
        hw.write32(reg::CC, CC_SIZES);
        hw.write32(reg::CC, CC_SIZES | CC_EN);
        let mut this = Controller {
            hw,
            caps,
            iova,
            gate,
            drive: None,
            admin: Queue::new(0, entries, ADMIN_SQ, ADMIN_CQ),
            io: Queue::new(1, io_entries, IO_SQ, IO_CQ),
            flight: InFlight::new(),
            admin_cid: 0,
            max_transfer: PAGE as u64,
            gone: false,
            changing: false,
            doubts: 0,
        };
        wait_ready(&mut this.hw, true, caps.timeout_ns, true)?;

        let data = iova + DATA as u64;
        let controller = this.identify(cns::CONTROLLER, 0, data, ControllerData::parse)?;
        let controller = controller.ok_or(Error::Unusable("Identify Controller is not readable"))?;
        let pinned = gate.map(|gate| gate.serial).or(expect);
        if pinned.is_some_and(|serial| serial != controller.serial) {
            return Err(this.retire(Error::Unusable("its serial number is not the one this build names")));
        }
        let nsid = this
            .identify(cns::ACTIVE, 0, data, |bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))?;
        if nsid == 0 || nsid == u32::MAX {
            return Err(Error::Unusable("it has no active namespace"));
        }
        let space = this.identify(cns::NAMESPACE, nsid, data, NamespaceData::parse)?;
        let space = space.ok_or(Error::Unusable("its namespace has a block size that is not 512 or 4096"))?;
        if space.metadata != 0 {
            return Err(Error::Unusable("its namespace has metadata"));
        }
        // MDTS is in units of the smallest page, which is 4 KiB here.
        this.max_transfer = match controller.mdts {
            0 => MOST,
            n => MOST.min((PAGE as u64) << n.min(20)),
        };
        let drive = Drive {
            serial: controller.serial,
            nsid,
            block_bytes: space.block_bytes,
            blocks: space.blocks,
        };
        // A build with a gate serves only the drive it names, with the
        // namespace and block size it names and a window that is on the drive.
        // Nothing more is sent to anything else: no queue is made.
        if let Some(gate) = gate
            && !(gate.matches(&drive) && gate.first.checked_add(gate.count).is_some_and(|end| end <= drive.blocks))
        {
            return Err(this.retire(Error::Unusable("its namespace, block size or size is not what this build names")));
        }
        this.drive = Some(drive);

        this.admin_command(AdminEntry::one_queue_pair())?;
        this.admin_command(AdminEntry::create_cq(io_entries, iova + IO_CQ as u64))?;
        this.admin_command(AdminEntry::create_sq(io_entries, iova + IO_SQ as u64))?;
        let max_transfer = this.max_transfer;
        Ok((this, Namespace { drive, controller, max_transfer }))
    }

    fn identify<T>(&mut self, cns: u32, nsid: u32, at: u64, parse: impl FnOnce(&[u8]) -> T) -> Result<T, Error> {
        self.admin_command(AdminEntry::identify(cns, nsid, at))?;
        let mut page = [0u8; IDENTIFY_READ];
        fence(Ordering::Acquire);
        self.hw.load(DATA, &mut page);
        Ok(parse(&page))
    }

    /// Sends an admin command and waits for it: one in flight.
    fn admin_command(&mut self, entry: AdminEntry) -> Result<(), Error> {
        let permitted = permit(Submission::Admin(&entry), &self.context());
        self.admin_cid = self.admin_cid.wrapping_add(1);
        let cid = self.admin_cid;
        self.stage(true, permitted, &entry.bytes(cid))?;
        self.ring(true);
        let deadline = self.hw.now().saturating_add(PATIENCE_NS);
        let mut turn = 0;
        let done = loop {
            if let Some(done) = self.next_completion(true) {
                break done;
            }
            self.pause(deadline, turn)?;
            turn += 1;
        };
        self.acknowledge(true);
        if done.cid != cid {
            return Err(self.retire(Error::Unusable("it completed a command that was not asked")));
        }
        match done.status {
            0 => Ok(()),
            status => Err(Error::Status(status)),
        }
    }

    /// Sends one I/O command, with nothing else in flight, and waits for it.
    /// A Flush covers only writes completed before it is sent, so it must never
    /// be in flight beside one.
    fn io_command(&mut self, entry: IoEntry) -> Result<(), Error> {
        if self.gone {
            return Err(Error::Gone);
        }
        self.expect_idle()?;
        self.changing = entry.opcode() != crate::cmd::io::READ;
        let permitted = permit(Submission::Io(&entry), &self.context());
        let patience = if entry.opcode() == crate::cmd::io::FLUSH { FLUSH_PATIENCE_NS } else { PATIENCE_NS };
        let deadline = self.hw.now().saturating_add(patience);
        let cid = self.flight.take(0, deadline).ok_or(Error::Invalid)?;
        if let Err(why) = self.stage(false, permitted, &entry.bytes(cid)) {
            self.flight.free(cid);
            return Err(why);
        }
        self.ring(false);
        let mut failed = None;
        while !self.flight.is_empty() {
            self.reap(&mut failed)?;
        }
        failed.map_or(Ok(()), |f: BatchError| Err(f.why))
    }

    /// Retires a controller that holds a command where none may be in flight.
    /// No request ends with one, so this is a bug of this driver, never the
    /// drive's doing.
    fn expect_idle(&mut self) -> Result<(), Error> {
        if self.flight.is_empty() {
            return Ok(());
        }
        Err(self.retire(Error::Unusable("a command was still in flight between requests")))
    }

    fn context(&self) -> Context<'_> {
        Context { gate: self.gate.as_ref(), drive: self.drive.as_ref() }
    }

    fn doorbell(&self, queue: u16, completion: bool) -> usize {
        reg::DOORBELLS + (2 * usize::from(queue) + usize::from(completion)) * (4 << self.caps.stride)
    }

    fn queue(&mut self, admin: bool) -> &mut Queue {
        if admin { &mut self.admin } else { &mut self.io }
    }

    /// The one place a submission queue is written. `permitted` is the gate's
    /// answer for the entry in `bytes`. The controller does not look at it
    /// before `ring`.
    fn stage(&mut self, admin: bool, permitted: bool, bytes: &[u8; 64]) -> Result<(), Error> {
        if self.gone {
            return Err(Error::Gone);
        }
        if !permitted {
            return Err(Error::Refused);
        }
        let queue = self.queue(admin);
        let at = queue.sq + usize::from(queue.tail) * 64;
        queue.tail = (queue.tail + 1) % queue.entries;
        self.hw.store(at, bytes);
        Ok(())
    }

    /// Hands every staged entry to the controller.
    fn ring(&mut self, admin: bool) {
        let queue = self.queue(admin);
        let (number, tail) = (queue.number, queue.tail);
        fence(Ordering::SeqCst);
        self.hw.write32(self.doorbell(number, false), u32::from(tail));
    }

    /// Takes the next entry of the completion queue, if the controller has
    /// written one. `acknowledge` gives the entries taken back to it.
    fn next_completion(&mut self, admin: bool) -> Option<Completion> {
        let queue = self.queue(admin);
        let (at, phase) = (queue.cq + usize::from(queue.head) * 16, queue.phase);
        let mut entry = [0u8; 16];
        self.hw.load(at, &mut entry);
        if Completion::parse(&entry).phase != phase {
            return None;
        }
        // The rest of the entry, and the data, after the phase.
        fence(Ordering::Acquire);
        self.hw.load(at, &mut entry);
        let queue = self.queue(admin);
        queue.head = (queue.head + 1) % queue.entries;
        if queue.head == 0 {
            queue.phase = !phase;
        }
        Some(Completion::parse(&entry))
    }

    fn acknowledge(&mut self, admin: bool) {
        let queue = self.queue(admin);
        let (number, head) = (queue.number, queue.head);
        self.hw.write32(self.doorbell(number, true), u32::from(head));
    }

    /// Lets time pass while commands are out; retires on a fatal status or past
    /// `deadline`.
    fn pause(&mut self, deadline: u64, turn: u32) -> Result<(), Error> {
        if self.hw.read32(reg::CSTS) & CFS != 0 {
            return Err(self.retire(Error::Fatal));
        }
        if self.hw.now() >= deadline {
            return Err(self.retire(Error::Timeout));
        }
        self.hw.idle(deadline, turn);
        Ok(())
    }

    /// Waits for a completion of the I/O queue and takes all there are, in
    /// whatever order the controller finished them. A failed command goes into
    /// `failed` if it is of a lower extent than the one there. An error is
    /// a retired controller: every command in flight is lost with it.
    fn reap(&mut self, failed: &mut Option<BatchError>) -> Result<(), Error> {
        let mut turn = 0;
        loop {
            let mut some = false;
            while let Some(done) = self.next_completion(false) {
                some = true;
                // The queue head it reports is only checked to be one: nothing
                // here depends on it, and completions may be written in another
                // order than they were made.
                if done.sq_id != self.io.number || done.sq_head >= self.io.entries {
                    return Err(self.retire(Error::Unusable("a completion names a queue that does not exist")));
                }
                let Some(extent) = self.flight.free(done.cid) else {
                    return Err(self.retire(Error::Unusable("it completed a command that was not asked")));
                };
                self.doubts += u64::from(done.status != 0 && self.changing);
                if done.status != 0 && failed.is_none_or(|f| extent < f.extent) {
                    *failed = Some(BatchError { extent, why: Error::Status(done.status) });
                }
            }
            if some {
                self.acknowledge(false);
            }
            let Some(deadline) = self.flight.earliest() else {
                return Ok(());
            };
            if some {
                // Others completing do not excuse one that is overdue.
                if self.hw.now() >= deadline {
                    return Err(self.retire(Error::Timeout));
                }
                return Ok(());
            }
            self.pause(deadline, turn)?;
            turn += 1;
        }
    }

    /// No further command is sent, and the controller is disabled, so that
    /// one still in flight cannot reach memory a later client is given. It
    /// returns only once the controller reports `CSTS.RDY` = 0 (within
    /// `CAP.TO`, at most [`RETIRE_PATIENCE_MAX_NS`]), and then it returns `why`.
    /// If `RDY` does not drop it returns [`Error::Stuck`] instead: the
    /// controller may still master memory, and the caller ends the program.
    fn retire(&mut self, why: Error) -> Error {
        self.gone = true;
        self.doubts += u64::from(self.changing && !self.flight.is_empty());
        self.flight.clear();
        self.hw.write32(reg::CC, CC_SIZES);
        let patience = self.caps.timeout_ns.min(RETIRE_PATIENCE_MAX_NS);
        match wait_ready(&mut self.hw, false, patience, false) {
            Ok(()) => why,
            Err(_) => Error::Stuck,
        }
    }

    /// Whether an extent can be sent at all: `Invalid` if it is not whole blocks
    /// in a page-aligned buffer, `Refused` if it is not on the drive.
    fn admit(drive: &Drive, extent: &Extent) -> Result<(), Error> {
        let block = u64::from(drive.block_bytes);
        let Extent { lba, bytes, buffer } = *extent;
        if bytes == 0 || bytes % block != 0 || bytes > MOST {
            return Err(Error::Invalid);
        }
        if buffer % PAGE as u64 != 0 || buffer.checked_add(bytes).is_none() {
            return Err(Error::Invalid);
        }
        let end = lba.checked_add(bytes / block).ok_or(Error::Invalid)?;
        if end <= drive.blocks { Ok(()) } else { Err(Error::Refused) }
    }

    /// Splits the extents into commands of at most `MDTS` and has up to `depth`
    /// of them in flight. Every extent is admitted before a command is sent,
    /// nothing is sent after a failure, and the answer is given only when no
    /// command is in flight or the controller is retired: until then the device
    /// may use the buffers.
    ///
    /// The answer is how many extents were done, from the first: all, unless the
    /// call had taken `VECTOR_BUDGET_NS` already. Then no further extent is begun,
    /// and nothing of the rest was sent.
    fn transfer(
        &mut self,
        extents: &[Extent],
        depth: usize,
        entry: fn(u32, u64, u32, u64, u64) -> IoEntry,
    ) -> Result<usize, BatchError> {
        let at = |extent: usize| move |why: Error| BatchError { extent, why };
        if self.gone {
            return Err(at(0)(Error::Gone));
        }
        self.expect_idle().map_err(at(0))?;
        let drive = self.drive.ok_or(at(0)(Error::Invalid))?;
        for (i, extent) in extents.iter().enumerate() {
            Self::admit(&drive, extent).map_err(at(i))?;
        }
        let depth = depth.clamp(1, self.depth());
        // All the commands of one call share a budget, so a drive with a small
        // MDTS cannot hold the call past what its client waits.
        let began = self.hw.now();
        let budget_ends = began.saturating_add(nacre_blk::NVME_TRANSFER_BUDGET_NS);
        let begins_until = began.saturating_add(nacre_blk::VECTOR_BUDGET_NS);
        let mut wanted = extents.len();
        // The next command is of extent `next`, `done` bytes in.
        let (mut next, mut done) = (0, 0);
        let mut failed: Option<BatchError> = None;
        loop {
            // A wave: as many as there is room for, then one doorbell.
            let (tail, start, mut staged) = (self.io.tail, next, [None; SLOTS]);
            let mut count = 0;
            while failed.is_none() && next < wanted && self.flight.len() < depth {
                let now = self.hw.now();
                if next > 0 && done == 0 && now > begins_until {
                    wanted = next;
                    break;
                }
                if now >= budget_ends {
                    let first = self.flight.first_extent().unwrap_or(next);
                    return Err(at(first)(self.retire(Error::Timeout)));
                }
                let deadline = now.saturating_add(PATIENCE_NS).min(budget_ends);
                let extent = extents[next];
                let part = (extent.bytes - done).min(self.max_transfer);
                let Some(cid) = self.flight.take(next, deadline) else { break };
                staged[count] = Some(cid);
                count += 1;
                if let Err(why) = self.stage_part(&drive, &extent, done, part, cid, entry) {
                    // The doorbell was not rung, so the controller has seen
                    // nothing of this wave: it is taken back whole, and the
                    // first extent not done is the one the wave began in.
                    self.io.tail = tail;
                    for cid in staged.iter().take(count).flatten() {
                        self.flight.free(*cid);
                    }
                    failed = Some(at(start)(why));
                    count = 0;
                    break;
                }
                done += part;
                if done == extent.bytes {
                    (next, done) = (next + 1, 0);
                }
            }
            if count != 0 {
                self.ring(false);
            }
            let Some(first) = self.flight.first_extent() else {
                return failed.map_or(Ok(wanted), Err);
            };
            self.reap(&mut failed).map_err(at(first))?;
        }
    }

    /// Stages the command for `part` bytes of `extent`, `done` bytes in, with
    /// its page list in the page of its own slot.
    fn stage_part(
        &mut self,
        drive: &Drive,
        extent: &Extent,
        done: u64,
        part: u64,
        cid: u16,
        entry: fn(u32, u64, u32, u64, u64) -> IoEntry,
    ) -> Result<(), Error> {
        let block = u64::from(drive.block_bytes);
        let (list, buffer) = (LISTS + slot_of(cid) * PAGE, extent.buffer + done);
        let pages = prps(buffer, part, self.iova + list as u64).ok_or(Error::Invalid)?;
        for i in 0..pages.listed {
            let page = buffer + (i as u64 + 1) * PAGE as u64;
            self.hw.store(list + i * 8, &page.to_le_bytes());
        }
        let command = entry(drive.nsid, extent.lba + done / block, (part / block) as u32, pages.first, pages.second);
        let permitted = permit(Submission::Io(&command), &self.context());
        self.stage(false, permitted, &command.bytes(cid))
    }

    /// Reads `bytes` bytes from block `lba` into the buffer.
    pub fn read(&mut self, lba: u64, bytes: u64, buffer: u64) -> Result<(), Error> {
        self.changing = false;
        self.transfer(&[Extent { lba, bytes, buffer }], 1, IoEntry::read).map(drop).map_err(|e| e.why)
    }

    /// Reads every extent, with at most `depth` commands in flight (1 to
    /// [`DEPTH_MAX`]; the drive's queue may allow fewer). Extents that share a
    /// byte of the buffer are `Invalid`: the drive writes them in any order.
    /// The answer is how many were done, from the first (see `transfer`).
    pub fn read_many(&mut self, extents: &[Extent], depth: usize) -> Result<usize, BatchError> {
        for (i, a) in extents.iter().enumerate() {
            let shares = |b: &Extent| a.buffer < b.buffer.saturating_add(b.bytes) && b.buffer < a.buffer.saturating_add(a.bytes);
            if extents[..i].iter().any(shares) {
                return Err(BatchError { extent: i, why: Error::Invalid });
            }
        }
        self.changing = false;
        self.transfer(extents, depth, IoEntry::read)
    }

    /// Writes `bytes` bytes to block `lba` from the buffer. The gate judges
    /// the whole request before any part of it is sent. Only the write build
    /// has this.
    #[cfg(feature = "write")]
    pub fn write(&mut self, lba: u64, bytes: u64, buffer: u64) -> Result<(), Error> {
        let drive = self.drive.ok_or(Error::Invalid)?;
        let block = u64::from(drive.block_bytes);
        if bytes % block != 0 {
            return Err(Error::Invalid);
        }
        if !self.gate.is_some_and(|gate| gate.matches(&drive) && gate.covers(lba, bytes / block)) {
            return Err(Error::Refused);
        }
        self.changing = true;
        self.transfer(&[Extent { lba, bytes, buffer }], 1, IoEntry::write).map(drop).map_err(|e| e.why)
    }

    /// Writes every extent, with at most `depth` commands in flight, in no
    /// order. The gate judges every extent whole before a command is sent.
    /// Extents that share a block are `Invalid`: nobody could say which of them
    /// the drive would keep. The answer is how many were done, from the first
    /// (see `transfer`), and none is durable before a [`Self::flush`]. After a
    /// failure those above the extent it names may have been written too. Only
    /// the write build has this.
    #[cfg(feature = "write")]
    pub fn write_many(&mut self, extents: &[Extent], depth: usize) -> Result<usize, BatchError> {
        let at = |extent: usize, why: Error| BatchError { extent, why };
        let drive = self.drive.ok_or(at(0, Error::Invalid))?;
        let block = u64::from(drive.block_bytes);
        for (i, a) in extents.iter().enumerate() {
            // Whole blocks or not is `admit`'s to say, before anything is sent.
            if !self.gate.is_some_and(|gate| gate.matches(&drive) && gate.covers(a.lba, a.bytes / block)) {
                return Err(at(i, Error::Refused));
            }
            // The gate covers both, so neither end overflows.
            let shares = |b: &Extent| a.lba < b.lba + b.bytes / block && b.lba < a.lba + a.bytes / block;
            if extents[..i].iter().any(shares) {
                return Err(at(i, Error::Invalid));
            }
        }
        self.changing = true;
        self.transfer(extents, depth, IoEntry::write)
    }

    /// The most commands `read_many` and `write_many` have in flight here.
    pub fn depth(&self) -> usize {
        DEPTH_MAX.min(usize::from(self.io.entries) - 1)
    }

    /// Whether the drive was ever given a Write or a Flush that it did not report as
    /// done: with whatever status it failed, or because it was retired under it. What
    /// is on the drive is then in doubt for good, as a later Flush that succeeds does
    /// not say that what came before the failure landed. A command that the gate or
    /// this driver refused counts for nothing.
    pub fn in_doubt(&self) -> bool {
        self.doubts > 0
    }

    /// How often [`Self::in_doubt`] came to be so, or would have again: a call
    /// that moves it had a Write or a Flush that got to the drive and failed.
    pub fn doubts(&self) -> u64 {
        self.doubts
    }

    /// Makes completed writes durable.
    pub fn flush(&mut self) -> Result<(), Error> {
        let drive = self.drive.ok_or(Error::Invalid)?;
        self.io_command(IoEntry::flush(drive.nsid))
    }

    /// Gives up the write gate: no Write is admitted from here on, whatever
    /// the build names. The driver does this when the drive's partition table
    /// does not agree with the window ([`crate::guard`]). A command that was sent
    /// cannot be called back, so none may be in flight; none ever is between
    /// calls, and a driver that finds one ends itself.
    pub fn withdraw_gate(&mut self) {
        assert!(self.flight.is_empty(), "the gate was withdrawn with a command in flight");
        self.gate = None;
    }

    /// Whether this controller can still write at all: it holds a gate.
    pub fn has_gate(&self) -> bool {
        self.gate.is_some()
    }

    /// Ends the session the way a drive wants it ended: flushes, asks for a
    /// normal shutdown (`CC.SHN` = 01b) and waits for it to be reported done
    /// (`CSTS.SHST` = 10b). After this, power may be removed. No command is
    /// sent afterwards.
    pub fn shutdown(&mut self) -> Result<(), Error> {
        self.flush()?;
        let config = self.hw.read32(reg::CC);
        self.hw.write32(reg::CC, (config & !(3 << 14)) | CC_SHN_NORMAL);
        let deadline = self.hw.now().saturating_add(SHUTDOWN_PATIENCE_NS);
        let mut turn = 0;
        loop {
            let status = self.hw.read32(reg::CSTS);
            if status == u32::MAX {
                return Err(self.retire(Error::Unusable("its registers read all ones")));
            }
            if status & SHST_MASK == SHST_COMPLETE {
                self.gone = true;
                return Ok(());
            }
            if self.hw.now() >= deadline {
                return Err(self.retire(Error::Timeout));
            }
            self.hw.idle(deadline, turn);
            turn += 1;
        }
    }

    /// The machine, for a test to look at.
    #[cfg(test)]
    pub fn hw(&mut self) -> &mut H {
        &mut self.hw
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::fake::{Fake, Fault, Random};

    /// The clients' waits stay strictly longer than every wait this driver makes
    /// (a Flush between the old 15 s and 30 s used to fail the pool while the
    /// driver still waited).
    #[test]
    fn clients_outwait_the_driver() {
        assert!(nacre_blk::DRIVER_CALL_WAIT_NS > FLUSH_PATIENCE_NS);
        assert!(nacre_blk::DRIVER_CALL_WAIT_NS > PATIENCE_NS);
        assert!(nacre_blk::DRIVER_CALL_WAIT_NS > SHUTDOWN_PATIENCE_NS);
        // `shutdown` flushes, then waits for the drive: both in one call.
        assert!(nacre_blk::DRIVER_CALL_WAIT_NS > FLUSH_PATIENCE_NS + SHUTDOWN_PATIENCE_NS);
        // And every one of them with a retire after it (which waits for RDY = 0).
        let retire = RETIRE_PATIENCE_MAX_NS;
        assert!(nacre_blk::DRIVER_CALL_WAIT_NS > FLUSH_PATIENCE_NS + retire);
        assert!(nacre_blk::DRIVER_CALL_WAIT_NS > nacre_blk::NVME_TRANSFER_BUDGET_NS + PATIENCE_NS + retire);
        assert!(nacre_blk::DRIVER_CALL_WAIT_NS > FLUSH_PATIENCE_NS + SHUTDOWN_PATIENCE_NS + retire);
        assert!(nacre_blk::STORE_CALL_WAIT_NS > nacre_blk::DRIVER_CALL_WAIT_NS);
    }

    const IOVA: u64 = 0x1000_0000;
    const BUFFER: u64 = 0x2000_0000;

    fn start(fake: Fake, gate: Option<Gate>) -> Result<(Controller<Fake>, Namespace), Error> {
        let mut fake = fake;
        let cold = disable(&mut fake)?;
        Controller::start(fake, cold, IOVA, gate)
    }

    fn gate() -> Gate {
        let mut serial = [b' '; 20];
        serial[..4].copy_from_slice(b"FAKE");
        Gate { serial, nsid: 1, block_bytes: 512, first: 100, count: 50 }
    }

    #[test]
    fn brings_up_an_enabled_controller() {
        let mut fake = Fake::new();
        fake.cc = CC_EN;
        fake.csts = RDY;
        let (mut c, space) = start(fake, None).unwrap();
        assert_eq!(space.drive.blocks, 4096);
        assert_eq!(space.drive.block_bytes, 512);
        assert_eq!(space.max_transfer, 4096 << 3);
        assert_eq!(&space.controller.serial[..4], b"FAKE");
        assert_eq!(c.hw().admin_opcodes, [0x06, 0x06, 0x06, 0x09, 0x05, 0x01]);
        assert!(c.hw().disabled_before_queues);
    }

    #[test]
    fn reads_wrap_the_queues_and_split_at_mdts() {
        let (mut c, _) = start(Fake::new(), None).unwrap();
        for _ in 0..40 {
            c.read(5, 512, BUFFER).unwrap();
        }
        c.hw().io.clear();
        c.read(0, 100 * 512, BUFFER).unwrap();
        // 8 pages a command: 64 blocks, then 36.
        assert_eq!(c.hw().io, [(2, 0, 64), (2, 64, 36)]);
        assert_eq!(c.hw().list, (1..5).map(|i| BUFFER + 0x8000 + i * 4096).collect_in());
    }

    trait CollectIn {
        fn collect_in(self) -> [u64; 4];
    }

    impl<I: Iterator<Item = u64>> CollectIn for I {
        fn collect_in(mut self) -> [u64; 4] {
            core::array::from_fn(|_| self.next().unwrap())
        }
    }

    /// `count` extents of `pages` pages each, apart on the drive and in memory.
    fn spread(count: usize, pages: u64) -> std::vec::Vec<Extent> {
        let bytes = pages * PAGE as u64;
        (0..count as u64).map(|i| Extent { lba: i * 8 * pages, bytes, buffer: BUFFER + i * bytes }).collect()
    }

    fn deep(seed: u64) -> Controller<Fake> {
        let (mut c, _) = start(Fake::new(), None).unwrap();
        c.hw().reorder = Some(Random::new(seed));
        c
    }

    #[test]
    fn many_reads_complete_in_any_order_through_the_wrapping_queue() {
        for seed in 1..60 {
            let mut c = deep(seed);
            // 1 to 12 pages: no list, a second pointer, lists, and MDTS splits.
            for round in 0..12 {
                let extents = spread(40, round % 12 + 1);
                let from = c.hw().io.len();
                c.read_many(&extents, DEPTH_MAX).unwrap();
                // Each page of each extent once, from the right block, by
                // lists read as late as the completion.
                let mut moved = std::vec::Vec::new();
                for n in from..c.hw().io.len() {
                    let (op, lba, count) = c.hw().io[n];
                    assert_eq!(op, 2);
                    let pages = c.hw().pages[n].clone();
                    assert_eq!(pages.len(), count as usize / 8);
                    moved.extend(pages.iter().enumerate().map(|(i, &page)| (lba + i as u64 * 8, page)));
                }
                let wanted: std::vec::Vec<_> = extents
                    .iter()
                    .flat_map(|e| (0..e.bytes / 4096).map(|i| (e.lba + i * 8, e.buffer + i * 4096)))
                    .collect();
                assert_eq!(moved, wanted);
            }
            assert_eq!(c.hw().deepest, DEPTH_MAX);
            assert!(!c.hw().completed.is_sorted(), "nothing was reordered");
        }
    }

    #[test]
    fn the_depth_asked_for_is_the_most_in_flight_and_a_wave_has_one_doorbell() {
        for depth in [0, 1, 2, 5, 16, 100] {
            let mut c = deep(7);
            c.read_many(&spread(30, 1), depth).unwrap();
            let most = depth.clamp(1, DEPTH_MAX);
            assert_eq!(c.hw().deepest, most);
            assert_eq!(c.hw().tails[0], most as u32);
            assert!(c.hw().tails.len() <= 30);
        }
        // No extents, no command.
        let mut c = deep(7);
        assert_eq!(c.read_many(&[], 4), Ok(0));
        assert!(c.hw().tails.is_empty());
    }

    #[test]
    fn every_wave_has_one_doorbell() {
        // In order and at once: each wave is done when the next is made.
        let (mut c, _) = start(Fake::new(), None).unwrap();
        c.read_many(&spread(40, 1), 8).unwrap();
        assert_eq!(c.hw().tails, [8, 16, 24, 0, 8]);
    }

    #[test]
    fn queues_of_any_size_wrap_without_overflow() {
        for mqes in [1u32, 2, 3, 4, 7, 14, 15, 16, 17, 30, 31, 63, 65535] {
            for seed in 1..15 {
                for reorder in [false, true] {
                    let mut fake = Fake::new();
                    fake.mqes = mqes;
                    let (mut c, _) = start(fake, None).unwrap();
                    if reorder {
                        c.hw().reorder = Some(Random::new(seed));
                    }
                    for _ in 0..6 {
                        c.read_many(&spread(40, 9), DEPTH_MAX).unwrap();
                        c.read(0, 512, BUFFER).unwrap();
                        c.flush().unwrap();
                    }
                    if reorder {
                        assert_eq!(c.hw().deepest, DEPTH_MAX.min(mqes as usize));
                    }
                    let entries = (mqes + 1).min(IO_ENTRIES);
                    assert!(c.hw().tails.iter().all(|&tail| tail < entries));
                    assert_eq!(c.hw().completed.len(), c.hw().io.len());
                }
            }
        }
    }

    /// Commands that go on completing do not excuse the one that never does.
    #[test]
    fn an_overdue_command_ends_a_call_that_is_still_moving() {
        let (mut c, _) = start(Fake::new(), None).unwrap();
        c.hw().command_ns = 100_000_000;
        c.hw().fault = Some((3, Fault::Drop));
        let failed = c.read_many(&spread(400, 1), 8).unwrap_err();
        assert_eq!(failed, BatchError { extent: 3, why: Error::Timeout });
        // Five seconds of commands, not the thirty of the call's budget.
        assert!(c.hw().io.len() < 70, "{} sent", c.hw().io.len());
    }

    /// Past the time of a vectored call no further extent is begun: what was begun
    /// is finished, the controller goes on, and the rest can be asked for.
    #[test]
    fn a_long_call_stops_between_extents_and_the_rest_follows() {
        for depth in [1, 3, DEPTH_MAX] {
            // In order: at random one of them could be passed over for five seconds.
            let (mut c, _) = start(Fake::new(), None).unwrap();
            c.hw().command_ns = 300_000_000;
            // Two commands to an extent.
            let extents = spread(40, 9);
            let (mut from, mut calls) = (0, 0);
            while from < extents.len() {
                let began = c.hw().now();
                let done = c.read_many(&extents[from..], depth).unwrap();
                assert!(done > 0);
                assert_eq!(c.hw().completed.len(), c.hw().io.len());
                (from, calls) = (from + done, calls + 1);
                assert_eq!(c.hw().io.len(), 2 * from, "half an extent was sent, or more than was said");
                let took = c.hw().now() - began;
                assert!(from == extents.len() || took > nacre_blk::VECTOR_BUDGET_NS, "{took}");
                assert!(took < nacre_blk::VECTOR_BUDGET_NS + PATIENCE_NS, "{took}");
            }
            assert!(calls >= 3, "{calls}");
            let sent: std::vec::Vec<_> = c.hw().io.iter().map(|io| io.1).collect();
            let all: std::vec::Vec<_> = extents.iter().flat_map(|e| [e.lba, e.lba + 64]).collect();
            assert_eq!(sent, all);
        }
        // The first is begun even if the time went before it could be, or the
        // client would ask for the same again.
        let (mut c, _) = start(Fake::new(), None).unwrap();
        c.hw().tick = 6_000_000_000;
        assert_eq!(c.read_many(&spread(3, 1), 1), Ok(1));
        assert_eq!(c.hw().io.len(), 1);
    }

    #[test]
    fn a_completion_nobody_asked_for_retires_at_depth() {
        let (twice, other) = (Fault::Twice, Fault::Id(0x7773));
        for fault in [twice, other, Fault::Queue(0), Fault::Queue(2), Fault::Head(32)] {
            for seed in 1..40 {
                let mut c = deep(seed);
                c.hw().slow_disable = 3;
                c.hw().fault = Some((9, fault));
                let result = c.read_many(&spread(40, 3), DEPTH_MAX);
                assert!(matches!(result, Err(BatchError { why: Error::Unusable(_), .. })), "{fault:?} {result:?}");
                // Told to stop, and seen to have stopped, before the answer.
                assert_eq!((c.hw().cc & CC_EN, c.hw().csts & RDY), (0, 0));
                let sent = c.hw().io.len();
                assert_eq!(c.read(0, 512, BUFFER), Err(Error::Gone));
                assert_eq!(c.read_many(&spread(2, 1), 2).unwrap_err().why, Error::Gone);
                assert_eq!(c.hw().io.len(), sent);
            }
        }
    }

    #[test]
    fn one_lost_command_retires_the_controller_while_others_complete() {
        for seed in 1..40 {
            let mut c = deep(seed);
            c.hw().fault = Some((3, Fault::Drop));
            let from = c.hw().now();
            let failed = c.read_many(&spread(64, 3), DEPTH_MAX).unwrap_err();
            assert_eq!(failed, BatchError { extent: 3, why: Error::Timeout });
            let waited = c.hw().now() - from;
            assert!((PATIENCE_NS..PATIENCE_NS + 3_000_000_000).contains(&waited), "{waited}");
            assert_eq!(c.hw().csts & RDY, 0);
            assert!(c.flight.is_empty());
        }
        let mut c = deep(1);
        c.hw().fault = Some((3, Fault::Drop));
        c.hw().never_disables = true;
        assert_eq!(c.read_many(&spread(20, 1), 8).unwrap_err().why, Error::Stuck);
    }

    #[test]
    fn a_failed_command_stops_the_posting_and_the_rest_is_waited_for() {
        for seed in 1..40 {
            let mut c = deep(seed);
            c.hw().fault = Some((5, Fault::Status(0x281)));
            let failed = c.read_many(&spread(64, 1), 8).unwrap_err();
            assert_eq!(failed, BatchError { extent: 5, why: Error::Status(0x281) });
            // Every command sent was completed, those below it among them.
            let (sent, done) = (c.hw().io.len(), c.hw().completed.len());
            assert_eq!(sent, done);
            assert!(sent < 64);
            // The controller goes on.
            c.hw().fault = None;
            c.read_many(&spread(20, 1), 8).unwrap();
        }
        // All fail: the lowest extent is the one named, whatever came first.
        for seed in 1..40 {
            let mut c = deep(seed);
            c.hw().status = 2;
            assert_eq!(c.read_many(&spread(16, 1), 16).unwrap_err().extent, 0);
        }
    }

    #[test]
    fn a_bad_extent_anywhere_sends_nothing() {
        let good = spread(20, 2);
        let bad = [
            (Extent { lba: 4095, ..good[7] }, Error::Refused),
            (Extent { lba: u64::MAX, ..good[7] }, Error::Invalid),
            (Extent { bytes: 0, ..good[7] }, Error::Invalid),
            (Extent { bytes: 700, ..good[7] }, Error::Invalid),
            (Extent { bytes: MOST + 4096, buffer: 0x4000_0000, ..good[7] }, Error::Invalid),
            (Extent { buffer: BUFFER + 0x100_0200, ..good[7] }, Error::Invalid),
            (Extent { buffer: good[6].buffer + 4096, ..good[7] }, Error::Invalid),
        ];
        for (extent, why) in bad {
            let mut c = deep(3);
            let mut extents = good.clone();
            extents[7] = extent;
            assert_eq!(c.read_many(&extents, 16), Err(BatchError { extent: 7, why }));
            assert!(c.hw().tails.is_empty() && c.hw().io.is_empty());
            c.read_many(&good, 16).unwrap();
        }
    }

    /// Admission and the gate agree, so this cannot happen from outside; if
    /// they ever did not, nothing of the wave would be sent.
    #[test]
    fn an_entry_the_gate_refuses_takes_its_whole_wave_back() {
        fn odd(nsid: u32, lba: u64, count: u32, a: u64, b: u64) -> IoEntry {
            if lba == 5 * 8 { IoEntry::new(0x08, nsid) } else { IoEntry::read(nsid, lba, count, a, b) }
        }
        let mut c = deep(3);
        c.read(0, 512, BUFFER).unwrap();
        let tails = c.hw().tails.clone();
        // Extents 0 to 4 were taken back with it, so none of them was done.
        let refused = |extent| Err(BatchError { extent, why: Error::Refused });
        assert_eq!(c.transfer(&spread(20, 1), 16, odd), refused(0));
        assert_eq!(c.hw().tails, tails);
        // In a later wave: what was sent before is waited for.
        c.hw().reorder = None;
        assert_eq!(c.transfer(&spread(20, 1), 4, odd), refused(4));
        assert_eq!(c.hw().io.len(), 1 + 4);
        assert_eq!(c.hw().completed.len(), 1 + 4);
        c.read_many(&spread(20, 1), 16).unwrap();
        assert!(c.hw().io.iter().all(|io| io.0 == 2));
    }

    #[test]
    fn nothing_is_sent_beside_a_command_left_in_flight() {
        let mut c = deep(1);
        c.flight.take(0, u64::MAX).unwrap();
        assert!(matches!(c.flush(), Err(Error::Unusable(_))));
        assert!(c.hw().io.is_empty());
        assert_eq!(c.hw().cc & CC_EN, 0);
        let mut c = deep(1);
        c.flight.take(0, u64::MAX).unwrap();
        assert!(matches!(c.read_many(&spread(2, 1), 2).unwrap_err().why, Error::Unusable(_)));
        assert!(c.hw().io.is_empty());
    }

    #[test]
    fn a_silent_drive_holds_a_deep_call_to_the_same_wait() {
        let mut c = deep(1);
        c.hw().silent = true;
        let from = c.hw().now();
        assert_eq!(c.read_many(&spread(64, 8), 16).unwrap_err(), BatchError { extent: 0, why: Error::Timeout });
        let waited = c.hw().now() - from;
        assert!((PATIENCE_NS..PATIENCE_NS + 2_000_000_000).contains(&waited), "{waited}");
    }

    #[test]
    fn timeouts_and_fatal_status_retire() {
        let mut stuck = Fake::new();
        stuck.never_ready = true;
        assert_eq!(start(stuck, None).err(), Some(Error::Timeout));
        let mut fatal = Fake::new();
        fatal.fatal_on_enable = true;
        assert_eq!(start(fatal, None).err(), Some(Error::Fatal));
        let (mut c, _) = start(Fake::new(), None).unwrap();
        c.hw().silent = true;
        assert_eq!(c.read(0, 512, BUFFER), Err(Error::Timeout));
        assert_eq!(c.hw().cc & CC_EN, 0);
        assert_eq!(c.read(0, 512, BUFFER), Err(Error::Gone));
        assert_eq!(c.flush(), Err(Error::Gone));
    }

    #[test]
    fn a_retire_waits_for_ready_to_drop_before_it_answers() {
        for slow in [0, 1, 7, 9] {
            let (mut c, _) = start(Fake::new(), None).unwrap();
            c.hw().silent = true;
            c.hw().slow_disable = slow;
            let from = c.hw().now();
            // The answer is the cause, never before RDY = 0.
            assert_eq!(c.read(0, 512, BUFFER), Err(Error::Timeout));
            assert_eq!(c.hw().csts & RDY, 0, "answered with RDY still 1 (slow {slow})");
            assert_eq!(c.hw().cc & CC_EN, 0);
            assert!(c.hw().now() - from < PATIENCE_NS + 2_000_000_000);
            assert_eq!(c.read(0, 512, BUFFER), Err(Error::Gone));
        }
        // A fatal status and a protocol error wait the same way.
        let (mut c, _) = start(Fake::new(), None).unwrap();
        c.hw().silent = true;
        c.hw().csts |= CFS;
        c.hw().slow_disable = 5;
        assert_eq!(c.read(0, 512, BUFFER), Err(Error::Fatal));
        assert_eq!(c.hw().csts & RDY, 0);
    }

    #[test]
    fn a_controller_that_does_not_stop_is_stuck_not_retired() {
        let (mut c, _) = start(Fake::new(), None).unwrap();
        c.hw().silent = true;
        c.hw().never_disables = true;
        let from = c.hw().now();
        // Neither a timeout nor "retired": the driver must end itself.
        assert_eq!(c.read(0, 512, BUFFER), Err(Error::Stuck));
        // It waited for CAP.TO (the fake says 1 s) and not past it by much.
        let waited = c.hw().now() - from;
        assert!(waited >= PATIENCE_NS + 1_000_000_000 && waited <= PATIENCE_NS + 3_000_000_000, "{waited}");
        assert_eq!(c.hw().csts & RDY, RDY);
        // A flush and a shutdown that go wrong end the same way.
        let (mut c, _) = start(Fake::new(), None).unwrap();
        c.hw().silent = true;
        c.hw().never_disables = true;
        assert_eq!(c.flush(), Err(Error::Stuck));
        let (mut c, _) = start(Fake::new(), None).unwrap();
        c.hw().shutdown_stuck = true;
        c.hw().never_disables = true;
        assert_eq!(c.shutdown(), Err(Error::Stuck));
    }

    #[test]
    fn shutdown_still_flushes_and_reports_done() {
        // The normal path never clears EN, so the retire wait is not in it.
        let (mut c, _) = start(Fake::new(), None).unwrap();
        c.shutdown().unwrap();
        assert_eq!(c.hw().shutdowns, 1);
        assert_eq!(c.hw().io.last().map(|e| e.0), Some(0));
        assert_eq!(c.read(0, 512, BUFFER), Err(Error::Gone));
        // A shutdown that the drive does not report is a timeout, answered
        // after RDY has dropped.
        let (mut c, _) = start(Fake::new(), None).unwrap();
        c.hw().shutdown_stuck = true;
        c.hw().slow_disable = 4;
        assert_eq!(c.shutdown(), Err(Error::Timeout));
        assert_eq!(c.hw().csts & RDY, 0);
    }

    #[test]
    fn only_stuck_has_no_reason() {
        assert_eq!(Error::Stuck.reason("x"), None);
        for why in [Error::Timeout, Error::Fatal, Error::Gone, Error::Invalid, Error::Refused, Error::Status(2), Error::Unusable("u")] {
            assert_eq!(why.reason("x"), Some("x"));
        }
    }

    #[test]
    fn a_failed_command_is_reported_and_the_queue_goes_on() {
        let (mut c, _) = start(Fake::new(), None).unwrap();
        c.hw().status = 0x281;
        assert_eq!(c.read(0, 512, BUFFER), Err(Error::Status(0x281)));
        assert_eq!(Completion::status_type(0x281), 2);
        c.hw().status = 0;
        assert_eq!(c.read(0, 512, BUFFER), Ok(()));
        assert_eq!(c.read(4096, 512, BUFFER), Err(Error::Refused));
    }

    #[test]
    fn the_queue_sends_nothing_the_gate_refuses() {
        let (mut c, _) = start(Fake::new(), Some(gate())).unwrap();
        c.hw().io.clear();
        let entry = IoEntry::new(0x08, 1);
        assert_eq!(c.io_command(entry), Err(Error::Refused));
        let format = AdminEntry::new(0x80, 1);
        assert_eq!(c.admin_command(format), Err(Error::Refused));
        assert!(c.hw().io.is_empty());
        assert_eq!(c.hw().admin_opcodes.len(), 6);
    }

    #[cfg(feature = "write")]
    #[test]
    fn writes_only_inside_the_gate() {
        let (mut c, _) = start(Fake::new(), Some(gate())).unwrap();
        c.hw().io.clear();
        c.write(100, 512, BUFFER).unwrap();
        c.flush().unwrap();
        assert_eq!(c.write(99, 1024, BUFFER), Err(Error::Refused));
        // Longer than one command, and only its end is outside: nothing goes.
        assert_eq!(c.write(100, 100 * 512, BUFFER), Err(Error::Refused));
        assert_eq!(c.hw().io, [(1, 100, 1), (0, 0, 1)]);
        let (mut c, _) = start(Fake::new(), None).unwrap();
        c.hw().io.clear();
        assert_eq!(c.write(100, 512, BUFFER), Err(Error::Refused));
        assert!(c.hw().io.is_empty());
    }

    /// A window of 3,000 blocks, for calls of many extents.
    #[cfg(feature = "write")]
    fn deep_writer(seed: u64) -> Controller<Fake> {
        let (mut c, _) = start(Fake::new(), Some(Gate { count: 3000, ..gate() })).unwrap();
        c.hw().reorder = Some(Random::new(seed));
        c
    }

    /// `spread`, inside that window.
    #[cfg(feature = "write")]
    fn spread_inside(count: usize, pages: u64) -> std::vec::Vec<Extent> {
        spread(count, pages).into_iter().map(|e| Extent { lba: 100 + e.lba, ..e }).collect()
    }

    #[cfg(feature = "write")]
    #[test]
    fn many_writes_go_out_whole_in_any_order_and_a_flush_follows_them_all() {
        for seed in 1..60 {
            let mut c = deep_writer(seed);
            let mut expected = std::vec::Vec::new();
            for (count, pages) in [(40, 1), (16, 9), (1, 20), (30, 3)] {
                let extents = spread_inside(count, pages);
                assert_eq!(c.write_many(&extents, DEPTH_MAX), Ok(count));
                // Nothing is left when the answer is given: the fake fails on a
                // Flush beside another command.
                assert_eq!(c.hw().completed.len(), c.hw().io.len());
                c.flush().unwrap();
                for e in &extents {
                    // Eight pages to a command.
                    for done in (0..pages).step_by(8) {
                        let part = (pages - done).min(8);
                        let list: std::vec::Vec<u64> = (0..part).map(|i| e.buffer + (done + i) * 4096).collect();
                        expected.push(((1, e.lba + done * 8, part as u32 * 8), Some(list)));
                    }
                }
                expected.push(((0, 0, 1), None));
            }
            let (io, pages) = (c.hw().io.clone(), c.hw().pages.clone());
            assert_eq!(io.len(), expected.len());
            for ((got, list), (want, pages)) in io.iter().zip(&pages).zip(&expected) {
                assert_eq!(got, want);
                assert!(pages.as_ref().is_none_or(|pages| pages == list));
            }
            assert_eq!(c.hw().deepest, DEPTH_MAX);
        }
        for depth in 1..DEPTH_MAX {
            let mut c = deep_writer(depth as u64);
            c.write_many(&spread_inside(40, 1), depth).unwrap();
            assert!(c.hw().deepest <= depth);
        }
    }

    #[cfg(feature = "write")]
    #[test]
    fn one_write_the_gate_does_not_cover_sends_none_of_the_call() {
        let good = spread_inside(20, 2);
        for at in [0, 7, 19] {
            let bad = [
                // Before the window, over its start and its end, after it, off the drive.
                (Extent { lba: 0, ..good[at] }, Error::Refused),
                (Extent { lba: 99, ..good[at] }, Error::Refused),
                (Extent { lba: 3085, ..good[at] }, Error::Refused),
                (Extent { lba: 3100, ..good[at] }, Error::Refused),
                (Extent { lba: u64::MAX - 3, ..good[at] }, Error::Refused),
                (Extent { bytes: u64::MAX - 511, ..good[at] }, Error::Refused),
                (Extent { bytes: 0, ..good[at] }, Error::Refused),
                (Extent { bytes: 700, ..good[at] }, Error::Invalid),
                (Extent { buffer: BUFFER + 0x100_0200, ..good[at] }, Error::Invalid),
            ];
            for (extent, why) in bad {
                let mut c = deep_writer(3);
                let mut extents = good.clone();
                extents[at] = extent;
                assert_eq!(c.write_many(&extents, 16), Err(BatchError { extent: at, why }), "{extent:?}");
                assert!(c.hw().tails.is_empty() && c.hw().io.is_empty());
            }
        }
        // Two that share a block: neither goes.
        let mut c = deep_writer(3);
        let mut twice = good.clone();
        twice[9].lba = good[4].lba + 15;
        assert_eq!(c.write_many(&twice, 16), Err(BatchError { extent: 9, why: Error::Invalid }));
        c.withdraw_gate();
        assert_eq!(c.write_many(&good, 16), Err(BatchError { extent: 0, why: Error::Refused }));
        assert!(c.hw().tails.is_empty() && c.hw().io.is_empty());
        // Nor without a gate, or with another drive's.
        let (mut c, _) = start(Fake::new(), None).unwrap();
        assert_eq!(c.write_many(&good, 16).unwrap_err().why, Error::Refused);
        assert!(c.hw().io.is_empty());
    }

    /// No status a drive gives a Write or a Flush is one a client takes for a
    /// replaced driver; a write-protect status says read-only.
    #[test]
    fn a_status_the_drive_gave_a_write_or_a_flush_is_its_failure() {
        for status in [0x001, 0x002, 0x004, 0x006, 0x00b, 0x080, 0x082, 0x180, 0x280, 0x281, 0x370, 0x700, 0x4006] {
            assert_eq!(Error::Status(status).verdict(true), Verdict::Medium, "{status:#x}");
        }
        // With and without Do Not Retry.
        for status in [0x020, 0x182, 0x4020, 0x4182] {
            assert_eq!(Error::Status(status).verdict(true), Verdict::ReadOnly, "{status:#x}");
        }
        assert_eq!(Error::Status(0x006).verdict(false), Verdict::Invalid);
        assert_eq!(Error::Status(0x020).verdict(false), Verdict::Invalid);
        assert_eq!(Error::Status(0x281).verdict(false), Verdict::Medium);
        for changes in [false, true] {
            assert_eq!(Error::Refused.verdict(changes), Verdict::ReadOnly);
            assert_eq!(Error::Invalid.verdict(changes), Verdict::Invalid);
            for why in [Error::Timeout, Error::Fatal, Error::Gone, Error::Stuck, Error::Unusable("u")] {
                assert_eq!(why.verdict(changes), Verdict::Retired);
            }
        }
    }

    /// One status of each type, and of the generic ones those that say the drive did
    /// not take the command as it was meant.
    #[cfg(feature = "write")]
    #[test]
    fn every_failed_write_and_flush_leaves_doubt_and_nothing_else_does() {
        let writer = || deep_writer(1);
        for status in [0x002, 0x004, 0x006, 0x020, 0x080, 0x082, 0x180, 0x182, 0x280, 0x281, 0x287, 0x370, 0x700] {
            let mut c = writer();
            c.hw().status = status;
            assert_eq!(c.read(100, 512, BUFFER), Err(Error::Status(status)));
            assert!(!c.in_doubt(), "a read, {status:#x}");
            assert_eq!(c.write(100, 512, BUFFER), Err(Error::Status(status)));
            assert!(c.in_doubt(), "a write, {status:#x}");
            // Each failure moves the count, not only the first.
            let before = c.doubts();
            assert!(c.write(100, 512, BUFFER).is_err());
            assert!(c.doubts() > before, "a second write, {status:#x}");
            // Neither what fails later nor what succeeds takes anything back.
            assert_eq!(c.read(100, 512, BUFFER), Err(Error::Status(status)));
            assert!(c.in_doubt(), "a read after a write, {status:#x}");
            c.hw().status = 0;
            c.write(100, 512, BUFFER).unwrap();
            c.flush().unwrap();
            assert!(c.in_doubt());

            let mut c = writer();
            c.hw().status = status;
            assert_eq!(c.flush(), Err(Error::Status(status)));
            assert!(c.in_doubt(), "a flush, {status:#x}");

            // One of many, whichever is the one that is answered.
            let mut c = writer();
            c.hw().fault = Some((5, Fault::Status(status)));
            assert!(c.write_many(&spread_inside(16, 1), 8).is_err());
            assert!(c.in_doubt(), "one of many, {status:#x}");
            // A drive that is retired under a read later.
            let next = c.hw().io.len();
            c.hw().fault = Some((next, Fault::Drop));
            assert!(c.read(100, 512, BUFFER).is_err());
            assert!(c.in_doubt(), "retired under a read, {status:#x}");
        }
        // Retired under it.
        for fault in [Fault::Drop, Fault::Id(0x7773)] {
            let mut c = writer();
            c.hw().fault = Some((3, fault));
            assert!(c.read_many(&spread(16, 1), 8).is_err());
            assert!(!c.in_doubt(), "{fault:?}");
            // Not sent, as the controller is retired.
            assert_eq!(c.flush(), Err(Error::Gone));
            assert!(!c.in_doubt());
            let mut c = writer();
            c.hw().fault = Some((3, fault));
            assert!(c.write_many(&spread_inside(16, 1), 8).is_err());
            assert!(c.in_doubt(), "{fault:?}");
        }
        // Refused before it reached the drive.
        let mut c = writer();
        assert_eq!(c.write(0, 512, BUFFER), Err(Error::Refused));
        assert_eq!(c.write(100, 511, BUFFER), Err(Error::Invalid));
        c.write(100, 512, BUFFER).unwrap();
        c.flush().unwrap();
        assert!(!c.in_doubt());
        c.shutdown().unwrap();
        assert!(!c.in_doubt());
    }

    #[cfg(feature = "write")]
    #[test]
    fn a_write_that_fails_or_is_lost_ends_the_call_with_nothing_in_flight() {
        for seed in 1..40 {
            let mut c = deep_writer(seed);
            c.hw().fault = Some((5, Fault::Status(0x280)));
            let failed = c.write_many(&spread_inside(64, 1), 8).unwrap_err();
            assert_eq!(failed, BatchError { extent: 5, why: Error::Status(0x280) });
            let (sent, done) = (c.hw().io.len(), c.hw().completed.len());
            assert!(sent == done && sent < 64, "{sent} {done}");
            c.hw().fault = None;
            c.flush().unwrap();
            for fault in [Fault::Drop, Fault::Twice, Fault::Id(0x7773)] {
                let mut c = deep_writer(seed);
                c.hw().slow_disable = 3;
                c.hw().fault = Some((9, fault));
                let why = c.write_many(&spread_inside(40, 3), DEPTH_MAX).unwrap_err().why;
                assert!(matches!((fault, why), (Fault::Drop, Error::Timeout) | (_, Error::Unusable(_))), "{fault:?} {why:?}");
                // Stopped before the answer, and nothing goes out again.
                assert_eq!((c.hw().cc & CC_EN, c.hw().csts & RDY), (0, 0));
                let sent = c.hw().io.len();
                assert_eq!(c.write_many(&spread_inside(2, 1), 2).unwrap_err().why, Error::Gone);
                assert_eq!(c.flush(), Err(Error::Gone));
                assert_eq!(c.hw().io.len(), sent);
            }
        }
        let mut c = deep_writer(1);
        c.hw().fault = Some((3, Fault::Drop));
        c.hw().never_disables = true;
        assert_eq!(c.write_many(&spread_inside(20, 1), 8).unwrap_err().why, Error::Stuck);
    }

    #[test]
    #[should_panic(expected = "with a command in flight")]
    fn the_gate_is_not_withdrawn_under_a_command() {
        let (mut c, _) = start(Fake::new(), Some(gate())).unwrap();
        c.flight.take(0, u64::MAX).unwrap();
        c.withdraw_gate();
    }

    #[test]
    fn a_withdrawn_gate_admits_no_write() {
        let (mut c, _) = start(Fake::new(), Some(gate())).unwrap();
        assert!(c.has_gate());
        c.withdraw_gate();
        assert!(!c.has_gate());
        c.hw().io.clear();
        #[cfg(feature = "write")]
        assert_eq!(c.write(100, 512, BUFFER), Err(Error::Refused));
        // Reads and Flush still go.
        c.read(100, 512, BUFFER).unwrap();
        c.flush().unwrap();
        assert_eq!(c.hw().io, [(2, 100, 1), (0, 0, 1)]);
    }

    /// A drive with a small MDTS splits a 512 KiB call into many commands, each
    /// slow but within its own five seconds. The call as a whole still ends,
    /// as a timeout, before the clients' wait.
    #[test]
    fn a_split_call_is_held_to_one_budget() {
        let (mut c, space) = start(Fake::new(), None).unwrap();
        assert_eq!(space.max_transfer, 4096 << 3);
        c.hw().command_ns = 4_000_000_000;
        let from = c.hw().now();
        assert_eq!(c.read(0, 512 << 10, BUFFER), Err(Error::Timeout));
        let waited = c.hw().now() - from;
        assert!(waited >= nacre_blk::NVME_TRANSFER_BUDGET_NS, "{waited}");
        // At most one command past the budget: the fake's clock moves when a command is sent.
        assert!(waited <= nacre_blk::NVME_TRANSFER_BUDGET_NS + 4_000_000_000, "{waited}");
        // The controller is retired, as after any timeout.
        assert_eq!(c.read(0, 512, BUFFER), Err(Error::Gone));
        // A drive that goes silent with two seconds of budget left is waited for
        // those two seconds, not for a command's five.
        let (mut c, _) = start(Fake::new(), None).unwrap();
        c.hw().command_ns = 4_000_000_000;
        c.hw().silent_after = Some(7);
        let from = c.hw().now();
        assert_eq!(c.read(0, 512 << 10, BUFFER), Err(Error::Timeout));
        let waited = c.hw().now() - from;
        assert!(waited >= nacre_blk::NVME_TRANSFER_BUDGET_NS, "{waited}");
        // The idle step is at most about a second.
        assert!(waited <= nacre_blk::NVME_TRANSFER_BUDGET_NS + 1_100_000_000, "{waited}");
        // The same call on a quick drive goes through, in 16 commands.
        let (mut c, _) = start(Fake::new(), None).unwrap();
        c.read(0, 512 << 10, BUFFER).unwrap();
        assert_eq!(c.hw().io.len(), 16);
    }

    #[test]
    fn a_flush_gets_thirty_seconds_and_a_read_five() {
        let (mut c, _) = start(Fake::new(), None).unwrap();
        c.hw().silent = true;
        let from = c.hw().now();
        assert_eq!(c.flush(), Err(Error::Timeout));
        let waited = c.hw().now() - from;
        assert!((FLUSH_PATIENCE_NS..FLUSH_PATIENCE_NS + 2_000_000_000).contains(&waited), "{waited}");
        let (mut c, _) = start(Fake::new(), None).unwrap();
        c.hw().silent = true;
        let from = c.hw().now();
        assert_eq!(c.read(0, 512, BUFFER), Err(Error::Timeout));
        let waited = c.hw().now() - from;
        assert!((PATIENCE_NS..PATIENCE_NS + 2_000_000_000).contains(&waited), "{waited}");
    }

    #[test]
    fn a_shutdown_flushes_notifies_and_waits_for_the_drive() {
        let (mut c, _) = start(Fake::new(), None).unwrap();
        c.hw().io.clear();
        c.shutdown().unwrap();
        // The Flush, then CC.SHN = 01b, and nothing after.
        assert_eq!(c.hw().io, [(0, 0, 1)]);
        assert_eq!(c.hw().shutdowns, 1);
        assert_eq!(c.hw().csts >> 2 & 3, 2);
        assert_eq!(c.read(0, 512, BUFFER), Err(Error::Gone));
        // A drive that never says so.
        let (mut c, _) = start(Fake::new(), None).unwrap();
        c.hw().shutdown_stuck = true;
        assert_eq!(c.shutdown(), Err(Error::Timeout));
        // A flush that fails: no shutdown is asked for, and it is reported.
        let (mut c, _) = start(Fake::new(), None).unwrap();
        c.hw().status = 0x281;
        assert_eq!(c.shutdown(), Err(Error::Status(0x281)));
        assert_eq!(c.hw().shutdowns, 0);
    }

    /// Nothing but Identify was sent, nothing at all to the I/O queue, and the
    /// controller was switched off.
    fn stopped_after_identify(fake: &Fake, most: usize) {
        assert!(fake.admin_opcodes.len() <= most, "{:?}", fake.admin_opcodes);
        assert!(fake.admin_opcodes.iter().all(|&op| op == 0x06), "{:?}", fake.admin_opcodes);
        assert!(fake.io.is_empty());
        assert_eq!(fake.cc & CC_EN, 0);
    }

    fn refused(fake: Fake, gate: Gate) -> Fake {
        let mut fake = fake;
        let cold = disable(&mut fake).unwrap();
        // The controller is handed back through the hardware's own record: the
        // test needs it after `start` has failed, so it goes in by reference.
        struct Probe<'a>(&'a mut Fake);
        impl Hw for Probe<'_> {
            fn read32(&mut self, o: usize) -> u32 { self.0.read32(o) }
            fn write32(&mut self, o: usize, v: u32) { self.0.write32(o, v) }
            fn load(&mut self, a: usize, out: &mut [u8]) { self.0.load(a, out) }
            fn store(&mut self, a: usize, b: &[u8]) { self.0.store(a, b) }
            fn now(&mut self) -> u64 { self.0.now() }
            fn idle(&mut self, d: u64, t: u32) { self.0.idle(d, t) }
        }
        let result = Controller::start(Probe(&mut fake), cold, IOVA, Some(gate));
        assert!(matches!(result, Err(Error::Unusable(_))));
        fake
    }

    #[test]
    fn a_drive_with_another_serial_is_refused_before_anything_else() {
        let mut other = Fake::new();
        other.serial = *b"OTHER               ";
        // After Identify Controller alone: the namespace is not even asked for.
        stopped_after_identify(&refused(other, gate()), 1);
    }

    #[test]
    fn a_drive_with_another_namespace_block_or_window_is_refused() {
        let mut nsid = Fake::new();
        nsid.nsid = 2;
        stopped_after_identify(&refused(nsid, gate()), 3);
        let mut block = Fake::new();
        block.lbads = 12;
        stopped_after_identify(&refused(block, gate()), 3);
        // The window runs past the end of the drive.
        let mut small = Fake::new();
        small.blocks = 120;
        stopped_after_identify(&refused(small, gate()), 3);
    }

    #[test]
    fn the_drive_the_gate_names_is_served() {
        let (mut c, space) = start(Fake::new(), Some(gate())).unwrap();
        assert_eq!(space.drive.nsid, 1);
        assert_eq!(c.hw().admin_opcodes.len(), 6);
        #[cfg(feature = "write")]
        c.write(100, 512, BUFFER).unwrap();
    }

    #[test]
    fn an_expected_serial_is_checked_in_the_read_only_build_too() {
        let mut wrong = Fake::new();
        wrong.serial = *b"OTHER               ";
        let mut fake = wrong;
        let cold = disable(&mut fake).unwrap();
        let result = Controller::start_pinned(fake, cold, IOVA, None, Some(gate().serial));
        assert!(matches!(result, Err(Error::Unusable(_))));
        let mut fake = Fake::new();
        let cold = disable(&mut fake).unwrap();
        assert!(Controller::start_pinned(fake, cold, IOVA, None, Some(gate().serial)).is_ok());
    }
}
