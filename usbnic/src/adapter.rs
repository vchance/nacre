//! An adapter's start, stop and recovery, and its data both ways.

use nacre_usb::bind::{self, Grant, Kind};
use nacre_usb::descriptor::{self, Configuration, DEVICE_BYTES, Device, kind as descriptor_kind};
use nacre_usb::request::Setup;
use nacre_usb::{CONFIGURATION_MAX, Speed};

use crate::{FRAME_MAX, FRAME_MIN, ecm, ncm, notify, strings};

/// A control request's time limit.
pub const CONTROL_PATIENCE_NS: u64 = 3_000_000_000;
/// Recoveries allowed within [`RECOVERY_WINDOW_NS`] before the adapter is
/// given up.
pub const RECOVERIES_MAX: usize = 3;
/// See [`RECOVERIES_MAX`].
pub const RECOVERY_WINDOW_NS: u64 = 60_000_000_000;
/// Directed and broadcast frames (`ECM` Table 8). Multicast is not asked for:
/// `net` joins no group.
const PACKET_FILTER: u16 = 1 << 2 | 1 << 3;

/// Why a control request or a clearing did not end well.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeError {
    /// The device stalled it.
    Stall,
    /// Its time limit passed, and it is cancelled.
    Timeout,
    /// Any other failure.
    Failed,
    /// The device left, or the session ended. Nothing more is sent.
    Gone,
}

/// The pipe to one adapter: its control requests, the clearing of its halted
/// endpoints and a clock. The data transfers are the program's.
pub trait Pipe {
    /// A control request and its data stage, in the direction the request
    /// says. Returns the bytes moved. `SET_INTERFACE` goes this way too: the
    /// controller's endpoints change with it.
    fn control(&mut self, setup: Setup, data: &mut [u8], timeout_ns: u64) -> Result<usize, PipeError>;
    /// Clears a halt of a bulk or interrupt endpoint, on both sides, also
    /// when it is not halted.
    fn clear_halt(&mut self, endpoint: u8, timeout_ns: u64) -> Result<(), PipeError>;
    /// Nanoseconds from any fixed start, never going back.
    fn now_ns(&mut self) -> u64;
}

/// Which function of which device: what the program is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    /// The communications interface.
    pub interface: u8,
    /// The value of the configuration that `xhci` set.
    pub configuration: u8,
    /// The port's speed.
    pub speed: Speed,
}

/// Why an adapter is not running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// [`Adapter::start`] has not succeeded, or [`Adapter::stop`] was called.
    NotStarted,
    /// The device left. Ends the adapter.
    Removed,
    /// Recovered too often, or a recovery failed. Ends the adapter.
    Failed,
    /// The device or configuration descriptor is wrong, or the configuration
    /// is not there.
    Descriptors,
    /// The interface is no network adapter.
    NotAdapter,
    /// No usable MAC address.
    Mac,
    /// NTB parameters this cannot use.
    Parameters,
    /// A request failed.
    Control(PipeError),
}

/// The adapter that was started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    /// What was recognised: the class, interfaces and endpoints.
    pub grant: Grant,
    /// The station address.
    pub mac: [u8; 6],
    /// The data interface has one setting only: it is never selected, since a
    /// device may stall that (`USB2` 9.4.10), and `xhci` resets one that does.
    pub only_setting: bool,
    /// NCM's parameters; `None` for ECM.
    pub ncm: Option<ncm::Parameters>,
    /// The device took the packet filter. One that did not passes on what it
    /// passes on.
    pub filtered: bool,
}

impl Info {
    /// Bytes of each transfer to post on the bulk IN endpoint.
    pub fn receive_bytes(&self) -> usize {
        self.ncm.map_or(ecm::RECEIVE_BYTES, |p| p.receive_bytes())
    }

    /// Bytes of the largest transfer to the device.
    pub fn send_bytes(&self) -> usize {
        self.ncm.map_or(FRAME_MAX, |p| p.send_bytes())
    }

    /// Address and packet size of the bulk IN endpoint.
    pub fn bulk_in(&self) -> (u8, u16) {
        self.grant.bulk_in().map_or((0, 0), |e| (e.address, e.packet_size))
    }

    /// Address and packet size of the bulk OUT endpoint.
    pub fn bulk_out(&self) -> (u8, u16) {
        self.grant.bulk_out().map_or((0, 0), |e| (e.address, e.packet_size))
    }

    /// Address and packet size of the interrupt endpoint, if it has one.
    pub fn interrupt(&self) -> Option<(u8, u16)> {
        self.grant.interrupt_in().map(|e| (e.address, e.packet_size))
    }
}

/// What a received transfer held.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Received {
    /// Frames given to the caller.
    pub frames: usize,
    /// Frames, or pieces, dropped.
    pub dropped: usize,
    /// An NCM block ended at something wrong.
    pub fault: Option<ncm::Fault>,
}

/// One transfer to the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transfer {
    /// Its bytes, from the start of the buffer.
    pub length: usize,
    /// A second transfer, of no bytes, has to follow.
    pub zero_packet: bool,
    /// Frames of the ones offered that are done with: in the transfer, or not
    /// frames at all.
    pub frames: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Stopped,
    Running,
    Dead(Error),
}

/// One adapter behind a pipe. See the crate's documentation.
pub struct Adapter<P> {
    pipe: P,
    target: Target,
    state: State,
    info: Option<Info>,
    link: bool,
    speed: Option<(u32, u32)>,
    reader: notify::Reader,
    ecm: ecm::Receiver,
    sequence: u16,
    /// When the latest recoveries began, the oldest first.
    recoveries: [Option<u64>; RECOVERIES_MAX],
}

/// The descriptor failure of a request that answered with fewer or other
/// bytes than it must.
fn bad<T>(_: T) -> Error {
    Error::Descriptors
}

impl<P: Pipe> Adapter<P> {
    /// An adapter that is not started. Nothing is sent.
    pub fn new(pipe: P, target: Target) -> Adapter<P> {
        Adapter {
            pipe,
            target,
            state: State::Stopped,
            info: None,
            link: false,
            speed: None,
            reader: notify::Reader::new(target.interface, 0),
            ecm: ecm::Receiver::default(),
            sequence: 0,
            recoveries: [None; RECOVERIES_MAX],
        }
    }

    /// The pipe.
    pub fn pipe(&mut self) -> &mut P {
        &mut self.pipe
    }

    /// The adapter, while it runs.
    pub fn info(&self) -> Option<&Info> {
        match self.state {
            State::Running => self.info.as_ref(),
            _ => None,
        }
    }

    /// Why it has ended, if it has.
    pub fn ended(&self) -> Option<Error> {
        match self.state {
            State::Dead(error) => Some(error),
            _ => None,
        }
    }

    /// The link. It is up until a notification says otherwise: an adapter
    /// that sends none would else never be used.
    pub fn link(&self) -> bool {
        self.link && self.state == State::Running
    }

    /// Bits a second towards the host and from it, if the device said.
    pub fn speed(&self) -> Option<(u32, u32)> {
        self.speed
    }

    fn control(&mut self, setup: Setup, data: &mut [u8]) -> Result<usize, Error> {
        match self.pipe.control(setup, data, CONTROL_PATIENCE_NS) {
            Ok(moved) => Ok(moved.min(data.len())),
            Err(PipeError::Gone) => Err(Error::Removed),
            Err(error) => Err(Error::Control(error)),
        }
    }

    /// A request the device may refuse. Whether it took it.
    fn offer(&mut self, setup: Setup) -> Result<bool, Error> {
        match self.control(setup, &mut []) {
            Ok(_) => Ok(true),
            Err(Error::Removed) => Err(Error::Removed),
            Err(_) => Ok(false),
        }
    }

    fn select(&mut self, interface: u8, alternate: u8) -> Result<(), Error> {
        self.control(Setup::set_interface(interface, alternate), &mut []).map(drop)
    }

    /// Reads a descriptor into the start of `into`, which it asks all of.
    fn read<'b>(&mut self, kind: u8, number: u8, language: u16, into: &'b mut [u8]) -> Result<&'b [u8], Error> {
        let length = into.len().min(usize::from(u16::MAX)) as u16;
        let moved = self.control(Setup::get_descriptor(kind, number, language, length), into)?;
        Ok(&into[..moved])
    }

    /// The grant of the target's interface, from the descriptors.
    fn recognise(&mut self, scratch: &mut [u8; CONFIGURATION_MAX]) -> Result<(Grant, bool), Error> {
        let Target { interface, configuration, speed } = self.target;
        let mut bytes = [0; DEVICE_BYTES];
        let read = self.read(descriptor_kind::DEVICE, 0, 0, &mut bytes)?;
        let mut first = [0; descriptor::DEVICE_FIRST_BYTES];
        first.copy_from_slice(read.get(..descriptor::DEVICE_FIRST_BYTES).ok_or(Error::Descriptors)?);
        let device = Device::parse(read, &first, speed).map_err(bad)?;
        for index in 0..device.configurations {
            let mut header = [0; descriptor::CONFIGURATION_HEADER_BYTES];
            let read = self.read(descriptor_kind::CONFIGURATION, index, 0, &mut header)?;
            // `bConfigurationValue`.
            if read.get(5) != Some(&configuration) {
                continue;
            }
            let total = usize::from(descriptor::total_length(read).map_err(bad)?);
            let into = scratch.get_mut(..total).ok_or(Error::Descriptors)?;
            let read = self.read(descriptor_kind::CONFIGURATION, index, 0, into)?;
            let parsed = Configuration::parse(read, speed).map_err(bad)?;
            if parsed.value != configuration {
                return Err(Error::Descriptors);
            }
            return match bind::function(&device, &parsed, interface) {
                Some(grant) if matches!(grant.kind(), Kind::Ecm | Kind::Ncm) => {
                    let data = grant.data().map(|(n, _)| n);
                    let only = data.is_some_and(|n| parsed.settings_of(n).count() == 1);
                    Ok((grant, only))
                }
                _ => Err(Error::NotAdapter),
            };
        }
        Err(Error::Descriptors)
    }

    fn address(&mut self, string: u8) -> Result<[u8; 6], Error> {
        let mut bytes = [0; 255];
        let read = self.read(descriptor_kind::STRING, 0, 0, &mut bytes)?;
        let language = strings::language(read).ok_or(Error::Mac)?;
        let read = self.read(descriptor_kind::STRING, string, language, &mut bytes)?;
        strings::mac(read).ok_or(Error::Mac)
    }

    /// Puts the data interface into its setting with no traffic, sets the
    /// parameters and selects the working one (`ECM` 3.3, `NCM` 7.2). Returns
    /// whether the packet filter was taken.
    fn configure(&mut self, grant: &Grant, only_setting: bool, ncm: Option<ncm::Parameters>) -> Result<bool, Error> {
        let (data, alternate) = grant.data().ok_or(Error::NotAdapter)?;
        if !only_setting {
            self.select(data, 0)?;
        }
        if let Some(parameters) = ncm {
            let interface = grant.interface();
            // Only for a device that has both (`NCM` 6.2.5).
            if parameters.has_32_bit {
                self.control(Setup::set_ntb_format(interface, 0), &mut [])?;
            }
            // Four bytes: the form every function takes (`NCM` 6.2.7).
            let mut size = (parameters.receive_bytes() as u32).to_le_bytes();
            self.control(Setup::set_ntb_input_size(interface, 4), &mut size)?;
        }
        if alternate != 0 {
            self.select(data, alternate)?;
        }
        // Optional for NCM (Table 6-1); a device that stalls it goes on.
        let filtered = self.offer(Setup::set_packet_filter(grant.interface(), PACKET_FILTER))?;
        self.link = true;
        self.speed = None;
        self.sequence = 0;
        self.ecm = ecm::Receiver::default();
        let packet = grant.interrupt_in().map_or(0, |e| e.packet_size);
        self.reader = notify::Reader::new(grant.interface(), packet);
        Ok(filtered)
    }

    fn begin(&mut self, scratch: &mut [u8; CONFIGURATION_MAX]) -> Result<Info, Error> {
        let (grant, only_setting) = self.recognise(scratch)?;
        let mac = self.address(grant.mac_string())?;
        let ncm = if grant.kind() == Kind::Ncm {
            let mut bytes = [0; ncm::PARAMETERS_BYTES];
            // With the data interface in setting 0, as `NCM` 7.2 has it.
            let (data, _) = grant.data().ok_or(Error::NotAdapter)?;
            if !only_setting {
                self.select(data, 0)?;
            }
            let moved = self.control(Setup::get_ntb_parameters(grant.interface()), &mut bytes)?;
            Some(ncm::Parameters::parse(&bytes[..moved]).ok_or(Error::Parameters)?)
        } else {
            None
        };
        let filtered = self.configure(&grant, only_setting, ncm)?;
        Ok(Info { grant, mac, only_setting, ncm, filtered })
    }

    /// Reads the adapter and sets it up. `scratch` holds its configuration
    /// while it is read. A failure leaves the adapter stopped, or ended if
    /// the device left.
    pub fn start(&mut self, scratch: &mut [u8; CONFIGURATION_MAX]) -> Result<Info, Error> {
        if let State::Dead(error) = self.state {
            return Err(error);
        }
        self.state = State::Stopped;
        match self.begin(scratch) {
            Ok(info) => {
                self.info = Some(info);
                self.state = State::Running;
                Ok(info)
            }
            Err(error) => {
                if error == Error::Removed {
                    self.state = State::Dead(error);
                }
                Err(error)
            }
        }
    }

    /// Takes no more frames and leaves the data interface without traffic.
    /// What the device refuses on the way is passed over.
    pub fn stop(&mut self) {
        if self.state != State::Running {
            return;
        }
        self.state = State::Stopped;
        let Some(info) = self.info else { return };
        let interface = info.grant.interface();
        let done = self.offer(Setup::set_packet_filter(interface, 0)).and_then(|_| match info.grant.data() {
            Some((data, _)) if !info.only_setting => self.offer(Setup::set_interface(data, 0)),
            _ => Ok(false),
        });
        if let Err(error) = done {
            self.state = State::Dead(error);
        }
    }

    /// The device left. Nothing more is sent.
    pub fn removed(&mut self) {
        self.state = State::Dead(Error::Removed);
    }

    /// Brings the adapter back after a transfer on one of its endpoints
    /// failed. The program first cancels what it has posted; afterwards it
    /// posts again, and the link is up until the device says otherwise.
    ///
    /// More than [`RECOVERIES_MAX`] within [`RECOVERY_WINDOW_NS`], or one
    /// that fails, ends the adapter.
    pub fn recover(&mut self) -> Result<(), Error> {
        let info = match (self.state, self.info) {
            (State::Running, Some(info)) => info,
            (State::Dead(error), _) => return Err(error),
            _ => return Err(Error::NotStarted),
        };
        let now = self.pipe.now_ns();
        let oldest = self.recoveries[0];
        if oldest.is_some_and(|at| now.saturating_sub(at) < RECOVERY_WINDOW_NS) {
            return Err(self.end(Error::Failed));
        }
        self.recoveries.rotate_left(1);
        self.recoveries[RECOVERIES_MAX - 1] = Some(now);
        match self.again(&info) {
            Ok(filtered) => {
                if let Some(info) = &mut self.info {
                    info.filtered = filtered;
                }
                Ok(())
            }
            Err(Error::Removed) => Err(self.end(Error::Removed)),
            Err(_) => Err(self.end(Error::Failed)),
        }
    }

    fn end(&mut self, error: Error) -> Error {
        self.state = State::Dead(error);
        error
    }

    fn again(&mut self, info: &Info) -> Result<bool, Error> {
        let filtered = self.configure(&info.grant, info.only_setting, info.ncm)?;
        let interrupt = info.interrupt().map(|(address, _)| address);
        for endpoint in [Some(info.bulk_in().0), Some(info.bulk_out().0), interrupt].into_iter().flatten() {
            match self.pipe.clear_halt(endpoint, CONTROL_PATIENCE_NS) {
                Ok(()) => {}
                Err(PipeError::Gone) => return Err(Error::Removed),
                Err(error) => return Err(Error::Control(error)),
            }
        }
        Ok(filtered)
    }

    /// The data of one transfer of the interrupt endpoint. Returns what
    /// changed, for the caller to tell the stack.
    pub fn notification(&mut self, packet: &[u8]) -> Option<notify::Event> {
        if self.state != State::Running {
            return None;
        }
        let event = self.reader.feed(packet)?;
        match event {
            notify::Event::Link(up) if up == self.link => return None,
            notify::Event::Link(up) => self.link = up,
            notify::Event::Speed { down, up } => self.speed = Some((down, up)),
        }
        Some(event)
    }

    /// The data of one completed transfer of the bulk IN endpoint, in the
    /// order they were posted. Every frame in it goes to `frame`.
    pub fn receive(&mut self, transfer: &[u8], mut frame: impl FnMut(&[u8])) -> Received {
        let mut out = Received::default();
        let Some(info) = self.info().copied() else {
            return out;
        };
        if info.ncm.is_none() {
            match self.ecm.receive(transfer) {
                ecm::Received::Frame(bytes) => {
                    out.frames = 1;
                    frame(bytes);
                }
                ecm::Received::Dropped => out.dropped = 1,
                ecm::Received::Empty => {}
            }
            return out;
        }
        // A device that sends more than it was told gets nothing read past it.
        if transfer.len() > info.receive_bytes() {
            out.fault = Some(ncm::Fault::BlockLength);
            return out;
        }
        // A packet of no bytes after a block of the largest size.
        if transfer.is_empty() {
            return out;
        }
        let mut datagrams = ncm::datagrams(transfer);
        for bytes in datagrams.by_ref() {
            out.frames += 1;
            frame(bytes);
        }
        out.dropped = datagrams.dropped();
        out.fault = datagrams.fault();
        out
    }

    /// Puts the next of `frames` into one transfer in `out`, which holds
    /// [`Info::send_bytes`]: one frame for ECM, as many as fit for NCM.
    /// `None`: nothing to send (not running, `out` too short, or no frame);
    /// a `Transfer` of length 0 says that the frames it counts were no frames.
    pub fn send<'f>(&mut self, out: &mut [u8], frames: impl IntoIterator<Item = &'f [u8]>) -> Option<Transfer> {
        let info = *self.info()?;
        if out.len() < info.send_bytes() {
            return None;
        }
        let (_, packet) = info.bulk_out();
        let mut frames = frames.into_iter();
        let mut done = 0;
        let nothing = |done| (done != 0).then_some(Transfer { length: 0, zero_packet: false, frames: done });
        let Some(parameters) = info.ncm else {
            for frame in frames {
                done += 1;
                if (FRAME_MIN..=FRAME_MAX).contains(&frame.len()) {
                    out[..frame.len()].copy_from_slice(frame);
                    let zero_packet = ecm::needs_zero_packet(frame.len(), packet);
                    return Some(Transfer { length: frame.len(), zero_packet, frames: done });
                }
            }
            return nothing(done);
        };
        let mut builder = ncm::Builder::new(out, parameters)?;
        loop {
            match frames.next().map(|f| builder.push(f)) {
                Some(ncm::Push::Taken | ncm::Push::Bad) => done += 1,
                Some(ncm::Push::Full) | None => break,
            }
        }
        match builder.finish(self.sequence, packet) {
            Some(length) => {
                self.sequence = self.sequence.wrapping_add(1);
                Some(Transfer { length, zero_packet: false, frames: done })
            }
            None => nothing(done),
        }
    }
}
