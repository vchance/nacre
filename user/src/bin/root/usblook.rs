//! The look at an ordinary stick (`docs/design-usb.md` 10.5), in the kernel
//! `usb-report` in place of USB's supervision and its test: the controller,
//! what is on its ports, and for the first stick with a disk its size, what is
//! on it and how fast it reads. It writes nothing and expects nothing of the
//! stick's contents. No serial number, volume label or file name is printed:
//! the report may be shared.
//!
//! Every line begins with `usbr: `, which the kernel keeps for its report.
//! Whatever fails is said in a sentence, every wait is bounded, the whole
//! ends within [`WHOLE_NS`] and the last line is `usbr: done`. Nothing here is
//! an error of the root task's.

use nacre_blk::{answer, op};
use nacre_fat::{Device, Error as FatError, Fault, Kind};
use user::link::usb::{
    verdict, Record, BAR, BELL, BIT_CALL, BIT_CHANGED, BIT_ENDED, BIT_STUCK, CHANGED, FUNCTION, GIVE_UP, SERVICE,
};
use user::rights::{CONTROL, GRANT, READ, RECEIVE, SEND, SIGNAL, WAIT, WRITE};
use user::spawn::DEEP_STACK_PAGES;
use user::{
    allocate, call, clock, create_endpoint, create_notification, delete, derive, destroy, domain_end,
    domain_notify, map, println, wait_until, Message, BUDGET,
};

use super::disk::{self, Begun, Polled, Running};
use super::{claim, Boot, Xhci, RECORDS, XHCI_PAGES};
use super::super::{give, start_on_kept};

/// The whole look, from the first line to the last but for the ending of the
/// two programs.
const WHOLE_NS: u64 = 110_000_000_000;
/// How long `xhci` is given to say that it is there.
const FIRST_SIGN_NS: u64 = 10_000_000_000;
/// The list is read once it has not changed for this long, and at the latest
/// after [`SETTLE_MOST_NS`].
const SETTLE_NS: u64 = 3_000_000_000;
const SETTLE_MOST_NS: u64 = 15_000_000_000;
/// How long `usbdisk` is given to report, and one call to the disk.
const START_NS: u64 = 25_000_000_000;
const CALL_MOST_NS: u64 = 20_000_000_000;
/// Times a stick whose driver is told to ask again is tried.
const TRIES: u32 = 4;
/// What is read and timed, and for how long at most.
const TIMED: u64 = 64 << 20;
const TIMED_NS: u64 = 30_000_000_000;
/// What is read twice and compared.
const TWICE: u64 = 1 << 20;
/// Reads that fail before the timed read is given up.
const ERRORS: u32 = 3;
const BUFFER_AT: usize = 0x4000_d800_0000;
const PAGES: usize = 16;
const CHUNK: usize = PAGES * 4096;

macro_rules! say {
    ($($text:tt)*) => {
        println!("usbr: {}", format_args!($($text)*))
    };
}

/// Looks, says `usbr: done`, and returns. Never an error.
pub(super) fn run(boot: &Boot, control: u64) {
    let deadline = clock().saturating_add(WHOLE_NS);
    say!("a look at the USB controller and the first stick; nothing is written to any USB device");
    if let Err(what) = look(boot, control, deadline) {
        say!("stopped: {what}");
    }
    say!("done");
}

fn controllers(control: u64) {
    let mut index = 0;
    let mut found = 0;
    while let Ok(Some(f)) = user::pci_info(control, index, 0) {
        index += 1;
        if f.class != 0x0c_0330 {
            continue;
        }
        found += 1;
        let a = f.address;
        let mark = f.quality;
        say!(
            "USB controller {:02x}:{:02x}.{} id {:04x}:{:04x}: {}",
            a >> 8 & 0xff,
            a >> 3 & 31,
            a & 7,
            f.vendor,
            f.device,
            if mark & abi::dma::quality::TRUSTED != 0 || mark & abi::dma::quality::CONFINED == 0 {
                "may be handed out, but not confined"
            } else {
                "may be handed out, confined"
            }
        );
    }
    if found == 0 {
        say!(
            "no USB controller that may be handed out; the kernel's pci lines say why each function is refused"
        );
    }
}

/// The running `xhci`.
struct Controller {
    xhci: Xhci,
    domain: u64,
    budget: u64,
    changed: u64,
}

fn start(boot: &Boot, function: u64, memory: u64, pages: usize) -> Result<Controller, &'static str> {
    let endpoint = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let bell = create_notification(BUDGET).map_err(|_| "no notification")?;
    let changed = create_notification(BUDGET).map_err(|_| "no notification")?;
    let alive = create_notification(BUDGET).map_err(|_| "no notification")?;
    let tell = derive(changed, SIGNAL, BIT_CHANGED).map_err(|_| "no signal")?;
    let stuck = derive(changed, SIGNAL, BIT_STUCK).map_err(|_| "no signal")?;
    let doorbell = derive(bell, SIGNAL, BIT_CALL).map_err(|_| "no doorbell")?;
    let service = derive(endpoint, SEND | GRANT, 0).map_err(|_| "no capability to call xhci")?;
    let gives = [
        give(function, FUNCTION, CONTROL, 0),
        give(memory, BAR, READ | WRITE, 0),
        give(endpoint, SERVICE, RECEIVE, 0),
        give(bell, BELL, SIGNAL | WAIT, 0),
        give(tell, CHANGED, SIGNAL, 0),
        give(stuck, GIVE_UP, SIGNAL, 0),
    ];
    let started =
        start_on_kept(boot, "xhci", pages as u64, &gives, XHCI_PAGES, DEEP_STACK_PAGES, &mut |_| {});
    for slot in [endpoint, tell, stuck] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    let (domain, budget) = started.ok_or("the controller's driver did not start")?;
    domain_notify(domain, changed, BIT_ENDED).map_err(|_| "could not ask to be told of xhci's end")?;
    Ok(Controller { xhci: Xhci { service, doorbell, bell, alive }, domain, budget, changed })
}

fn look(boot: &Boot, control: u64, deadline: u64) -> Result<(), &'static str> {
    controllers(control);
    let (function, memory, pages) = claim(control)?;
    say!("the first confined one is claimed; its registers take {} KiB", pages * 4);
    let running = start(boot, function, memory, pages)?;
    let result = devices(boot, &running, deadline);
    // Both programs have to end, so that the kernel can save its report.
    let _ = domain_end(running.domain);
    let until = clock().saturating_add(2_000_000_000);
    while !super::ended(running.domain) && clock() < until {
        disk::sleep(1_000_000);
    }
    let _ = destroy(running.budget);
    result
}

/// Waits for `xhci`'s first word and for its list to settle, then reads it.
fn devices(boot: &Boot, running: &Controller, deadline: u64) -> Result<(), &'static str> {
    let note = running.changed;
    let first = clock().saturating_add(FIRST_SIGN_NS);
    let mut bits = 0;
    while bits == 0 {
        if clock() >= first {
            return Err("the controller's driver says nothing");
        }
        bits = wait_until(note, 0, first).unwrap_or(0);
    }
    let settle = clock().saturating_add(SETTLE_MOST_NS);
    while bits & (BIT_ENDED | BIT_STUCK) == 0 && clock() < settle {
        match wait_until(note, 0, settle.min(clock().saturating_add(SETTLE_NS))) {
            Ok(more) => bits |= more,
            Err(_) => break,
        }
    }
    if bits & (BIT_ENDED | BIT_STUCK) != 0 {
        return Err("the controller's driver ended; what it said above is all there is");
    }
    let mut records = [[0; 4]; 32];
    let count = read_list(&running.xhci, &mut records)?;
    let records = records[..count].iter().map(|&w| Record::from_words(w));
    if count == 0 {
        say!("no stick and no other device is connected");
        return Ok(());
    }
    let mut last = 0;
    for r in records.clone() {
        let speed = match r.speed {
            1 => "low",
            2 => "full",
            3 => "high",
            4 => "SuperSpeed",
            _ => "unknown",
        };
        if r.generation != last {
            last = r.generation;
            say!(
                "port {}: device {:04x}:{:04x}, class {:02x}/{:02x}/{:02x}, {speed} speed",
                r.port, r.vendor, r.product, r.class[0], r.class[1], r.class[2]
            );
            if r.class[0] == 9 || r.verdict == verdict::HUB {
                say!("port {}: a hub: hubs are not supported, and nothing behind it is seen", r.port);
            }
        }
        let what = match r.verdict {
            verdict::STORAGE => "mass storage",
            verdict::KEYBOARD => "a keyboard",
            verdict::ECM | verdict::NCM | verdict::PART => "a network adapter",
            verdict::HUB => continue,
            _ => "not served",
        };
        say!("port {}: interface {}: {what}", r.port, r.interface);
    }
    let mut badge = 0x5544_0000;
    let mut sticks = 0;
    for record in records.filter(|r| r.verdict == verdict::STORAGE) {
        sticks += 1;
        if clock() >= deadline {
            return Err("out of time");
        }
        badge += 0x100;
        if stick(boot, &running.xhci, &record, badge, deadline)? {
            return Ok(());
        }
    }
    if sticks == 0 {
        say!("no stick (no mass storage device) is connected");
    } else {
        say!("no stick with a disk that can be read");
    }
    Ok(())
}

fn read_list(xhci: &Xhci, records: &mut [[u64; 4]]) -> Result<usize, &'static str> {
    let mut count = 0;
    while count < records.len().min(RECORDS) {
        let answered = xhci.call(user::link::usb::LIST, count as u64)?;
        if answered.label != user::link::usb::OK {
            break;
        }
        records[count] = answered.words;
        count += 1;
    }
    Ok(count)
}

/// Starts `usbdisk` on `record`'s stick and looks at it. `true`: there was a
/// disk, and it is the one looked at.
fn stick(boot: &Boot, xhci: &Xhci, record: &Record, mut badge: u64, deadline: u64) -> Result<bool, &'static str> {
    let port = record.port;
    let mut record = *record;
    for _ in 0..TRIES {
        badge += 1;
        let mut starting = match disk::begin(boot, xhci, &record, badge, 0, disk::Clients::One)? {
            Begun::Starting(starting) => starting,
            Begun::Again => {
                disk::sleep(1_000_000_000);
                record = same_port(xhci, port)?.ok_or("the stick was taken out")?;
                continue;
            }
            Begun::Gone => {
                say!("port {port}: the stick was taken out");
                return Ok(false);
            }
            Begun::Failed => {
                say!("port {port}: no driver could be started for the stick");
                return Ok(false);
            }
        };
        let until = deadline.min(clock().saturating_add(START_NS));
        loop {
            match starting.poll()? {
                Polled::Pending(still) if clock() < until => starting = still,
                Polled::Pending(still) => {
                    say!("port {port}: the stick did not answer in time");
                    disk::end(xhci, still.abandon()?)?;
                    return Ok(false);
                }
                Polled::Ready(running) => {
                    let looked = contents(port, &running, deadline);
                    disk::end(xhci, running)?;
                    looked?;
                    return Ok(true);
                }
                Polled::Again(running) => {
                    disk::end(xhci, running)?;
                    disk::sleep(1_000_000_000);
                    record = same_port(xhci, port)?.ok_or("the stick was taken out")?;
                    break;
                }
                Polled::Empty(still) => {
                    say!("port {port}: an empty drive (no medium)");
                    disk::end(xhci, still.abandon()?)?;
                    return Ok(false);
                }
                Polled::Refused(running) | Polled::Died(running) => {
                    disk::end(xhci, running)?;
                    say!("port {port}: this stick cannot be served (no disk, one that cannot be read, or taken out)");
                    return Ok(false);
                }
            }
            disk::sleep(5_000_000);
        }
    }
    say!("port {port}: the stick could not be bound after several tries");
    Ok(false)
}

fn same_port(xhci: &Xhci, port: u8) -> Result<Option<Record>, &'static str> {
    // Its port is being reset: it is listed again in a moment.
    let until = clock().saturating_add(5_000_000_000);
    loop {
        let mut records = [[0; 4]; 32];
        let count = read_list(xhci, &mut records)?;
        let found = records[..count]
            .iter()
            .map(|&w| Record::from_words(w))
            .find(|r| r.port == port && r.verdict == verdict::STORAGE);
        if found.is_some() || clock() >= until {
            return Ok(found);
        }
        disk::sleep(100_000_000);
    }
}

/// Why a read did not give its blocks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unread {
    /// The stick said so of these blocks.
    Failed,
    /// The disk is gone: taken out, or given up by its driver.
    Gone,
    /// Out of time.
    Late,
}

/// The stick as blocks, through its block service: the one call in flight
/// ends by `deadline`.
struct Blocks {
    client: u64,
    blocks: u64,
    block: usize,
    deadline: u64,
    /// The disk is gone: nothing more is asked.
    gone: bool,
}

impl Blocks {
    /// Reads `count` blocks, a buffer's worth at most, into the buffer.
    fn fill(&mut self, at: u64, count: u64) -> Result<(), Unread> {
        if self.gone {
            return Err(Unread::Gone);
        }
        let now = clock();
        if now >= self.deadline {
            return Err(Unread::Late);
        }
        let until = self.deadline.min(now.saturating_add(CALL_MOST_NS));
        match call(self.client, &Message::new(op::READ, [at, count, 0, 0]), 0, until) {
            Ok(answered) if answered.label == answer::OK => Ok(()),
            Ok(answered) if answered.label == answer::GONE => {
                self.gone = true;
                Err(Unread::Gone)
            }
            Ok(_) => Err(Unread::Failed),
            Err(user::Error::TimedOut) => Err(Unread::Late),
            Err(_) => {
                self.gone = true;
                Err(Unread::Gone)
            }
        }
    }

    fn per_buffer(&self) -> u64 {
        (CHUNK / self.block) as u64
    }
}

/// The buffer's first `bytes`.
fn buffer(bytes: usize) -> &'static [u8] {
    // SAFETY: `CHUNK` bytes are mapped at `BUFFER_AT` before the first use and
    // stay so. The disk's driver writes them only while a call of this one
    // thread is under way, and no use of the slice spans a call.
    unsafe { core::slice::from_raw_parts(BUFFER_AT as *const u8, bytes.min(CHUNK)) }
}

impl Device for Blocks {
    fn block_bytes(&self) -> usize {
        self.block
    }
    fn blocks(&self) -> u64 {
        self.blocks
    }
    fn read(&mut self, mut block: u64, into: &mut [u8]) -> Result<(), Fault> {
        for piece in into.chunks_mut(CHUNK) {
            let count = (piece.len() / self.block) as u64;
            self.fill(block, count).map_err(|_| Fault)?;
            piece.copy_from_slice(buffer(piece.len()));
            block += count;
        }
        Ok(())
    }
    /// There is no write: the block service refuses one, and none is sent.
    fn write(&mut self, _: u64, _: &[u8]) -> Result<(), Fault> {
        Err(Fault)
    }
    fn flush(&mut self) -> Result<(), Fault> {
        Err(Fault)
    }
}

fn contents(port: u8, running: &Running, deadline: u64) -> Result<(), &'static str> {
    let block = usize::try_from(running.block_size).map_err(|_| "a block size there is not")?;
    say!(
        "port {port}: a disk of {} blocks of {block} bytes ({} MiB)",
        running.blocks,
        running.blocks.saturating_mul(running.block_size) >> 20
    );
    if !matches!(block, 512 | 4096) {
        say!("its block size is not one that is read");
        return Ok(());
    }
    let memory = allocate(PAGES).map_err(|_| "no buffer")?;
    map(memory, BUFFER_AT).map_err(|_| "the buffer could not be mapped")?;
    let until = deadline.min(clock().saturating_add(CALL_MOST_NS));
    let message = Message::new(op::OPEN, [PAGES as u64, 0, 0, 0]).with_capabilities(&[memory as u16], false);
    if call(running.client, &message, 0, until).map_or(u32::MAX, |a| a.label) != answer::OK {
        say!("the disk could not be opened: it may have been taken out");
        return Ok(());
    }
    let mut disk = Blocks { client: running.client, blocks: running.blocks, block, deadline, gone: false };
    table(&mut disk);
    timed(&mut disk);
    twice(&mut disk);
    Ok(())
}

/// What the first blocks say the disk holds. No name or label is printed.
fn table(disk: &mut Blocks) {
    if let Err(why) = disk.fill(0, 1) {
        say!("the first block could not be read: {}", say_why(why));
        return;
    }
    let first = buffer(512);
    let signed = first[510..512] == [0x55, 0xaa];
    // The four entries of an MBR, of 16 bytes: the type is the fifth.
    let types = [first[450], first[466], first[482], first[498]];
    let gpt = signed && types.contains(&0xee);
    if gpt {
        match nacre_gpt::partitions_capped(disk.blocks, disk.block, 256, &mut |lba, into| {
            disk.read(lba, into).map_err(|_| nacre_gpt::Error::Read)
        }) {
            Ok(found) => say!("partition table: GPT, {} partitions", found.len()),
            Err(why) => say!("partition table: a GPT that is refused: {why:?}"),
        }
    }
    match nacre_fat::find_capped(disk, 256) {
        Ok(places) => {
            for place in places {
                let kind = match place.kind {
                    Kind::Whole => "the whole disk, without a partition table",
                    Kind::Mbr(_) => "an MBR partition",
                    Kind::Gpt(_) => "a GPT partition",
                };
                if !gpt && !matches!(place.kind, Kind::Whole) {
                    say!("partition table: MBR");
                }
                say!(
                    "FAT32 volume: {kind}, {} MiB{}",
                    place.blocks.saturating_mul(disk.block as u64) >> 20,
                    if place.kind.is_efi_system() { " (an EFI system partition)" } else { "" }
                );
            }
        }
        Err(why) => {
            if !gpt {
                say!("partition table: {}", if signed { "MBR, or a volume's boot sector" } else { "none" });
            }
            say!("FAT32 volume: {}", say_fat(why));
        }
    }
}

fn say_fat(why: FatError) -> &'static str {
    match why {
        FatError::NoVolume => "none found",
        FatError::ExFat => "none; there is an exFAT volume, which is not read",
        FatError::BitLocker => "none; there is a BitLocker volume, which is not read",
        FatError::Device => "not known: the disk did not give the blocks",
        FatError::Table => "not known: the partition table is refused",
        FatError::Ambiguous => "not known: the first block is both a volume and a table",
        _ => "none that is recognised",
    }
}

fn say_why(why: Unread) -> &'static str {
    match why {
        Unread::Failed => "the stick reported an error",
        Unread::Gone => "the disk is gone (taken out, or given up by its driver)",
        Unread::Late => "out of time",
    }
}

/// Reads the first [`TIMED`] bytes, or as many as there are and there is time
/// for, and says how fast.
fn timed(disk: &mut Blocks) {
    let per = disk.per_buffer();
    let total = disk.blocks.min(TIMED / disk.block as u64);
    let from = clock();
    let (mut at, mut read, mut errors) = (0, 0, 0);
    let mut stopped = None;
    while at < total {
        if clock().saturating_sub(from) >= TIMED_NS {
            stopped = Some(Unread::Late);
            break;
        }
        let count = per.min(total - at);
        match disk.fill(at, count) {
            Ok(()) => read += count * disk.block as u64,
            Err(Unread::Failed) => {
                errors += 1;
                say!("reading failed: the stick reported an error in blocks {at} to {}", at + count - 1);
                if errors == ERRORS {
                    stopped = Some(Unread::Failed);
                    break;
                }
            }
            Err(why) => {
                stopped = Some(why);
                break;
            }
        }
        at += count;
    }
    let ms = (clock().saturating_sub(from) / 1_000_000).max(1);
    let rate = read / ms;
    say!(
        "read {} KiB of the first {} KiB in {ms} ms: {}.{} MB/s, {errors} errors",
        read >> 10,
        (total * disk.block as u64) >> 10,
        rate / 1000,
        rate % 1000 / 100
    );
    if let Some(why) = stopped {
        say!("the timed read stopped: {}", say_why(why));
    }
}

/// A checksum of the first [`TWICE`] bytes, read twice.
fn twice(disk: &mut Blocks) {
    let per = disk.per_buffer();
    let total = disk.blocks.min(TWICE / disk.block as u64);
    let mut sums = [[0u8; 64]; 2];
    for pass in &mut sums {
        let mut at = 0;
        let mut n = 0;
        while at < total {
            let count = per.min(total - at);
            if let Err(why) = disk.fill(at, count) {
                say!("the second reading was not compared: {}", say_why(why));
                return;
            }
            let crc = nacre_gpt::crc32(buffer(count as usize * disk.block));
            pass[n * 4..n * 4 + 4].copy_from_slice(&crc.to_le_bytes());
            at += count;
            n += 1;
        }
    }
    let kib = (total * disk.block as u64) >> 10;
    if sums[0] == sums[1] {
        say!("the first {kib} KiB read twice are the same, checksum {:08x}", nacre_gpt::crc32(&sums[0]));
    } else {
        say!("THE FIRST {kib} KiB READ TWICE DIFFER: the stick or the way to it gives wrong data");
    }
}
