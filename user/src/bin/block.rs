//! One virtio-blk function (`docs/virtio-blk.md`). The note is a proposal,
//! and this program is not embedded: `boot::MAX_IMAGES` is 17, and once the
//! root task has given up the boot seed it has ten slots for the nine it
//! needs (`abi/CHANGELOG.md`).
//!
//! Regions `PCI_INFO` can name are checked before `PCI_CLAIM`. A missing
//! common, notify or device region is refused without spending the function.
//! The claim then maps the common and device BARs, reads the device
//! configuration, brings up queue 0, and kicks it. No request is submitted.
//! It does not bind an interrupt: the kernel has no message interrupt for a
//! driver yet (`docs/iommu.md`).
#![no_std]
#![no_main]

use nacre_blk::{
    bring_up, decide, device_config, fail, max_queue, notify_at, notify_off, offered_features,
    queue_size, virtqueue,
    BeforeClaim, Mark, Offer, Queue, Refuse, Regs, BAR_BYTES, BLK_SIZE, BLK_SIZE_AT, CONFIG_WCE,
    WRITEBACK_AT,
};
use user::{
    allocate, device_memory, dma_attach, dma_create, dma_map, map, pci_claim, pci_info, pci_virtio,
    println, BUDGET,
};

user::program!(main);

/// The device control, the slot root lends.
const CONTROL: u64 = 0;
/// One BAR is mapped here. The next BAR is 256 MiB on, so two do not meet.
const BARS: usize = 0x4000_5000_0000;
const BAR_STRIDE: usize = 256 << 20;
/// The queue, in this program and in the device's DMA space.
const QUEUE_AT: usize = 0x4000_5800_0000;
const QUEUE_IOVA: u64 = 0x1000_0000;
const PAGE: usize = 4096;

fn main(_argument: usize) {
    // The mark bits `decide` uses are `abi::dma::quality`.
    const _: () = assert!(abi::dma::quality::CONFINED == 1);
    const _: () = assert!(abi::dma::quality::WEAKER == 2);
    const _: () = assert!(abi::dma::quality::TRUSTED == 4);
    match scan() {
        Ok(what) => println!("block: {what}"),
        Err(what) => println!("block: {what}"),
    }
}

fn scan() -> Result<&'static str, &'static str> {
    let mut index = 0;
    loop {
        let Some(function) = pci_info(CONTROL, index, 0).map_err(|_| "no device control")? else {
            return Err("no virtio-blk function");
        };
        match decide(function.vendor, function.device, function.quality) {
            BeforeClaim::Refuse(Refuse::NotBlock) => index += 1,
            BeforeClaim::Refuse(_) => return Err("virtio-blk was refused before it was claimed"),
            BeforeClaim::Proceed(mark) => return bring(index, function.address, mark),
        }
    }
}

fn bring(index: usize, address: u32, mark: Mark) -> Result<&'static str, &'static str> {
    let common = region(index, 1)?;
    let notify = region(index, 2)?;
    let device = region(index, 4)?;
    if common.length < BAR_BYTES as u64 || common.offset % 4 != 0 {
        return Err("virtio-blk has no common configuration in a BAR");
    }
    if notify.length < 2 || notify.offset % 2 != 0 {
        return Err("virtio-blk has no notify region in a BAR");
    }
    if device.length == 0 || device.offset % 4 != 0 {
        return Err("virtio-blk has no device configuration in a BAR");
    }

    let (function, claimed) = pci_claim(CONTROL, address).map_err(|_| "virtio-blk could not be claimed")?;
    let common_at = map_bar(index, common.bar)?;
    let common_regs = add(common_at, common.offset).ok_or("virtio-blk common configuration is out of its BAR")?;
    let mut regs = Mmio { base: common_regs };
    if !mark_matches(mark, claimed) {
        fail(&mut regs);
        return Err("virtio-blk mark changed at the claim");
    }
    let device_at = if device.bar == common.bar {
        common_at
    } else {
        match map_bar(index, device.bar) {
            Ok(at) => at,
            Err(what) => {
                fail(&mut regs);
                return Err(what);
            }
        }
    };
    let Some(device_regs) = add(device_at, device.offset) else {
        fail(&mut regs);
        return Err("virtio-blk device configuration is out of its BAR");
    };

    let features = offered_features(&mut regs);
    let need = config_bytes(features);
    if device.length < need as u64 {
        fail(&mut regs);
        return Err("virtio-blk device configuration does not cover the fields it offers");
    }
    let mut bytes = [0u8; WRITEBACK_AT + 1];
    if features & BLK_SIZE != 0 {
        let Some(at) = device_regs.checked_add(BLK_SIZE_AT) else {
            fail(&mut regs);
            return Err("virtio-blk device configuration is out of its BAR");
        };
        bytes[BLK_SIZE_AT..BLK_SIZE_AT + 4].copy_from_slice(&read32(at).to_le_bytes());
    }
    if features & CONFIG_WCE != 0 {
        let Some(at) = device_regs.checked_add(WRITEBACK_AT) else {
            fail(&mut regs);
            return Err("virtio-blk device configuration is out of its BAR");
        };
        bytes[WRITEBACK_AT] = read8(at);
    }
    let Some((logical, writeback)) = device_config(features, &bytes[..need]) else {
        fail(&mut regs);
        return Err("virtio-blk device configuration does not cover the fields it offers");
    };

    let Some(size) = queue_size(max_queue(&mut regs)) else {
        fail(&mut regs);
        return Err("virtio-blk queue is not a size this driver can use");
    };
    let Some(layout) = virtqueue(size) else {
        fail(&mut regs);
        return Err("virtio-blk queue is not a size this driver can use");
    };
    let pages = layout.bytes.div_ceil(PAGE);
    let memory = allocate(pages).map_err(|_| "virtio-blk could not allocate its queue")?;
    map(memory, QUEUE_AT).map_err(|_| "virtio-blk could not map its queue")?;
    zero(QUEUE_AT, pages * PAGE);
    let space = dma_create(BUDGET).map_err(|_| "virtio-blk could not make a DMA space")?;
    dma_attach(space, function).map_err(|_| "virtio-blk could not attach its DMA space")?;
    dma_map(space, memory, QUEUE_IOVA, true).map_err(|_| "virtio-blk could not map its queue for the device")?;
    let queue = Queue {
        desc: QUEUE_IOVA + layout.desc,
        driver: QUEUE_IOVA + layout.driver,
        device: QUEUE_IOVA + layout.device,
        size,
    };
    bring_up(
        &mut regs,
        mark,
        Offer { features, logical, writeback },
        queue,
    )
    .map_err(|_| "virtio-blk was refused after it was claimed")?;
    let Some(slot) = notify_at(notify_off(&mut regs), notify.multiplier, notify.length) else {
        fail(&mut regs);
        return Err("virtio-blk notify region does not cover queue 0");
    };
    let notify_at_bar = if notify.bar == common.bar {
        common_at
    } else if notify.bar == device.bar {
        device_at
    } else {
        match map_bar(index, notify.bar) {
            Ok(at) => at,
            Err(what) => {
                fail(&mut regs);
                return Err(what);
            }
        }
    };
    let Some(notify_regs) = add(notify_at_bar, notify.offset).and_then(|base| base.checked_add(slot as usize))
    else {
        fail(&mut regs);
        return Err("virtio-blk notify region does not cover queue 0");
    };
    // An empty kick. The queue has no request yet. Virtio allows a
    // gratuitous available-buffer notification.
    write16(notify_regs, 0);
    Ok("virtio-blk queue 0 is ready and was kicked")
}

fn region(index: usize, which: u64) -> Result<user::VirtioRegion, &'static str> {
    match pci_virtio(CONTROL, index, which) {
        Ok(Some(region)) => Ok(region),
        Ok(None) => Err("virtio-blk was refused before it was claimed"),
        Err(_) => Err("no device control"),
    }
}

fn mark_matches(mark: Mark, quality: u64) -> bool {
    let bits = quality
        & (abi::dma::quality::CONFINED | abi::dma::quality::WEAKER | abi::dma::quality::TRUSTED);
    match mark {
        Mark::Confined => bits == abi::dma::quality::CONFINED,
        Mark::Weaker => bits == abi::dma::quality::CONFINED | abi::dma::quality::WEAKER,
        Mark::Trusted => bits == abi::dma::quality::TRUSTED,
    }
}

/// How many device-configuration bytes an offered feature makes this driver read.
fn config_bytes(features: u64) -> usize {
    if features & CONFIG_WCE != 0 {
        WRITEBACK_AT + 1
    } else if features & BLK_SIZE != 0 {
        BLK_SIZE_AT + 4
    } else {
        0
    }
}

fn add(base: usize, offset: u64) -> Option<usize> {
    base.checked_add(usize::try_from(offset).ok()?)
}

fn map_bar(index: usize, bar: u8) -> Result<usize, &'static str> {
    let function = match pci_info(CONTROL, index, bar as usize) {
        Ok(Some(function)) => function,
        Ok(None) => return Err("virtio-blk lost its function"),
        Err(_) => return Err("no device control"),
    };
    let (base, pages) = function.bar;
    if base == 0 || pages == 0 {
        return Err("virtio-blk BAR was not measured");
    }
    let bytes = pages.checked_mul(PAGE).ok_or("virtio-blk BAR is too large")?;
    if bytes > BAR_STRIDE {
        return Err("virtio-blk BAR is too large");
    }
    let at = BARS + usize::from(bar) * BAR_STRIDE;
    let memory = device_memory(CONTROL, base, pages).map_err(|_| "virtio-blk could not take its BAR")?;
    map(memory, at).map_err(|_| "virtio-blk could not map its BAR")?;
    Ok(at)
}

/// The common configuration, mapped uncached. A 64-bit field is two 32-bit
/// accesses, which is what virtio PCI requires of a 64-bit register.
struct Mmio {
    base: usize,
}

impl Regs for Mmio {
    fn read32(&self, offset: usize) -> u32 {
        // SAFETY: a 4-byte field of the common configuration. `base` is that
        // region, mapped uncached, and it starts 4-byte aligned.
        unsafe { ((self.base + offset) as *const u32).read_volatile() }
    }

    fn write32(&mut self, offset: usize, value: u32) {
        // SAFETY: as in `read32`.
        unsafe { ((self.base + offset) as *mut u32).write_volatile(value) }
    }

    fn read16(&self, offset: usize) -> u16 {
        // SAFETY: a 2-byte field of the common configuration, at a 2-byte
        // aligned offset of a 4-byte aligned region.
        unsafe { ((self.base + offset) as *const u16).read_volatile() }
    }

    fn write16(&mut self, offset: usize, value: u16) {
        // SAFETY: as in `read16`.
        unsafe { ((self.base + offset) as *mut u16).write_volatile(value) }
    }

    fn read8(&self, offset: usize) -> u8 {
        // SAFETY: one byte of the common configuration, mapped uncached at `base`.
        unsafe { ((self.base + offset) as *const u8).read_volatile() }
    }

    fn write8(&mut self, offset: usize, value: u8) {
        // SAFETY: as in `read8`.
        unsafe { ((self.base + offset) as *mut u8).write_volatile(value) }
    }

    fn read64(&self, offset: usize) -> u64 {
        let low = self.read32(offset);
        let high = self.read32(offset + 4);
        u64::from(low) | u64::from(high) << 32
    }

    fn write64(&mut self, offset: usize, value: u64) {
        self.write32(offset, value as u32);
        self.write32(offset + 4, (value >> 32) as u32);
    }
}

fn read32(at: usize) -> u32 {
    // SAFETY: a 4-byte field of the device configuration, mapped uncached
    // at `at`, which is 4-byte aligned.
    unsafe { (at as *const u32).read_volatile() }
}

fn write16(at: usize, value: u16) {
    // SAFETY: a 2-byte notify register, mapped uncached at `at`, which is
    // 2-byte aligned.
    unsafe { (at as *mut u16).write_volatile(value) }
}

fn read8(at: usize) -> u8 {
    // SAFETY: one byte of the device configuration, mapped uncached at `at`.
    unsafe { (at as *const u8).read_volatile() }
}

fn zero(at: usize, bytes: usize) {
    // SAFETY: `bytes` of this program's queue, mapped at `at`. The device
    // is not `DRIVER_OK`, so it is not using the queue yet.
    unsafe { core::ptr::write_bytes(at as *mut u8, 0, bytes) }
}
