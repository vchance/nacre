//! The test of `usbfat` on a stick (matrix lines `x86-usb-join-*`, kernel
//! `usb-report-test`): a second copy of the root program sends two reports,
//! again and again until each is saved, and the root task ends `usbfat` or
//! `usbdisk` or `xhci` in the middle of one if the boot options say so
//! (`report-kill=usbfat`, `report-kill=usbdisk`, `report-kill=xhci`), or
//! gives `usbfat` only six seconds for a request (`report-deadline=short`). The script compares the
//! stick's image from outside.

use user::mapping::Spot;
use nacre_report::{op, send};
use user::rights::{SEND, SIGNAL};
use user::{
    allocate, call, clock, create_notification, delete, domain_end, map, println, signal, wait_until, Message, BUDGET,
    NEVER,
};

use super::super::super::{give, start, PAGES};
use super::super::Boot;

/// The argument of the copy that sends.
pub const SENDER: usize = 0x5e4e;
/// Its badge, on `REPORT`.
const SENDER_BADGE: u64 = 2;
/// How long one call to `usbfat` may take: the last one writes the report.
const PATIENCE_NS: u64 = 150_000_000_000;
/// Between a report that was not saved and the next try, and the most tries.
const AGAIN_NS: u64 = 1_500_000_000;
const TRIES: u32 = 200;
/// The lines of a report, of 40 bytes each.
const LINES: usize = 3000;
const TEXT_AT: Spot = Spot::new(0xb000_0000, 16 << 20);
/// How long after the sender begins to finish a report the harm is done.
const KILL_AFTER_NS: u64 = 700_000_000;

/// The copy: two reports. It has no boot information to read.
pub fn sender() {
    let pages = (LINES * 40).div_ceil(4096);
    let text = allocate(pages).map_err(drop).and_then(|memory| map(memory, TEXT_AT.at()).map_err(drop));
    let (Ok(()), Ok(never)) = (text, create_notification(BUDGET)) else {
        println!("sender: WRONG, no memory");
        return;
    };
    // SAFETY: `pages` pages were just mapped writable at `TEXT_AT`, and only
    // this thread uses them.
    let text = unsafe { core::slice::from_raw_parts_mut(TEXT_AT.here() as *mut u8, LINES * 40) };
    for name in ["NRA.TXT", "NRB.TXT"] {
        for (n, out) in text.chunks_mut(40).enumerate() {
            out.copy_from_slice(b"line 00000 of report NRA of the test..\r\n");
            out[23] = name.as_bytes()[2];
            let mut left = n;
            for at in (5..10).rev() {
                out[at] = b'0' + (left % 10) as u8;
                left /= 10;
            }
        }
        let mut saved = false;
        for _ in 0..TRIES {
            println!("sender: sending {name}");
            let got = send(
                &mut |label, words| {
                    if label == op::FINISH {
                        println!("sender: finishing {name}");
                        let _ = signal(1);
                    }
                    let message = Message::new(label, words);
                    let answered = call(0, &message, 0, clock().saturating_add(PATIENCE_NS)).ok()?;
                    Some((answered.label, answered.words))
                },
                name,
                text,
            );
            match got {
                Ok(as_name) => {
                    println!("sender: saved {name} as {}, {} bytes", as_name.as_str(), text.len());
                    saved = true;
                    break;
                }
                Err(refused) => println!("sender: {name} not saved: {}", refused.0.say()),
            }
            let _ = wait_until(never, u64::MAX, clock().saturating_add(AGAIN_NS));
        }
        if !saved {
            println!("sender: given up");
            return;
        }
    }
    println!("sender: done");
}

#[derive(Clone, Copy)]
enum Whom {
    Driver,
    Saver,
    Controller,
}

/// The sender, started, and what the root task is to end under it, once.
pub(super) struct Harm {
    finishing: u64,
    whom: Option<Whom>,
    at: u64,
    short: bool,
}

impl Harm {
    pub(super) fn start(boot: &Boot, reports: u64) -> Result<Harm, &'static str> {
        let finishing = create_notification(BUDGET).map_err(|_| "no notification")?;
        let text = boot.image("options");
        let has = |word: &[u8]| text.windows(word.len()).any(|w| w == word);
        let whom = if has(b"report-kill=usbfat") {
            Some(Whom::Saver)
        } else if has(b"report-kill=usbdisk") {
            Some(Whom::Driver)
        } else if has(b"report-kill=xhci") {
            Some(Whom::Controller)
        } else {
            None
        };
        let gives = [give(reports, 0, SEND, SENDER_BADGE), give(finishing, 1, SIGNAL, 1)];
        let sender = start(boot, "sender", SENDER as u64, &gives, PAGES).ok_or("the sender did not start")?;
        // It runs on; the root task's slots are few.
        delete(sender).map_err(|_| "could not delete")?;
        Ok(Harm { finishing, whom, at: NEVER, short: has(b"report-deadline=short") })
    }

    /// How long `usbfat` may be silent: `usual`, unless the line says.
    pub(super) fn limit(&self, usual: u64) -> u64 {
        if self.short {
            6_000_000_000
        } else {
            usual
        }
    }

    pub(super) fn wake(&self) -> u64 {
        match self.whom {
            Some(_) => self.at.min(clock().saturating_add(20_000_000)),
            None => NEVER,
        }
    }

    pub(super) fn tick(&mut self, xhci: u64, driver: Option<u64>, saver: Option<u64>) {
        let Some(whom) = self.whom else {
            return;
        };
        if self.at == NEVER && wait_until(self.finishing, 0, clock()).is_ok_and(|bits| bits != 0) {
            self.at = clock().saturating_add(KILL_AFTER_NS);
        }
        if clock() < self.at {
            return;
        }
        let (domain, name) = match whom {
            Whom::Driver => (driver, "usbdisk"),
            Whom::Saver => (saver, "usbfat"),
            // Under a report: only while a stick is served.
            Whom::Controller => (saver.and(Some(xhci)), "xhci"),
        };
        if let Some(domain) = domain {
            println!("root: usb: test: ending {name}");
            let _ = domain_end(domain);
            self.whom = None;
            self.at = NEVER;
        }
    }
}
