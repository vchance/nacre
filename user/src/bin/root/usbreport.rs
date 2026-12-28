//! The write build's test of `usbfat` (`docs/design-usb.md` stage U8), until
//! `usbdisk` exists: `block` serves one virtio-blk disk, `usbfat` holds the
//! only session on it, and root sends reports through `REPORT`. A second copy
//! of the root program is a sender that ends half way through one.

use user::mapping::Spot;
use nacre_blk::driver;
use nacre_report::{op, send, Status, SUPERVISOR_BADGE};
use user::boot::Boot;
use user::rights::{GRANT, RECEIVE, SEND};
use user::{call, clock, create_endpoint, delete, derive, domain_end, println, Message, BUDGET};

use super::{give, start, supervise_storage, wait_ended, PAGES};

/// The argument of the copy that is the sender that ends half way.
pub const SENDER: usize = 0x5e4d;
/// Its badge.
const SENDER_BADGE: u64 = 2;
/// How long one call to `usbfat` may take: the last one writes the report.
const PATIENCE_NS: u64 = 120_000_000_000;
/// The lines of root's report, of 40 bytes each: 200 000 bytes, so that its
/// write is long enough to be cut in the middle.
const LINES: usize = 5000;

fn ask(endpoint: u64, label: u32, words: [u64; 4]) -> Option<(u32, [u64; 4])> {
    let answered = call(endpoint, &Message::new(label, words), 0, clock().saturating_add(PATIENCE_NS)).ok()?;
    Some((answered.label, answered.words))
}

/// The copy: a report opened and added to, and then this program ends.
pub fn sender() {
    let (first, rest) = (u64::from_le_bytes(*b"NRD.TXT\0"), u64::from_le_bytes(*b"half of "));
    let opened = ask(0, op::OPEN, [7, first, 0, 0]);
    let added = ask(0, op::APPEND, [8, rest, 0, 0]);
    match (opened, added) {
        (Some((0, _)), Some((0, _))) => println!("sender: ending half way through a report"),
        _ => println!("sender: the report was not opened"),
    }
}

/// Sends `text` under `name` and says what came of it.
fn report(endpoint: u64, name: &str, text: &[u8]) {
    let bytes = text.len();
    match send(&mut |label, words| ask(endpoint, label, words), name, text) {
        Ok(saved) => println!("root: report saved as {}, {bytes} bytes", saved.as_str()),
        Err(refused) => println!("root: report not saved: {}", refused.0.say()),
    }
}

/// Line `n` of root's report: 40 bytes.
fn line(n: usize) -> [u8; 40] {
    let mut out = *b"line 00000 of the report of this boot.\r\n";
    let mut left = n;
    for at in (5..10).rev() {
        out[at] = b'0' + (left % 10) as u8;
        left /= 10;
    }
    out
}

pub fn run(boot: &Boot) -> Result<(), &'static str> {
    let driver_ep = create_endpoint(BUDGET).map_err(|_| "no driver endpoint")?;
    let report_ep = create_endpoint(BUDGET).map_err(|_| "no report endpoint")?;
    let function = supervise_storage::claim_function(false);
    let disk_driver = supervise_storage::start_driver(boot, false, driver_ep, function, None, 0, false, driver::SERVE)
        .ok_or("the disk driver did not start")?;
    // All `usbfat` has of the disk is one session: no device, no DMA space.
    let session = derive(driver_ep, SEND | GRANT, nacre_blk::CLIENT_BADGE).map_err(|_| "could not badge the disk")?;
    let usbfat = start(
        boot,
        "usbfat",
        0,
        &[give(session, 0, SEND | GRANT, 0), give(report_ep, 1, RECEIVE, 0)],
        PAGES,
    )
    .ok_or("usbfat did not start")?;
    delete(session).map_err(|_| "could not release the disk capability")?;
    let mine = derive(report_ep, SEND, SUPERVISOR_BADGE).map_err(|_| "could not badge the report endpoint")?;

    let sender = start(boot, "sender", SENDER as u64, &[give(report_ep, 0, SEND, SENDER_BADGE)], PAGES)
        .ok_or("the sender did not start")?;
    wait_ended(sender, "the sender did not end")?;
    delete(sender).map_err(|_| "could not release the sender")?;
    delete(report_ep).map_err(|_| "could not release the report endpoint")?;
    // Its report is still open, so another waits, until this program, which
    // saw it end, says so.
    report(mine, "EARLY.TXT", b"too early\n");
    match ask(mine, op::DROP, [SENDER_BADGE, 0, 0, 0]) {
        Some((label, _)) if label == Status::Ok as u32 => {}
        _ => return Err("usbfat did not give up the dead sender's report"),
    }
    report(mine, "ESCAPE.TXT", b"\x1b[2Jcleared\n");

    let pages = (LINES * 40).div_ceil(4096);
    let memory = user::allocate(pages).map_err(|_| "could not allocate the report")?;
    user::map(memory, TEXT_AT.at()).map_err(|_| "could not map the report")?;
    // SAFETY: `pages` pages were just mapped writable at `TEXT_AT`, and only
    // this thread uses them.
    let text = unsafe { core::slice::from_raw_parts_mut(TEXT_AT.here() as *mut u8, LINES * 40) };
    for (n, out) in text.chunks_mut(40).enumerate() {
        out.copy_from_slice(&line(n));
    }
    report(mine, "BENCH.TXT", text);

    domain_end(usbfat).map_err(|_| "usbfat did not end")?;
    wait_ended(usbfat, "usbfat did not end")?;
    domain_end(disk_driver.domain).map_err(|_| "the disk driver did not end")?;
    wait_ended(disk_driver.domain, "the disk driver did not end")?;
    println!("root: the report test is done");
    Ok(())
}

/// Where the report's text is made.
const TEXT_AT: Spot = Spot::new(0xb000_0000, 16 << 20);
