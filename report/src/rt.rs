//! The report of the real-time measurement (`docs/realtime-measurement.md`),
//! made by the root task of the kernel `rt-report` from the lines the kernel
//! kept: the measuring program's and the kernel's own, each starting with
//! `rtr: `.

use crate::{end, keep, Lines};

const PREFIX: &[u8] = b"rtr: ";
/// The measuring program's last line before the kernel's.
const PROGRAM_END: &[u8] = b"rtr: program end";
/// The kernel's last line.
const KERNEL_END: &[u8] = b"rtr: kernel end";
/// Put in the ring by the kernel when it dropped a byte or cut a line.
const LOST: &[u8] = b"nvr-lost";

/// Writes the report of `revision` into `into`: the bytes taken, and why it is
/// not whole, if it is not. Only a whole report ends with `report: end`.
pub fn rt_report(lines: &Lines<'_>, revision: &str, into: &mut [u8]) -> (usize, Option<&'static str>) {
    let mut used = keep(into, 0, format_args!("nacre real-time response report, revision {revision}"));
    used = keep(into, used, format_args!(
        "measured with no disk driver and no USB driver running; the one thing written is this file, on the USB \
         stick that has NACRE.RPT in its root. docs/realtime-measurement.md says what each figure is.\n"
    ));
    let (mut program, mut kernel, mut dropped) = (false, false, false);
    let missing = lines.each(|line| {
        dropped |= line == LOST;
        program |= line == PROGRAM_END;
        kernel |= line == KERNEL_END;
        // The lines that only steer the kernel are not the report's.
        let steering = matches!(line, b"rtr: phase idle" | b"rtr: phase load" | b"rtr: quiet" | b"rtr: stop")
            || line == PROGRAM_END
            || line == KERNEL_END;
        if let Some(said) = line.strip_prefix(PREFIX).filter(|_| !steering) {
            used = keep(into, used, format_args!("{}", core::str::from_utf8(said).unwrap_or("(not text)")));
        }
    });
    let why = if lines.lost || missing {
        Some("lines the kernel kept were written over or lost")
    } else if dropped {
        Some("the kernel dropped a byte or cut a line")
    } else if crate::left_out(&into[..used]) {
        Some("lines were more than the report holds")
    } else if !program {
        Some("the measuring program did not get to its last line")
    } else if !kernel {
        Some("the kernel did not print what it recorded")
    } else {
        None
    };
    used = match why {
        Some(why) => keep(into, used, format_args!("\nINCOMPLETE: {why}")),
        None => end(into, used),
    };
    (used, why)
}
