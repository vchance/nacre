//! The common-configuration sequence (virtio 1.2, section 4.1.4.3) for any
//! number of queues. A fake BAR is the device in tests.

/// Device status bit (virtio 1.2, section 2.1).
pub const ACKNOWLEDGE: u8 = 1;
/// Device status bit (virtio 1.2, section 2.1).
pub const DRIVER: u8 = 2;
/// Device status bit (virtio 1.2, section 2.1).
pub const DRIVER_OK: u8 = 4;
/// Device status bit (virtio 1.2, section 2.1).
pub const FEATURES_OK: u8 = 8;
/// Device status bit (virtio 1.2, section 2.1).
pub const FAILED: u8 = 128;

/// Bytes a common-configuration region needs, including the queue addresses.
pub const BAR_BYTES: usize = 0x38;
/// Queues the fake device has. A driver may program fewer.
pub const MAX_QUEUES: usize = 8;

const DEVICE_FEATURE_SELECT: usize = 0x00;
const DEVICE_FEATURE: usize = 0x04;
const DRIVER_FEATURE_SELECT: usize = 0x08;
const DRIVER_FEATURE: usize = 0x0c;
const MSIX_CONFIG: usize = 0x10;
const DEVICE_STATUS: usize = 0x14;
const QUEUE_SELECT: usize = 0x16;
const QUEUE_SIZE: usize = 0x18;
const QUEUE_MSIX_VECTOR: usize = 0x1a;
const QUEUE_ENABLE: usize = 0x1c;
const QUEUE_NOTIFY_OFF: usize = 0x1e;
const QUEUE_DESC: usize = 0x20;
const QUEUE_DRIVER: usize = 0x28;
const QUEUE_DEVICE: usize = 0x30;

/// Word access to a BAR. Offsets are bytes.
pub trait Regs {
    /// Reads four bytes.
    fn read32(&self, offset: usize) -> u32;
    /// Writes four bytes.
    fn write32(&mut self, offset: usize, value: u32);
    /// Reads two bytes.
    fn read16(&self, offset: usize) -> u16;
    /// Writes two bytes.
    fn write16(&mut self, offset: usize, value: u16);
    /// Reads one byte.
    fn read8(&self, offset: usize) -> u8;
    /// Writes one byte.
    fn write8(&mut self, offset: usize, value: u8);
    /// Reads eight bytes.
    fn read64(&self, offset: usize) -> u64;
    /// Writes eight bytes.
    fn write64(&mut self, offset: usize, value: u64);
}

/// Where one queue is placed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Queue {
    /// Descriptors.
    pub desc: u64,
    /// Available ring.
    pub driver: u64,
    /// Used ring.
    pub device: u64,
    /// Entries, a power of two, no larger than the device offered.
    pub size: u16,
}

/// Why [`bring_up`] stopped. The status is `FAILED` and the queue named, and
/// every queue after it, is not enabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BringUp<E> {
    /// The driver's own check refused the device's features.
    Refused(E),
    /// The device did not keep `FEATURES_OK`.
    FeaturesNotAccepted,
    /// Queue `n` has a size the device cannot take, or did not enable.
    Queue(u16),
}

/// Negotiates, programs `queues` (queue `i` gets `queues[i]`) and sets
/// `DRIVER_OK`. `negotiate` gets the device's feature bits and returns the
/// ones to write, or the driver's reason for refusing. On refusal the status
/// is `FAILED`. On success, the feature bits that were written.
pub fn bring_up<E>(
    bar: &mut impl Regs,
    negotiate: impl FnOnce(u64) -> Result<u64, E>,
    queues: &[Queue],
) -> Result<u64, BringUp<E>> {
    bar.write8(DEVICE_STATUS, 0);
    bar.write8(DEVICE_STATUS, ACKNOWLEDGE);
    bar.write8(DEVICE_STATUS, ACKNOWLEDGE | DRIVER);
    let offered = read_features(bar);
    let wanted = match negotiate(offered) {
        Ok(wanted) => wanted,
        Err(reason) => {
            bar.write8(DEVICE_STATUS, FAILED);
            return Err(BringUp::Refused(reason));
        }
    };
    bar.write32(DRIVER_FEATURE_SELECT, 0);
    bar.write32(DRIVER_FEATURE, wanted as u32);
    bar.write32(DRIVER_FEATURE_SELECT, 1);
    bar.write32(DRIVER_FEATURE, (wanted >> 32) as u32);
    bar.write8(DEVICE_STATUS, ACKNOWLEDGE | DRIVER | FEATURES_OK);
    if bar.read8(DEVICE_STATUS) & FEATURES_OK == 0 {
        bar.write8(DEVICE_STATUS, FAILED);
        return Err(BringUp::FeaturesNotAccepted);
    }
    for (index, queue) in queues.iter().enumerate() {
        let index = index as u16;
        bar.write16(QUEUE_SELECT, index);
        let max = bar.read16(QUEUE_SIZE);
        if queue.size == 0 || queue.size > max || !queue.size.is_power_of_two() {
            bar.write8(DEVICE_STATUS, FAILED);
            return Err(BringUp::Queue(index));
        }
        bar.write16(QUEUE_SIZE, queue.size);
        bar.write64(QUEUE_DESC, queue.desc);
        bar.write64(QUEUE_DRIVER, queue.driver);
        bar.write64(QUEUE_DEVICE, queue.device);
        bar.write16(QUEUE_ENABLE, 1);
        if bar.read16(QUEUE_ENABLE) != 1 {
            bar.write8(DEVICE_STATUS, FAILED);
            return Err(BringUp::Queue(index));
        }
    }
    bar.write8(DEVICE_STATUS, ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK);
    Ok(wanted)
}

fn read_features(bar: &mut impl Regs) -> u64 {
    bar.write32(DEVICE_FEATURE_SELECT, 0);
    let low = bar.read32(DEVICE_FEATURE);
    bar.write32(DEVICE_FEATURE_SELECT, 1);
    let high = bar.read32(DEVICE_FEATURE);
    u64::from(low) | u64::from(high) << 32
}

/// Both halves of the device feature bits. Does not change the status.
pub fn offered_features(bar: &mut impl Regs) -> u64 {
    read_features(bar)
}

/// The largest size queue `index` offers, before the driver writes a size.
/// Zero means the queue does not exist.
pub fn max_queue(bar: &mut impl Regs, index: u16) -> u16 {
    bar.write16(QUEUE_SELECT, index);
    bar.read16(QUEUE_SIZE)
}

/// `queue_notify_off` of queue `index`. Not a byte offset: the notify
/// address is this times the capability's multiplier (virtio 1.2, section
/// 4.1.4.4).
pub fn notify_off(bar: &mut impl Regs, index: u16) -> u16 {
    bar.write16(QUEUE_SELECT, index);
    bar.read16(QUEUE_NOTIFY_OFF)
}

/// Points queue `index` at MSI-X vector `vector` (`0xffff` is none). The
/// value the device kept.
pub fn queue_vector(bar: &mut impl Regs, index: u16, vector: u16) -> u16 {
    bar.write16(QUEUE_SELECT, index);
    // queue_msix_vector, virtio 1.2 section 4.1.4.3. `0xffff` means none.
    bar.write16(QUEUE_MSIX_VECTOR, vector);
    bar.read16(QUEUE_MSIX_VECTOR)
}

/// Points configuration-change interrupts at MSI-X vector `vector` (`0xffff`
/// is none). The value the device kept.
pub fn config_vector(bar: &mut impl Regs, vector: u16) -> u16 {
    bar.write16(MSIX_CONFIG, vector);
    bar.read16(MSIX_CONFIG)
}

/// The device status byte.
pub fn status(bar: &impl Regs) -> u8 {
    bar.read8(DEVICE_STATUS)
}

/// Resets the device (virtio 1.2, section 2.4): writes 0 to the status and
/// reads it until it is 0, asking `give_up` between reads. `false` if
/// `give_up` said so first: the device did not finish its reset, and the
/// driver must not use it again. A device that finished has dropped its
/// queues, so it no longer reaches the addresses they held.
pub fn reset(bar: &mut impl Regs, mut give_up: impl FnMut() -> bool) -> bool {
    bar.write8(DEVICE_STATUS, 0);
    loop {
        if bar.read8(DEVICE_STATUS) == 0 {
            return true;
        }
        if give_up() {
            return false;
        }
    }
}

/// The driver gives up. The status becomes `FAILED` and nothing else is written.
pub fn fail(bar: &mut impl Regs) {
    bar.write8(DEVICE_STATUS, FAILED);
}

/// One queue of the fake device: the registers from `queue_size` on.
#[derive(Clone, Debug)]
struct FakeQueue {
    /// Bytes 0x18..0x38 of the common configuration.
    bytes: [u8; BAR_BYTES - QUEUE_SIZE],
    max: u16,
    size_written: bool,
    desc: bool,
    driver: bool,
    device: bool,
}

impl FakeQueue {
    fn new(max: u16) -> Self {
        let mut queue = Self {
            bytes: [0; BAR_BYTES - QUEUE_SIZE],
            max,
            size_written: false,
            desc: false,
            driver: false,
            device: false,
        };
        queue.reset();
        queue
    }

    fn reset(&mut self) {
        // Only what a reset changes: the other registers keep their values.
        self.bytes[..2].copy_from_slice(&self.max.to_le_bytes());
        let at = QUEUE_ENABLE - QUEUE_SIZE;
        self.bytes[at..at + 2].copy_from_slice(&0u16.to_le_bytes());
        self.size_written = false;
        self.desc = false;
        self.driver = false;
        self.device = false;
    }

    fn addresses_set(&self) -> bool {
        self.size_written && self.desc && self.driver && self.device
    }
}

/// A common-configuration region that behaves as a device: feature reads
/// follow the select, `FEATURES_OK` sticks only for a subset, and a queue
/// enables only after its size and three addresses are written. Queue
/// registers belong to the queue `queue_select` names; a select past the
/// last queue reads zero and ignores writes.
#[derive(Clone, Debug)]
pub struct Bar {
    bytes: [u8; QUEUE_SIZE],
    device_features: u64,
    /// Both halves. The register itself holds only the half last written.
    driver_features: u64,
    queues: [FakeQueue; MAX_QUEUES],
    count: usize,
    /// A write of 0 to the status leaves it as it was: a device that never
    /// finishes its reset.
    stuck: bool,
}

impl Bar {
    /// A device with one queue. `device_features` is what a feature read
    /// returns. `max_queue` is the queue size a read returns until the
    /// driver writes one.
    pub fn new(device_features: u64, max_queue: u16) -> Self {
        Self::with_queues(device_features, &[max_queue])
    }

    /// A device whose queue `i` offers at most `max[i]` entries. At most
    /// [`MAX_QUEUES`] are kept.
    pub fn with_queues(device_features: u64, max: &[u16]) -> Self {
        let count = max.len().min(MAX_QUEUES);
        Self {
            bytes: [0; QUEUE_SIZE],
            device_features,
            driver_features: 0,
            queues: core::array::from_fn(|i| FakeQueue::new(if i < count { max[i] } else { 0 })),
            count,
            stuck: false,
        }
    }

    /// From now on the device never finishes a reset.
    pub fn never_reset(&mut self) {
        self.stuck = true;
    }

    /// The device-status byte.
    pub fn status(&self) -> u8 {
        self.read8(DEVICE_STATUS)
    }

    /// Queue 0 has been enabled.
    pub fn queue_enabled(&self) -> bool {
        self.enabled(0)
    }

    /// Queue `index` has been enabled.
    pub fn enabled(&self, index: usize) -> bool {
        let at = QUEUE_ENABLE - QUEUE_SIZE;
        self.queues.get(index).is_some_and(|q| q.bytes[at..at + 2] == [1, 0])
    }

    fn subset(&self) -> bool {
        self.driver_features & !self.device_features == 0
    }

    fn selected(&self) -> Option<usize> {
        let select = usize::from(u16::from_le_bytes([
            self.bytes[QUEUE_SELECT],
            self.bytes[QUEUE_SELECT + 1],
        ]));
        (select < self.count).then_some(select)
    }

    fn load32(&self, offset: usize) -> u32 {
        let bytes: [u8; 4] = self.bytes[offset..offset + 4].try_into().unwrap_or([0; 4]);
        u32::from_le_bytes(bytes)
    }

    fn store32(&mut self, offset: usize, value: u32) {
        self.bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn read_queue(&self, offset: usize, width: usize) -> u64 {
        let Some(index) = self.selected() else { return 0 };
        let at = offset - QUEUE_SIZE;
        let mut value = [0u8; 8];
        value[..width].copy_from_slice(&self.queues[index].bytes[at..at + width]);
        u64::from_le_bytes(value)
    }

    fn write_queue(&mut self, offset: usize, width: usize, value: u64) {
        let Some(index) = self.selected() else { return };
        let queue = &mut self.queues[index];
        let at = offset - QUEUE_SIZE;
        queue.bytes[at..at + width].copy_from_slice(&value.to_le_bytes()[..width]);
    }
}

impl Regs for Bar {
    fn read32(&self, offset: usize) -> u32 {
        if offset == DEVICE_FEATURE {
            let select = self.load32(DEVICE_FEATURE_SELECT);
            return if select == 0 {
                self.device_features as u32
            } else {
                (self.device_features >> 32) as u32
            };
        }
        if offset >= QUEUE_SIZE {
            return self.read_queue(offset, 4) as u32;
        }
        self.load32(offset)
    }

    fn write32(&mut self, offset: usize, value: u32) {
        if offset == DRIVER_FEATURE {
            let select = self.load32(DRIVER_FEATURE_SELECT);
            if select == 0 {
                self.driver_features = self.driver_features & !0xffff_ffff | u64::from(value);
            } else {
                self.driver_features = self.driver_features & 0xffff_ffff | u64::from(value) << 32;
            }
        }
        if offset >= QUEUE_SIZE {
            self.write_queue(offset, 4, u64::from(value));
        } else {
            self.store32(offset, value);
        }
    }

    fn read16(&self, offset: usize) -> u16 {
        if offset >= QUEUE_SIZE {
            return self.read_queue(offset, 2) as u16;
        }
        u16::from_le_bytes([self.bytes[offset], self.bytes[offset + 1]])
    }

    fn write16(&mut self, offset: usize, value: u16) {
        if offset < QUEUE_SIZE {
            self.bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
            return;
        }
        let Some(index) = self.selected() else { return };
        let queue = &mut self.queues[index];
        if offset == QUEUE_ENABLE && value == 1 && !queue.addresses_set() {
            return;
        }
        if offset == QUEUE_SIZE {
            if value == 0 || value > queue.max || !value.is_power_of_two() {
                return;
            }
            queue.size_written = true;
        }
        self.write_queue(offset, 2, u64::from(value));
    }

    fn read8(&self, offset: usize) -> u8 {
        self.bytes[offset]
    }

    fn write8(&mut self, offset: usize, value: u8) {
        if offset == DEVICE_STATUS && value & FEATURES_OK != 0 && !self.subset() {
            self.bytes[offset] = value & !FEATURES_OK;
            return;
        }
        if offset == DEVICE_STATUS && value == 0 {
            if self.stuck {
                return;
            }
            self.driver_features = 0;
            for queue in &mut self.queues {
                queue.reset();
            }
        }
        self.bytes[offset] = value;
    }

    fn read64(&self, offset: usize) -> u64 {
        let low = self.read32(offset);
        let high = self.read32(offset + 4);
        u64::from(low) | u64::from(high) << 32
    }

    fn write64(&mut self, offset: usize, value: u64) {
        self.write32(offset, value as u32);
        self.write32(offset + 4, (value >> 32) as u32);
        if let Some(index) = self.selected() {
            let queue = &mut self.queues[index];
            match offset {
                QUEUE_DESC => queue.desc = true,
                QUEUE_DRIVER => queue.driver = true,
                QUEUE_DEVICE => queue.device = true,
                _ => {}
            }
        }
    }
}
