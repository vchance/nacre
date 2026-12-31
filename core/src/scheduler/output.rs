//! Writing the port and the screen later (`docs/design-log-ring.md`). The
//! lines wait in the log's ring and in the print queue ([`crate::outbox`]);
//! one writer at a time puts out a piece of them, in no thread's context.
//! Until [`Scheduler::defer_output`], and in a kernel that never calls it
//! (`log-sync`), every line is out before the kernel goes on.

use core::marker::PhantomData;

use crate::sync::atomic::Ordering::SeqCst;

use super::*;
use crate::outbox::{Log, PIECE};

/// With no core idle, a piece is written this long after the last.
pub const BUSY_NS: u64 = 10_000_000;
/// Pieces tried before a port that takes nothing is given up (`flush_output`).
const GIVE_UP: u32 = 50_000_000;

/// The kernel's log as the machine keeps it.
struct Kept<H>(PhantomData<H>);

impl<H: Host> Log for Kept<H> {
    fn head(&self) -> u64 {
        H::log_head()
    }
    fn oldest(&self) -> u64 {
        H::log_oldest()
    }
    fn byte(&self, place: u64) -> Option<u8> {
        H::log_byte(place)
    }
    fn crlf(&self) -> bool {
        H::PORT_CRLF
    }
}

impl<H: Host> Scheduler<H> {
    /// From now on lines are written by [`Scheduler::write_piece`]: the cores
    /// are in their run loops.
    pub fn defer_output(&self) {
        // What is logged already is out.
        self.console.lock().out.skip_to(H::log_head());
        self.deferred.store(true, Release);
    }

    /// Pieces written, and the longest of them in nanoseconds.
    pub fn output_pieces(&self) -> (u64, u64) {
        (self.pieces.load(Relaxed), self.longest_piece.load(Relaxed))
    }

    /// Whether anything may wait to be written.
    pub fn output_waits(&self) -> bool {
        self.turn.waits()
    }

    /// Wakes a core to write, if `Turn::appended` said so: the console lock
    /// let go.
    pub(super) fn output_queued(&self, wake: bool) {
        if wake {
            // The append is seen by a core that says it sleeps after this
            // looks whether it does.
            crate::sync::atomic::fence(SeqCst);
            H::wake_writer();
        }
    }

    /// Writes one piece to the port and one to the screen, unless another
    /// core is writing; whether this core should go on.
    pub fn write_piece(&self) -> bool {
        if !self.turn.waits() || !{
            let _console = self.console.lock();
            self.turn.take()
        } {
            return false;
        }
        let from = H::now();
        let log = Kept::<H>(PhantomData);
        {
            let mut console = self.console.lock();
            let mut piece = [0; PIECE];
            let length = console.next_piece(&log).map_or(0, |next| {
                piece[..next.len()].copy_from_slice(next);
                next.len()
            });
            let taken = H::serial_try_write(&piece[..length]).min(length);
            console.wrote(taken);
            H::port_wrote(&piece[..taken]);
            if !console.pending(&log) {
                self.turn.drained();
            }
        }
        let screen = H::screen_piece();
        let now = H::now();
        self.written_at.store(now, Relaxed);
        // Only the writer adds to these.
        self.pieces.fetch_add(1, Relaxed);
        self.longest_piece.fetch_max(now.saturating_sub(from), Relaxed);
        let _console = self.console.lock();
        if screen {
            self.turn.more();
        }
        self.turn.give_up()
    }

    /// For a core that did not go idle: a piece if none was written for
    /// [`BUSY_NS`].
    /// If more waits, an idle core, should there be one, goes on.
    pub fn write_if_due(&self, now: u64) {
        if self.output_waits()
            && now.saturating_sub(self.written_at.load(Relaxed)) >= BUSY_NS
            && self.write_piece()
        {
            H::wake_writer();
        }
    }

    /// When a core with no idle one to rely on has to look next.
    pub fn write_due(&self) -> Option<u64> {
        self.output_waits().then(|| self.written_at.load(Relaxed).saturating_add(BUSY_NS))
    }

    /// For a panic or a fatal fault: from now lines go out at once, and what
    /// waits is written now, waiting for no lock. `false` if a core holds the
    /// console's, this one perhaps: then only the log can still be written.
    pub fn flush_blind(&self) -> bool {
        self.deferred.store(false, Release);
        let Some(mut console) = self.console.seize() else {
            return false;
        };
        let log = Kept::<H>(PhantomData);
        let mut tries = 0;
        while tries < GIVE_UP {
            let mut piece = [0; PIECE];
            let Some(next) = console.next_piece(&log) else { break };
            let length = next.len();
            piece[..length].copy_from_slice(next);
            let taken = H::serial_try_write(&piece[..length]).min(length);
            console.wrote(taken);
            H::port_wrote(&piece[..taken]);
            tries = if taken == 0 { tries + 1 } else { 0 };
        }
        true
    }

    /// Back to writing every line at once, what waits first: the run is over.
    pub fn end_deferred(&self) {
        self.flush_output();
        self.deferred.store(false, Release);
    }

    /// Writes everything that waits, before a power-off, a reset, the end of
    /// a run or the writing of a report.
    pub fn flush_output(&self) {
        for _ in 0..GIVE_UP {
            if !self.output_waits() {
                return;
            }
            self.write_piece();
            core::hint::spin_loop();
        }
    }
}
