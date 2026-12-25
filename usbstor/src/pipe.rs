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
    /// The time limit passed. The transfer is cancelled: nothing more is read
    /// from or written into its buffer.
    Timeout,
    /// The device sent more than there was room for.
    Babble,
    /// Any other failed transfer.
    Transaction,
    /// The device left, or its session ended.
    Gone,
}

/// The pipe to one mass storage interface: its control requests, its two bulk
/// endpoints and a clock.
///
/// Every method that waits takes a time limit and returns within it. A buffer
/// is never longer than [`Pipe::max_transfer`] on a bulk endpoint.
pub trait Pipe {
    /// A control request: the eight bytes of the setup packet, and its data
    /// stage in the direction byte 0 says. Returns the bytes moved.
    fn control(&mut self, setup: [u8; 8], data: &mut [u8], timeout_ns: u64) -> Result<usize, PipeError>;
    /// One transfer from the device. Returns the bytes that arrived, which may
    /// be fewer than asked, or none.
    fn bulk_in(&mut self, data: &mut [u8], timeout_ns: u64) -> Result<usize, PipeError>;
    /// One transfer to the device. Returns the bytes it took.
    fn bulk_out(&mut self, data: &[u8], timeout_ns: u64) -> Result<usize, PipeError>;
    /// Clears a halt, the host's side and the device's.
    fn clear_halt(&mut self, dir: Dir, timeout_ns: u64) -> Result<(), PipeError>;
    /// The longest bulk transfer the pipe takes.
    fn max_transfer(&self) -> usize;
    /// Nanoseconds from any fixed start, never going back.
    fn now_ns(&mut self) -> u64;
    /// Waits.
    fn sleep_ns(&mut self, ns: u64);
}
