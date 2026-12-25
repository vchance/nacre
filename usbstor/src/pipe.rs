//! What the transport needs of the machine: the pipe to one interface, and
//! the time. `usbdisk` puts it over the pipe session (design section 4.2).

/// The direction of a bulk endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    /// Device to host.
    In,
    /// Host to device.
    Out,
}

/// Why a transfer did not end well.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeError {
    /// The endpoint stalled, after `moved` bytes of the data.
    Stall {
        /// Bytes moved before the stall.
        moved: usize,
    },
    /// The time limit passed, and the cancel is confirmed: nothing more is
    /// read from or written into the transfer's buffer, and no late answer to
    /// it will be given to a later one. If the cancel cannot be confirmed the
    /// answer is [`PipeError::Gone`].
    Timeout,
    /// The device sent more than there was room for.
    Babble,
    /// Any other failed transfer.
    Transaction,
    /// The device left, or its session ended, or a transfer could not be
    /// cancelled. Nothing more is sent.
    Gone,
}

/// The pipe to one mass storage interface: its control requests, its two bulk
/// endpoints and a clock.
///
/// Every method that waits takes a time limit, never 0. It returns when the
/// limit has passed at the latest, plus the time to cancel, which is at most
/// [`OVERRUN_NS`](crate::OVERRUN_NS). This is what makes a call on a
/// [`Disk`](crate::Disk) end in time: the program that puts this over the pipe
/// session has to send the limit with each request, control requests and
/// clearing a halt included, or cancel on its own clock.
///
/// A buffer is never longer than [`Pipe::max_transfer`] on a bulk endpoint.
pub trait Pipe {
    /// A control request: the eight bytes of the setup packet, and its data
    /// stage in the direction byte 0 says. Returns the bytes moved.
    fn control(&mut self, setup: [u8; 8], data: &mut [u8], timeout_ns: u64) -> Result<usize, PipeError>;
    /// One transfer from the device. Returns the bytes that arrived, which may
    /// be fewer than asked, or none.
    fn bulk_in(&mut self, data: &mut [u8], timeout_ns: u64) -> Result<usize, PipeError>;
    /// One transfer to the device. Returns the bytes it took.
    fn bulk_out(&mut self, data: &[u8], timeout_ns: u64) -> Result<usize, PipeError>;
    /// Clears a halt, the host's side and the device's, and starts the data
    /// toggle (USB 2.0) or the sequence number (USB 3) of both again. It must
    /// do so also when the endpoint is not halted: reset recovery asks for it
    /// after a time-out or a bad status, to bring the two sides into step. A
    /// pipe that does nothing then leaves them out of step.
    fn clear_halt(&mut self, dir: Dir, timeout_ns: u64) -> Result<(), PipeError>;
    /// The longest bulk transfer the pipe takes.
    fn max_transfer(&self) -> usize;
    /// Nanoseconds from any fixed start, never going back.
    fn now_ns(&mut self) -> u64;
    /// Waits.
    fn sleep_ns(&mut self, ns: u64);
}
