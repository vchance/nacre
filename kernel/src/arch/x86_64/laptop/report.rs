//! The report as text, from the block of words (`super`), in lines short
//! enough to photograph.

use core::fmt::{self, Write};

use super::*;
use crate::raw_cell::RawCell;

const COLUMNS: usize = 100;
const MOST_LINES: usize = 512;

static TEXT: RawCell<[[u8; COLUMNS]; MOST_LINES]> = RawCell::new([[0; COLUMNS]; MOST_LINES]);

/// Lines of text, kept.
pub struct Lines {
    used: usize,
    column: usize,
    /// Whether every run's figures are wanted, not the medians alone.
    pub raw: bool,
}

impl Lines {
    /// There is one buffer: a new `Lines` writes over the last one's.
    pub fn new(raw: bool) -> Lines {
        // SAFETY: one core runs when a report is written, and only one `Lines`
        // is used at a time (`super::finish`, `store::at_boot`).
        unsafe { *TEXT.get() = [[0; COLUMNS]; MOST_LINES] };
        Lines { used: 0, column: 0, raw }
    }

    pub fn lines(&self) -> impl Iterator<Item = &'static [u8]> {
        // SAFETY: as in `new`; nothing is written while the lines are read.
        let text: &'static [[u8; COLUMNS]; MOST_LINES] = unsafe { &*TEXT.get() };
        text[..self.used].iter().map(|line| {
            let end = line.iter().position(|&b| b == 0).unwrap_or(COLUMNS);
            &line[..end]
        })
    }
}

impl Write for Lines {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            if self.used >= MOST_LINES {
                break;
            }
            if byte == b'\n' {
                self.used += 1;
                self.column = 0;
            } else if self.column < COLUMNS {
                // SAFETY: as in `new`.
                unsafe { (*TEXT.get())[self.used][self.column] = byte };
                self.column += 1;
            }
        }
        Ok(())
    }
}

/// The text in `words`, up to its first zero byte.
pub fn text<'a>(words: &[u32], into: &'a mut [u8]) -> &'a str {
    let mut length = 0;
    for byte in words.iter().flat_map(|w| w.to_le_bytes()) {
        if byte == 0 || length == into.len() {
            break;
        }
        into[length] = if byte.is_ascii_graphic() || byte == b' ' { byte } else { b'?' };
        length += 1;
    }
    core::str::from_utf8(&into[..length]).unwrap_or("?").trim()
}

/// Median, least and most of one field over the runs of one case.
fn spread(records: &[u32], id: u32, field: usize) -> Option<(u32, u32, u32)> {
    let mut values = [0u32; 16];
    let mut n = 0;
    for record in records.chunks_exact(RECORD) {
        if record[0] & 0xffff == id && n < values.len() {
            values[n] = record[field];
            n += 1;
        }
    }
    let values = &mut values[..n];
    values.sort_unstable();
    let median = match n {
        0 => return None,
        n if n % 2 == 1 => values[n / 2],
        n => ((u64::from(values[n / 2 - 1]) + u64::from(values[n / 2])) / 2) as u32,
    };
    Some((median, values[0], values[n - 1]))
}

fn median(records: &[u32], id: u32, field: usize) -> u64 {
    spread(records, id, field).map_or(0, |v| u64::from(v.0))
}

fn name(id: u32) -> &'static str {
    abi::bench::CASES.get((id & 0xff) as usize).copied().unwrap_or("?")
}

/// Calls `f` with each case and core count there is a result for, in the order
/// of the first run.
fn each(records: &[u32], mut f: impl FnMut(u32)) {
    for (n, record) in records.chunks_exact(RECORD).enumerate() {
        let id = record[0] & 0xffff;
        if records.chunks_exact(RECORD).take(n).all(|r| r[0] & 0xffff != id) {
            f(id);
        }
    }
}

pub fn write(out: &mut Lines, block: &[u32]) {
    let records = &block[RECORDS.min(block.len())..];
    let (mut brand, mut revision) = ([0u8; 48], [0u8; 16]);
    let signature = block[SIGNATURE];
    let family = (signature >> 8 & 0xf) + (signature >> 20 & 0xff);
    let model = (signature >> 4 & 0xf) | (signature >> 12 & 0xf0);
    let rounds = records
        .chunks_exact(RECORD)
        .map(|r| (r[0] >> 16) + 1)
        .max()
        .unwrap_or(0);
    let flags = block[FLAGS];
    let _ = writeln!(out, "report: begin rev={}", text(&block[REVISION..M4], &mut revision));
    let _ = writeln!(out, "cpu: {}", text(&block[BRAND..REVISION], &mut brand));
    let _ = writeln!(
        out,
        "family {family} model {model:#x} stepping {}; TSC {} MHz; HWP {}",
        signature & 0xf,
        block[TSC_MHZ],
        if block[HWP] != 0 { "on" } else { "off" }
    );
    let _ = writeln!(
        out,
        "cores used {} of {} logical processors ({} threads a core; one used, the rest halted)",
        block[CORES], block[LOGICAL], block[THREADS]
    );
    if flags & HYPERVISOR != 0 {
        let _ = writeln!(out, "UNDER A HYPERVISOR OR EMULATOR: THESE FIGURES ARE NOT RESULTS");
    }
    let state = match (flags & COMPLETE != 0, flags & FULL != 0) {
        (true, false) => "complete",
        (_, true) => "INCOMPLETE: the report is full",
        _ => "INCOMPLETE: a case failed",
    };
    let _ = writeln!(out, "{rounds} rounds of 200 ms a case; {state}. Medians [least..most].");

    let _ = writeln!(out, "\n{:<15} c {:>10} {:>21} {:>8} {:>8} x1", "case", "ops/s", "range", "p50 ns", "p99 ns");
    each(records, |id| {
        let cores = id >> 8;
        let Some((rate, least, most)) = spread(records, id, 1) else {
            return;
        };
        // Each core's rate against one core's, in hundredths.
        let alone = median(records, id & 0xff | 1 << 8, 1);
        let scaling = (u64::from(rate) * 100)
            .checked_div(alone * u64::from(cores))
            .unwrap_or(0);
        let _ = writeln!(
            out,
            "{:<15} {cores} {rate:>10} {least:>10}..{most:<9} {:>8} {:>8} {}.{:02}",
            name(id),
            median(records, id, 2),
            median(records, id, 3),
            scaling / 100,
            scaling % 100
        );
    });

    let _ = writeln!(
        out,
        "\n{:<15} c {:>8} {:>8} {:>7} {:>5} {:>9} {:>9} {:>4} {:>9} {:>5}",
        "case", "shoots", "ns each", "send ns", "wait%", "excl us", "paging us", "pg%", "shared us", "MHz"
    );
    each(records, |id| {
        let (shoots, waited) = (median(records, id, 5), median(records, id, 6));
        let (excl, paging) = (median(records, id, 7), median(records, id, 8));
        let _ = writeln!(
            out,
            "{:<15} {} {shoots:>8} {:>8} {:>7} {:>5} {excl:>9} {paging:>9} {:>4} {:>9} {:>5}",
            name(id),
            id >> 8,
            (waited * 1000).checked_div(shoots).unwrap_or(0),
            // Of that, sending the interrupts, before any core is waited for.
            (median(records, id, 11) * 1000).checked_div(shoots).unwrap_or(0),
            // The wait for other cores, as a share of exclusive hold time (M3).
            (waited * 100).checked_div(excl).unwrap_or(0),
            (paging * 100).checked_div(excl).unwrap_or(0),
            median(records, id, 9),
            median(records, id, 10)
        );
    });
    m4::write(out, &block[M4..PROBE]);
    probe::write(out, &block[PROBE..RECORDS]);
    if out.raw {
        let _ = writeln!(out, "\nraw: round case cores rate p50 p99 worst shoots wait_us excl_us paging_us shared_us mhz send_us");
        for record in records.chunks_exact(RECORD) {
            let id = record[0];
            let _ = write!(out, "raw: {} {} {}", id >> 16, name(id), id >> 8 & 0xff);
            for value in &record[1..] {
                let _ = write!(out, " {value}");
            }
            let _ = writeln!(out);
        }
    }
    let _ = writeln!(out, "report: end");
}
