//! Bring-up and requests (`docs/design-nvme.md` sections 4.2 and 4.3), one
//! request at a time, one I/O queue pair.

use core::sync::atomic::{fence, Ordering};

use crate::cmd::{cns, AdminEntry, Completion, IoEntry};
use crate::gate::{permit, Context, Drive, Gate, Submission};
use crate::identify::{ControllerData, NamespaceData, IDENTIFY_READ};
use crate::prp::prps;
use crate::SERIAL_BYTES;

/// The page size given to the controller.
pub const PAGE: usize = 4096;
/// Pages of queue memory: admin SQ and CQ, I/O SQ and CQ, the PRP list and the
/// Identify buffer.
pub const QUEUE_PAGES: usize = 6;
const ADMIN_SQ: usize = 0;
const ADMIN_CQ: usize = PAGE;
const IO_SQ: usize = 2 * PAGE;
const IO_CQ: usize = 3 * PAGE;
const LIST: usize = 4 * PAGE;
const DATA: usize = 5 * PAGE;
/// Entries of each queue, at most.
const DEPTH: u16 = 16;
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

impl Error {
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

struct Queue {
    number: u16,
    entries: u16,
    sq: usize,
    cq: usize,
    tail: u16,
    head: u16,
    phase: bool,
    cid: u16,
}

impl Queue {
    fn new(number: u16, entries: u16, sq: usize, cq: usize) -> Queue {
        Queue { number, entries, sq, cq, tail: 0, head: 0, phase: true, cid: 0 }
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
    max_transfer: u64,
    gone: bool,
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
        let entries = caps.entries.min(u32::from(DEPTH)) as u16;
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
            io: Queue::new(1, entries, IO_SQ, IO_CQ),
            max_transfer: PAGE as u64,
            gone: false,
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
        this.admin_command(AdminEntry::create_cq(entries, iova + IO_CQ as u64))?;
        this.admin_command(AdminEntry::create_sq(entries, iova + IO_SQ as u64))?;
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

    fn admin_command(&mut self, entry: AdminEntry) -> Result<(), Error> {
        let permitted = permit(Submission::Admin(&entry), &self.context());
        self.submit(true, permitted, PATIENCE_NS, |cid| entry.bytes(cid))
    }

    fn io_command(&mut self, entry: IoEntry) -> Result<(), Error> {
        self.io_command_within(entry, u64::MAX)
    }

    /// `io_command`, waiting no longer than `most` nanoseconds.
    fn io_command_within(&mut self, entry: IoEntry, most: u64) -> Result<(), Error> {
        let permitted = permit(Submission::Io(&entry), &self.context());
        let patience = if entry.opcode() == crate::cmd::io::FLUSH { FLUSH_PATIENCE_NS } else { PATIENCE_NS };
        let patience = patience.min(most);
        self.submit(false, permitted, patience, |cid| entry.bytes(cid))
    }

    fn context(&self) -> Context<'_> {
        Context { gate: self.gate.as_ref(), drive: self.drive.as_ref() }
    }

    fn doorbell(&self, queue: u16, completion: bool) -> usize {
        reg::DOORBELLS + (2 * usize::from(queue) + usize::from(completion)) * (4 << self.caps.stride)
    }

    /// The one place a submission queue is written. `permitted` is the gate's
    /// answer for the entry `bytes` makes.
    fn submit(&mut self, admin: bool, permitted: bool, patience: u64, bytes: impl FnOnce(u16) -> [u8; 64]) -> Result<(), Error> {
        if self.gone {
            return Err(Error::Gone);
        }
        if !permitted {
            return Err(Error::Refused);
        }
        let queue = if admin { &mut self.admin } else { &mut self.io };
        queue.cid = queue.cid.wrapping_add(1);
        let cid = queue.cid;
        self.hw.store(queue.sq + usize::from(queue.tail) * 64, &bytes(cid));
        queue.tail = (queue.tail + 1) % queue.entries;
        let (number, tail, head, phase, entries, cq) =
            (queue.number, queue.tail, queue.head, queue.phase, queue.entries, queue.cq);
        fence(Ordering::SeqCst);
        self.hw.write32(self.doorbell(number, false), u32::from(tail));

        let at = cq + usize::from(head) * 16;
        let deadline = self.hw.now().saturating_add(patience);
        let mut turn = 0;
        let done = loop {
            let mut entry = [0u8; 16];
            self.hw.load(at, &mut entry);
            if Completion::parse(&entry).phase == phase {
                // The rest of the entry, and the data, after the phase.
                fence(Ordering::Acquire);
                self.hw.load(at, &mut entry);
                break Completion::parse(&entry);
            }
            if self.hw.read32(reg::CSTS) & CFS != 0 {
                return Err(self.retire(Error::Fatal));
            }
            if self.hw.now() >= deadline {
                return Err(self.retire(Error::Timeout));
            }
            self.hw.idle(deadline, turn);
            turn += 1;
        };
        let queue = if admin { &mut self.admin } else { &mut self.io };
        queue.head = (head + 1) % entries;
        if queue.head == 0 {
            queue.phase = !phase;
        }
        let head = queue.head;
        self.hw.write32(self.doorbell(number, true), u32::from(head));
        if done.cid != cid {
            return Err(self.retire(Error::Unusable("it completed a command that was not asked")));
        }
        match done.status {
            0 => Ok(()),
            status => Err(Error::Status(status)),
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
        self.hw.write32(reg::CC, CC_SIZES);
        let patience = self.caps.timeout_ns.min(RETIRE_PATIENCE_MAX_NS);
        match wait_ready(&mut self.hw, false, patience, false) {
            Ok(()) => why,
            Err(_) => Error::Stuck,
        }
    }

    /// Splits a request into commands of at most `MDTS`, with the buffer at
    /// page-aligned `buffer` in the device's address space.
    fn transfer(
        &mut self,
        lba: u64,
        bytes: u64,
        buffer: u64,
        entry: fn(u32, u64, u32, u64, u64) -> IoEntry,
    ) -> Result<(), Error> {
        let drive = self.drive.ok_or(Error::Invalid)?;
        let block = u64::from(drive.block_bytes);
        if bytes == 0 || bytes % block != 0 || bytes > MOST || lba.checked_add(bytes / block).is_none() {
            return Err(Error::Invalid);
        }
        // All the commands of one call share a budget, so a drive with a small
        // MDTS cannot hold the call past what its client waits.
        let budget_ends = self.hw.now().saturating_add(nacre_blk::NVME_TRANSFER_BUDGET_NS);
        let mut done = 0;
        while done < bytes {
            let left = budget_ends.saturating_sub(self.hw.now());
            if left == 0 {
                return Err(self.retire(Error::Timeout));
            }
            let part = (bytes - done).min(self.max_transfer);
            let list = self.iova + LIST as u64;
            let pages = prps(buffer + done, part, list).ok_or(Error::Invalid)?;
            for i in 0..pages.listed {
                let page = buffer + done + (i as u64 + 1) * PAGE as u64;
                self.hw.store(LIST + i * 8, &page.to_le_bytes());
            }
            let count = (part / block) as u32;
            let command = entry(drive.nsid, lba + done / block, count, pages.first, pages.second);
            self.io_command_within(command, left)?;
            done += part;
        }
        Ok(())
    }

    /// Reads `bytes` bytes from block `lba` into the buffer.
    pub fn read(&mut self, lba: u64, bytes: u64, buffer: u64) -> Result<(), Error> {
        self.transfer(lba, bytes, buffer, IoEntry::read)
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
        self.transfer(lba, bytes, buffer, IoEntry::write)
    }

    /// Makes completed writes durable.
    pub fn flush(&mut self) -> Result<(), Error> {
        let drive = self.drive.ok_or(Error::Invalid)?;
        self.io_command(IoEntry::flush(drive.nsid))
    }

    /// Gives up the write gate: no Write is admitted from here on, whatever
    /// the build names. The driver does this when the drive's partition table
    /// does not agree with the window ([`crate::guard`]).
    pub fn withdraw_gate(&mut self) {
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
    use super::*;
    use crate::fake::Fake;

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
