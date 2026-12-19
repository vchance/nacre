//! The common-configuration sequence (virtio 1.2, section 4.1.4.3).
//! A fake BAR is the device. The test checks that one queue becomes ready,
//! or that a refused device never enables it.

use crate::admit::{features_of, Mark, Offer, Refuse};
use crate::virtio::{
    ACKNOWLEDGE, DRIVER, DRIVER_OK, FAILED, FEATURES_OK,
};

/// Bytes a common-configuration region needs, including the queue addresses.
pub const BAR_BYTES: usize = 0x38;

const DEVICE_FEATURE_SELECT: usize = 0x00;
const DEVICE_FEATURE: usize = 0x04;
const DRIVER_FEATURE_SELECT: usize = 0x08;
const DRIVER_FEATURE: usize = 0x0c;
const DEVICE_STATUS: usize = 0x14;
const QUEUE_SELECT: usize = 0x16;
const QUEUE_SIZE: usize = 0x18;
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

/// Where the one queue was placed, once the device has enabled it.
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

/// Programs queue 0 at `queue` and sets `DRIVER_OK`. On refusal the status
/// is `FAILED` and the queue is not enabled.
pub fn bring_up(bar: &mut impl Regs, mark: Mark, offer: Offer, queue: Queue) -> Result<(), Refuse> {
    bar.write8(DEVICE_STATUS, 0);
    bar.write8(DEVICE_STATUS, ACKNOWLEDGE);
    bar.write8(DEVICE_STATUS, ACKNOWLEDGE | DRIVER);
    let offered = read_features(bar);
    // The logical size and the writeback byte are not in this region.
    // The caller read them from the device configuration.
    let decided = features_of(mark, Offer { features: offered, ..offer });
    let Ok(negotiated) = decided else {
        bar.write8(DEVICE_STATUS, FAILED);
        return decided.map(drop);
    };
    bar.write32(DRIVER_FEATURE_SELECT, 0);
    bar.write32(DRIVER_FEATURE, negotiated.features as u32);
    bar.write32(DRIVER_FEATURE_SELECT, 1);
    bar.write32(DRIVER_FEATURE, (negotiated.features >> 32) as u32);
    bar.write8(DEVICE_STATUS, ACKNOWLEDGE | DRIVER | FEATURES_OK);
    if bar.read8(DEVICE_STATUS) & FEATURES_OK == 0 {
        bar.write8(DEVICE_STATUS, FAILED);
        return Err(Refuse::Legacy);
    }
    bar.write16(QUEUE_SELECT, 0);
    let max = bar.read16(QUEUE_SIZE);
    if queue.size == 0 || queue.size > max || !queue.size.is_power_of_two() {
        bar.write8(DEVICE_STATUS, FAILED);
        return Err(Refuse::BlockSize);
    }
    bar.write16(QUEUE_SIZE, queue.size);
    bar.write64(QUEUE_DESC, queue.desc);
    bar.write64(QUEUE_DRIVER, queue.driver);
    bar.write64(QUEUE_DEVICE, queue.device);
    bar.write16(QUEUE_ENABLE, 1);
    if bar.read16(QUEUE_ENABLE) != 1 {
        bar.write8(DEVICE_STATUS, FAILED);
        return Err(Refuse::BlockSize);
    }
    bar.write8(DEVICE_STATUS, ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK);
    Ok(())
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

/// The largest queue 0 the device offers, before the driver writes a size.
pub fn max_queue(bar: &mut impl Regs) -> u16 {
    bar.write16(QUEUE_SELECT, 0);
    bar.read16(QUEUE_SIZE)
}

/// `queue_notify_off` for queue 0. Not a byte offset: the notify address is
/// this times the capability's multiplier (virtio 1.2, section 4.1.4.4).
pub fn notify_off(bar: &mut impl Regs) -> u16 {
    bar.write16(QUEUE_SELECT, 0);
    bar.read16(QUEUE_NOTIFY_OFF)
}

/// Points queue 0 at MSI-X vector `vector` (`0xffff` is none). The value the
/// device kept.
pub fn queue_vector(bar: &mut impl Regs, vector: u16) -> u16 {
    bar.write16(QUEUE_SELECT, 0);
    // queue_msix_vector, virtio 1.2 section 4.1.4.3. `0xffff` means none.
    bar.write16(0x1a, vector);
    bar.read16(0x1a)
}

/// The driver gives up. The status becomes `FAILED` and nothing else is written.
pub fn fail(bar: &mut impl Regs) {
    bar.write8(DEVICE_STATUS, FAILED);
}

/// A common-configuration region that behaves as a device: feature reads
/// follow the select, `FEATURES_OK` sticks only for a subset, and the queue
/// enables only after its size and three addresses are written.
#[derive(Clone, Debug)]
pub struct Bar {
    bytes: [u8; BAR_BYTES],
    device_features: u64,
    /// Both halves. The register itself holds only the half last written.
    driver_features: u64,
    max_queue: u16,
    size_written: bool,
    desc: bool,
    driver: bool,
    device: bool,
}

impl Bar {
    /// `device_features` is what a feature read returns. `max_queue` is the
    /// queue size a read returns until the driver writes one.
    pub fn new(device_features: u64, max_queue: u16) -> Self {
        let mut bar = Self {
            bytes: [0; BAR_BYTES],
            device_features,
            driver_features: 0,
            max_queue,
            size_written: false,
            desc: false,
            driver: false,
            device: false,
        };
        bar.bytes[QUEUE_SIZE..QUEUE_SIZE + 2].copy_from_slice(&max_queue.to_le_bytes());
        bar
    }

    /// The device-status byte.
    pub fn status(&self) -> u8 {
        self.read8(DEVICE_STATUS)
    }

    /// Queue 0 has been enabled.
    pub fn queue_enabled(&self) -> bool {
        self.read16(QUEUE_ENABLE) == 1
    }

    fn subset(&self) -> bool {
        self.driver_features & !self.device_features == 0
    }

    fn load32(&self, offset: usize) -> u32 {
        let bytes: [u8; 4] = self.bytes[offset..offset + 4].try_into().unwrap_or([0; 4]);
        u32::from_le_bytes(bytes)
    }

    fn store32(&mut self, offset: usize, value: u32) {
        self.bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn addresses_set(&self) -> bool {
        self.size_written && self.desc && self.driver && self.device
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
        self.store32(offset, value);
    }

    fn read16(&self, offset: usize) -> u16 {
        u16::from_le_bytes([self.bytes[offset], self.bytes[offset + 1]])
    }

    fn write16(&mut self, offset: usize, value: u16) {
        if offset == QUEUE_ENABLE && value == 1 && !self.addresses_set() {
            return;
        }
        if offset == QUEUE_SIZE {
            if value == 0 || value > self.max_queue || !value.is_power_of_two() {
                return;
            }
            self.size_written = true;
        }
        if offset == QUEUE_ENABLE {
            // Enabling is refused again if the size was not one the device took.
            if !self.size_written {
                return;
            }
        }
        self.bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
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
            self.driver_features = 0;
            self.size_written = false;
            self.desc = false;
            self.driver = false;
            self.device = false;
            self.bytes[QUEUE_ENABLE..QUEUE_ENABLE + 2].copy_from_slice(&0u16.to_le_bytes());
            self.bytes[QUEUE_SIZE..QUEUE_SIZE + 2].copy_from_slice(&self.max_queue.to_le_bytes());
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
        if offset == QUEUE_DESC {
            self.desc = true;
        } else if offset == QUEUE_DRIVER {
            self.driver = true;
        } else if offset == QUEUE_DEVICE {
            self.device = true;
        }
    }
}
