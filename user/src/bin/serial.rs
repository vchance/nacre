//! Takes the first serial port as a driver would (`docs/devices.md`): asks for
//! its registers (AArch64) or I/O ports (x86-64) and its interrupt with the
//! device control in slot 0 (lent by root), and lets the port's transmit interrupt, which
//! needs nothing from outside the machine, wake it twice. Then gives the port
//! up and touches it once more, which must end this program.
//!
//! Before that, on x86-64, it takes a PCI device that does DMA, if the
//! machine has the test device (`mod dma`, `docs/iommu.md`).
//!
//! Where the port is, root does not say yet (it has no device tree or ACPI
//! tables to read): this program tries the places it has on the machines the
//! tests use.
//!
//! The kernel prints to the same port, which is allowed: this program only
//! adds a NUL byte, to have something transmitted, and interrupt enables.
#![no_std]
#![no_main]

use user::{
    BUDGET, Error, clock, create_notification, delete, device_memory, interrupt_ack,
    interrupt_bind, interrupt_create, ports_create, println, wait_until,
};

/// The device control.
const CONTROL: u64 = 0;
/// How long to wait for an interrupt.
const PATIENCE_NS: u64 = 5_000_000_000;

#[cfg(target_arch = "aarch64")]
mod port {
    use user::mapping::Spot;
    use user::{Error, delete, map};

    const AT: Spot = user::spot!(0x2000_0000, 4096);
    pub(super) const SPOTS: &[Spot] = &[AT];
    const DR: usize = 0x00;
    const IMSC: usize = 0x38;
    const ICR: usize = 0x44;
    const TRANSMIT: u32 = 1 << 5;
    /// The kernel's own RAM and interrupt controller on QEMU `virt`.
    pub const REFUSED_MEMORY: [usize; 2] = [0x4000_0000, 0x0800_0000];
    /// The timer's interrupt.
    pub const REFUSED_LINE: u64 = 27;

    fn write(register: usize, value: u32) {
        // SAFETY: a register of the PL011, mapped at `AT` as device memory.
        unsafe { ((AT.here() + register) as *mut u32).write_volatile(value) };
    }

    /// The first PL011 and its interrupt: on QEMU `virt`, and on a
    /// Raspberry Pi 4, where the first of those addresses is RAM.
    const PORTS: [(usize, u64); 2] = [(0x0900_0000, 33), (0xfe20_1000, 153)];

    pub fn take(control: u64) -> Result<(u64, u64), Error> {
        let mut refused = Error::Invalid;
        for (base, line) in PORTS {
            match super::device_memory(control, base, 1) {
                Ok(memory) => {
                    map(memory, AT.at(4096))?;
                    write(IMSC, 0);
                    return Ok((memory, line));
                }
                Err(error) => refused = error,
            }
        }
        Err(refused)
    }

    /// Ports are x86's alone.
    pub fn check_refusals(control: u64) -> bool {
        super::ports_create(control, 0x3f8, 8) == Err(Error::Invalid)
    }

    pub fn transmit_interrupt_on() {
        write(ICR, TRANSMIT);
        write(IMSC, TRANSMIT);
        write(DR, 0);
    }

    pub fn transmit_interrupt_off() {
        write(IMSC, 0);
        write(ICR, TRANSMIT);
    }

    pub fn give_up(memory: u64) -> Result<(), Error> {
        delete(memory)
    }

    /// Faults if the registers are no longer mapped.
    pub fn touch() {
        write(IMSC, 0);
    }
}

#[cfg(target_arch = "x86_64")]
mod port {
    use core::arch::asm;

    use user::{Error, delete};

    const BASE: u16 = 0x3f8;
    const DATA: u16 = BASE;
    const INTERRUPT_ENABLE: u16 = BASE + 1;
    const IDENTIFY: u16 = BASE + 2;
    const MODEM_CONTROL: u16 = BASE + 4;
    /// Ordinary RAM, and the I/O APIC.
    pub const REFUSED_MEMORY: [usize; 2] = [0x10_0000, 0xfec0_0000];
    /// The legacy timer's line, on a PC.
    pub const REFUSED_LINE: u64 = 2;

    fn write(port: u16, value: u8) {
        // SAFETY: a port this program holds, or one whose refusal, a fault,
        // is what is being tested; no memory is touched.
        unsafe { asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack)) };
    }

    fn read(port: u16) -> u8 {
        let value: u8;
        // SAFETY: as for `write`.
        unsafe { asm!("in al, dx", in("dx") port, out("al") value, options(nomem, nostack)) };
        value
    }

    pub fn take(control: u64) -> Result<(u64, u64), Error> {
        let ports = super::ports_create(control, BASE, 8)?;
        write(INTERRUPT_ENABLE, 0);
        // Data terminal ready, request to send, and OUT2, which a PC wires
        // to let the port's interrupt out.
        write(MODEM_CONTROL, 0x0b);
        // COM1's ISA interrupt request, which no machine here moves.
        Ok((ports, 4))
    }

    /// The interrupt controller's ports are the kernel's.
    pub fn check_refusals(control: u64) -> bool {
        super::ports_create(control, 0x20, 2) == Err(Error::NotPermitted)
    }

    pub fn transmit_interrupt_on() {
        write(DATA, 0);
        // "Transmitter empty", which it is at once or soon.
        write(INTERRUPT_ENABLE, 0b10);
    }

    pub fn transmit_interrupt_off() {
        // Reading the identification clears the transmit interrupt.
        read(IDENTIFY);
        write(INTERRUPT_ENABLE, 0);
    }

    pub fn give_up(ports: u64) -> Result<(), Error> {
        delete(ports)
    }

    /// Faults if the ports are no longer this program's.
    pub fn touch() {
        read(IDENTIFY);
    }
}

user::program!(main);

/// A PCI device that reads and writes memory by itself, taken as its driver
/// would (`docs/iommu.md`): QEMU's `edu`, if the machine has one. Its
/// transfers inside a window of its DMA space must arrive, and those outside
/// must be refused by the IOMMU and counted; with no IOMMU it is handed out
/// only if the boot options name it, and is then given physical addresses.
#[cfg(target_arch = "x86_64")]
mod dma {
    use abi::dma::quality;
    use user::mapping::Spot;
    use user::{
        BUDGET, Error, allocate, clock, delete, device_memory, dma_attach, dma_create, dma_info,
        dma_map, dma_physical, dma_unmap, map, pci_claim, pci_info, println,
    };

    /// Where its registers and the page it transfers are mapped.
    const REGISTERS: Spot = user::spot!(0x3000_0000, 1 << 20);
    const PAGE_AT: Spot = user::spot!(0x3800_0000, BYTES);
    const COPY_AT: Spot = PAGE_AT.after::<BYTES>();
    pub(super) const SPOTS: &[Spot] = &[REGISTERS, PAGE_AT, COPY_AT];
    /// The window's address in the device's space, and one outside it: both
    /// below the 256 MiB the device can address.
    const WINDOW: u64 = 0x10_0000;
    const COPY_WINDOW: u64 = WINDOW + BYTES as u64;
    const OUTSIDE: u64 = 0x20_0000;
    /// The device's own buffer, as it addresses it.
    const BUFFER: u64 = 0x4_0000;
    const BYTES: usize = 4096;
    /// The most a transfer may take (the device waits 100 ms before each).
    const PATIENCE_NS: u64 = 10_000_000_000;

    fn read(register: usize) -> u32 {
        // SAFETY: a register of the device, in its BAR mapped at `REGISTERS`.
        unsafe { ((REGISTERS.here() + register) as *const u32).read_volatile() }
    }

    fn write(register: usize, value: u64) {
        // SAFETY: as in `read`; the registers from 0x80 on are 8 bytes wide.
        unsafe {
            if register >= 0x80 {
                ((REGISTERS.here() + register) as *mut u64).write_volatile(value);
            } else {
                ((REGISTERS.here() + register) as *mut u32).write_volatile(value as u32);
            }
        }
    }

    fn page_at(at: usize) -> &'static [core::sync::atomic::AtomicU8; BYTES] {
        // SAFETY: a page of this program's, mapped at `at` before this is
        // called and never unmapped; the device may write it meanwhile,
        // which atomics allow.
        unsafe { &*(at as *const [core::sync::atomic::AtomicU8; BYTES]) }
    }

    fn fill_at(at: usize, value: impl Fn(usize) -> u8) {
        for (i, byte) in page_at(at).iter().enumerate() {
            byte.store(value(i), core::sync::atomic::Ordering::Relaxed);
        }
    }

    fn fill(value: impl Fn(usize) -> u8) {
        fill_at(PAGE_AT.here(), value);
    }

    fn holds_at(at: usize, value: impl Fn(usize) -> u8) -> bool {
        page_at(at)
            .iter()
            .enumerate()
            .all(|(i, byte)| byte.load(core::sync::atomic::Ordering::Relaxed) == value(i))
    }

    fn holds(value: impl Fn(usize) -> u8) -> bool {
        holds_at(PAGE_AT.here(), value)
    }

    /// One transfer between memory at `address`, as the device addresses it,
    /// and the device's buffer: `false` if it did not end in time.
    fn transfer(address: u64, to_memory: bool) -> bool {
        if to_memory {
            write(0x80, BUFFER);
            write(0x88, address);
        } else {
            write(0x80, address);
            write(0x88, BUFFER);
        }
        write(0x90, BYTES as u64);
        write(0x98, if to_memory { 3 } else { 1 });
        let give_up = clock() + PATIENCE_NS;
        while read(0x98) & 1 != 0 {
            if clock() > give_up {
                return false;
            }
        }
        true
    }

    fn pattern(i: usize) -> u8 {
        (i * 7 + 3) as u8
    }

    pub fn run(control: u64) -> Result<(), Error> {
        let mut found = None;
        let mut index = 0;
        while let Some(function) = pci_info(control, index, 0)? {
            if (function.vendor, function.device) == (0x1234, 0x11e8) {
                found = Some(function);
            }
            index += 1;
        }
        let Some(function) = found else {
            println!("dma: {index} PCI functions, no test device among them");
            return Ok(());
        };
        if function.quality & (quality::CONFINED | quality::TRUSTED) == 0 {
            if pci_claim(control, function.address).err() != Some(Error::NotPermitted) {
                println!("dma: WRONG, a device that is not handed out was handed out");
            }
            println!("dma: the test device is not handed out (reason {})", function.reason);
            return Ok(());
        }
        let (device, mark) = pci_claim(control, function.address)?;
        if pci_claim(control, function.address).is_ok() {
            println!("dma: WRONG, the device was handed out twice");
        }
        // Its registers: the BAR is measured when it is handed out.
        let (base, pages) = pci_info(control, index_of(control, function.address)?, 0)?
            .ok_or(Error::Invalid)?
            .bar;
        let registers = device_memory(control, base, pages)?;
        map(registers, REGISTERS.at(pages * 4096))?;
        if read(0) != 0x0100_00ed {
            println!("dma: WRONG, the device does not answer as edu does");
        }
        let memory = allocate(1)?;
        map(memory, PAGE_AT.at(BYTES))?;

        if mark & quality::TRUSTED != 0 {
            println!("dma: test device handed out TRUSTED: no IOMMU confines it");
            if dma_create(BUDGET).and_then(|space| dma_attach(space, device)).is_ok() {
                println!("dma: WRONG, a trusted device was attached to a space");
            }
            let address = dma_physical(device, memory, 0)?;
            if address >= 1 << 28 {
                println!("dma: its page is beyond the 256 MiB the device reaches: no transfer");
                return Ok(());
            }
            fill(pattern);
            let out = transfer(address, false);
            fill(|_| 0);
            if out && transfer(address, true) && holds(pattern) {
                println!("dma: trusted: 4096 bytes out and back by physical address");
            } else {
                println!("dma: WRONG, the trusted transfer did not arrive");
            }
            return delete(device);
        }

        let weaker = mark & quality::WEAKER != 0;
        println!(
            "dma: test device handed out confined{}",
            if weaker { ", WEAKER: interrupts are not remapped" } else { "" }
        );
        if dma_physical(device, memory, 0) != Err(Error::NotPermitted) {
            println!("dma: WRONG, a confined device's holder was told a physical address");
        }
        let space = dma_create(BUDGET)?;
        dma_attach(space, device)?;
        dma_map(space, memory, WINDOW, true)?;
        fill(pattern);
        let out = transfer(WINDOW, false);
        fill(|_| 0);
        let (_, before, windows) = dma_info(device)?;
        if out && transfer(WINDOW, true) && holds(pattern) && before == 0 && windows == 1 {
            println!("dma: inside its window: 4096 bytes out and back, no fault");
        } else {
            println!("dma: WRONG, the transfer inside the window: {before} faults");
        }
        // The same page, read-only, and a second page the device may write.
        // A read of the first is copied onto the second; a write to the first
        // is refused and the page keeps what the processor stored.
        let copy = allocate(1)?;
        map(copy, COPY_AT.at(BYTES))?;
        dma_unmap(space, WINDOW)?;
        dma_map(space, memory, WINDOW, false)?;
        dma_map(space, copy, COPY_WINDOW, true)?;
        fill(pattern);
        fill_at(COPY_AT.here(), |_| 0);
        let read = transfer(WINDOW, false);
        let copied = transfer(COPY_WINDOW, true);
        let (_, read_faults, windows) = dma_info(device)?;
        // Read before the processor stores over the source: that store is
        // what a refused write must leave in place.
        let source = holds(pattern);
        let destination = holds_at(COPY_AT.here(), pattern);
        fill(|_| 0xa5);
        // QEMU 11 fills its IOTLB on the read and, on a write that hits it,
        // drops the write in the memory layer without recording a fault
        // (`vtd_do_iommu_translate` returns the cached permissions and does
        // not report). Mapping the window again invalidates that entry, so
        // the write is walked and the refusal is counted. Hardware checks
        // the permission on the hit and records the fault either way.
        dma_unmap(space, WINDOW)?;
        dma_map(space, memory, WINDOW, false)?;
        let write = transfer(WINDOW, true);
        let (_, wrote, _) = dma_info(device)?;
        if read
            && copied
            && write
            && source
            && destination
            && read_faults == before
            && wrote > read_faults
            && holds(|_| 0xa5)
            && windows == 2
        {
            println!("dma: a read-only window was read through, and a write to it was refused");
        } else {
            println!(
                "dma: WRONG, the read-only window: faults {read_faults}, {wrote}; {windows} windows"
            );
        }
        dma_unmap(space, WINDOW)?;
        dma_unmap(space, COPY_WINDOW)?;
        // Outside the window: the device is refused, and that is counted.
        if !transfer(OUTSIDE, true) {
            println!("dma: WRONG, the refused transfer did not end");
        }
        let (_, outside, _) = dma_info(device)?;
        // And inside it once it is gone: the page keeps what it has.
        fill(|_| 0x5a);
        if !transfer(WINDOW, true) {
            println!("dma: WRONG, the refused transfer did not end");
        }
        let (_, after, windows) = dma_info(device)?;
        if outside > wrote && after > outside && holds(|_| 0x5a) && windows == 0 {
            println!("dma: outside its window and after the unmap: refused and counted");
        } else {
            println!("dma: WRONG, faults {wrote}, {outside}, {after}; {windows} windows");
        }
        delete(device)?;
        delete(space)?;
        // Nothing resets the device, so it is not handed out a second time.
        if pci_claim(control, function.address).err() != Some(Error::NotPermitted) {
            println!("dma: WRONG, the device was handed out again");
        }
        Ok(())
    }

    fn index_of(control: u64, address: u32) -> Result<usize, Error> {
        let mut index = 0;
        while let Some(function) = pci_info(control, index, 0)? {
            if function.address == address {
                return Ok(index);
            }
            index += 1;
        }
        Err(Error::Invalid)
    }
}

/// A shared group (`docs/iommu.md` 11.10), claimed by a program that tries
/// everything out of order: without saying it takes a `SHARED` function, a
/// sibling after the first claim, a window on the function's own registers
/// before and after the attach, and an attach after the group changed. It runs
/// only where QEMU's `edu` device is, which no real machine has: it switches
/// devices off.
#[cfg(target_arch = "x86_64")]
mod shared {
    use abi::dma::{quality, reason};
    use user::{
        BUDGET, Error, PciFunction, allocate, clock, create_notification, delete, dma_attach, dma_create,
        dma_info, dma_map, dma_unmap, pci_claim, pci_claim_shared, pci_group, pci_info, println, wait_until,
    };

    /// Where device addresses end (`docs/iommu.md` 11.4).
    const WINDOWS_END: u64 = 1 << 39;
    /// An address no BAR of the test machines is at.
    const ELSEWHERE: u64 = 0x10_0000;
    /// How long it is given to the test to switch a sibling on again.
    const WATCH_NS: u64 = 6_000_000_000;

    fn name(address: u32) -> (u32, u32, u32) {
        (address >> 8 & 0xff, address >> 3 & 31, address & 7)
    }

    /// The function at `address` and its index.
    fn at(control: u64, address: u32) -> Result<(usize, PciFunction), Error> {
        let mut index = 0;
        while let Some(function) = pci_info(control, index, 0)? {
            if function.address == address {
                return Ok((index, function));
            }
            index += 1;
        }
        Err(Error::Invalid)
    }

    pub fn run(control: u64) -> Result<(), Error> {
        let (mut test_machine, mut first) = (false, None);
        let mut index = 0;
        while let Some(function) = pci_info(control, index, 0)? {
            test_machine |= (function.vendor, function.device) == (0x1234, 0x11e8);
            if function.quality & quality::SHARED != 0 && first.is_none() {
                first = Some(function.address);
            }
            index += 1;
        }
        let (true, Some(first)) = (test_machine, first) else {
            return Ok(());
        };
        let (bus, device, function) = name(first);
        let number = |address: u32| 1u64 << (address & 7);
        if pci_claim(control, first) != Err(Error::NotPermitted) {
            println!("shared: WRONG, a program that does not take SHARED was given one");
        }
        let (own, info) = at(control, first)?;
        let before = pci_group(control, own)?.ok_or(Error::Invalid)?;
        if before.held_off != 0 || before.claimed != 0 || info.bar != (0, 0) {
            println!("shared: WRONG, something of the group was touched before a claim");
        }
        let (held, mark) = pci_claim_shared(control, first)?;
        if mark != quality::CONFINED | quality::SHARED {
            println!("shared: WRONG, the mark is {mark:#x}");
        }
        let group = pci_group(control, own)?.ok_or(Error::Invalid)?;
        // Every other function of the device is refused, whatever it is.
        let mut others = 0;
        let mut sibling = None;
        for n in 0..8 {
            let other = first & !7 | n;
            let Ok((_, info)) = at(control, other) else { continue };
            if other == first {
                continue;
            }
            others |= number(other);
            sibling = sibling.or(Some(other));
            if pci_claim_shared(control, other) != Err(Error::NotPermitted)
                || info.reason != reason::HELD_OFF
                || at(control, other)?.1.bar != (0, 0)
            {
                println!("shared: WRONG, a sibling was not refused as held off: reason {}", info.reason);
            }
        }
        let Some(sibling) = sibling else {
            println!("shared: WRONG, a group with no other function");
            return Ok(());
        };
        if group.held_off != others || group.claimed != number(first) || group.members != 1 + u64::from(others.count_ones()) {
            println!("shared: WRONG, the group: {} functions, {:#x} held off", group.members, group.held_off);
        }
        println!("shared: {bus:02x}:{device:02x}.{function} claimed, the {} others of its group refused", others.count_ones());

        // No window on its own registers: mapped before the attach and after.
        let (base, _) = at(control, first)?.1.bar;
        let base = base as u64;
        let memory = allocate(1)?;
        let space = dma_create(BUDGET)?;
        // Registers past the device addresses there are cannot be shadowed.
        if base < WINDOWS_END {
            dma_map(space, memory, base, true)?;
            if base == 0 || dma_attach(space, held) != Err(Error::Invalid) {
                println!("shared: WRONG, attached with a window on the registers at {base:#x}");
            }
            dma_unmap(space, base)?;
            dma_attach(space, held)?;
            if dma_map(space, memory, base, true) != Err(Error::Invalid) {
                println!("shared: WRONG, a window on the registers at {base:#x} of an attached function");
            }
            println!("shared: no window on its registers, mapped before the attach or after");
        } else {
            dma_attach(space, held)?;
            println!("shared: its registers are past every device address");
        }
        dma_map(space, memory, ELSEWHERE, true)?;

        // The test may now switch a sibling on again, behind the kernel's
        // back: the next claim of it sees that.
        println!("shared: attached; watching {sibling}");
        let never = create_notification(BUDGET)?;
        let give_up = clock() + WATCH_NS;
        let changed = loop {
            if pci_claim_shared(control, sibling) != Err(Error::NotPermitted) {
                println!("shared: WRONG, a sibling was handed out");
            }
            if at(control, sibling)?.1.reason == reason::GROUP_CHANGED {
                break true;
            }
            if clock() > give_up {
                break false;
            }
            let _ = wait_until(never, u64::MAX, clock() + 100_000_000);
        };
        if changed {
            // What was switched off is still said to be, though marked.
            let held_off = pci_group(control, own)?.ok_or(Error::Invalid)?.held_off;
            if held_off != others {
                println!("shared: WRONG, {held_off:#x} held off once the group changed");
            }
            let attached = dma_info(held)?.0 & quality::ATTACHED != 0;
            if attached || dma_attach(space, held) != Err(Error::NotPermitted) || at(control, first)?.1.reason != reason::GROUP_CHANGED {
                println!("shared: WRONG, the driver was not cut off");
            } else {
                println!("shared: the group changed: the driver is cut off, and may not attach again");
            }
        } else {
            println!("shared: nothing was switched on again");
        }
        delete(held)?;
        delete(space)?;
        for n in [first, sibling] {
            if pci_claim_shared(control, n) != Err(Error::NotPermitted) {
                println!("shared: WRONG, handed out after the claim was given up");
            }
        }
        println!("shared: given up; nothing of the group is handed out again");
        Ok(())
    }
}

/// Two devices behind root ports that are functions of one device
/// (`docs/design-shared-ports.md`), on the machines of the matrix that have
/// them: a `virtio-rng-pci` behind each of two ports, which nothing drives.
/// Both are claimed and attached. Between the two claims the test may change a
/// port from outside, and then the first is cut off.
#[cfg(target_arch = "x86_64")]
mod ports {
    use abi::dma::{quality, reason};
    use user::{
        BUDGET, Error, PciFunction, allocate, clock, create_notification, dma_attach, dma_create, dma_info,
        dma_map, pci_claim, pci_info, println, wait_until,
    };

    /// A device address no BAR of the test machines is at.
    const ELSEWHERE: u64 = 0x10_0000;
    /// How long the test is given to change a port.
    const WATCH_NS: u64 = 4_000_000_000;

    /// The function at `address`.
    fn at(control: u64, address: u32) -> Result<PciFunction, Error> {
        let mut index = 0;
        while let Some(function) = pci_info(control, index, 0)? {
            if function.address == address {
                return Ok(function);
            }
            index += 1;
        }
        Err(Error::Invalid)
    }

    /// Claims a USB controller behind a root port, if there is one: the claim
    /// reads its firmware's switches before the ports are written. It is held
    /// until this program ends.
    fn controller(control: u64) -> Result<(), Error> {
        let mut index = 0;
        while let Some(function) = pci_info(control, index, 0)? {
            let behind = function.address >> 8 & 0xff != 0 && function.quality & quality::CONFINED != 0;
            if behind && function.class == 0x0c_0330 {
                pci_claim(control, function.address)?;
                println!("ports: a USB controller behind a port claimed");
            }
            index += 1;
        }
        Ok(())
    }

    pub fn run(control: u64) -> Result<(), Error> {
        let (mut test_machine, mut behind, mut found) = (false, [0; 2], 0);
        // A virtio-rng on the root bus says which of the two orders is tried.
        let mut claim_both = false;
        let mut index = 0;
        while let Some(function) = pci_info(control, index, 0)? {
            test_machine |= (function.vendor, function.device) == (0x1234, 0x11e8);
            let rng = (function.vendor, function.device) == (0x1af4, 0x1044);
            if rng && function.address >> 8 & 0xff != 0 && function.quality & quality::CONFINED != 0 && found < 2 {
                behind[found] = function.address;
                found += 1;
            }
            claim_both |= rng && function.address >> 8 & 0xff == 0;
            index += 1;
        }
        if test_machine {
            controller(control)?;
        }
        if !test_machine || found < 2 {
            return Ok(());
        }
        let [first, second] = behind;
        // Asks for the virtio regions of every function there is, as a driver
        // looking for its own does: the line's trace shows what was written.
        println!("ports: sweep begins");
        let mut index = 0;
        while pci_info(control, index, 0)?.is_some() {
            user::pci_virtio(control, index, 1)?;
            index += 1;
        }
        println!("ports: sweep ends: {index} functions");
        let (held, mark) = pci_claim(control, first)?;
        if mark & quality::SHARED != 0 {
            println!("ports: WRONG, the mark is {mark:#x}");
        }
        let memory = allocate(1)?;
        let space = dma_create(BUDGET)?;
        dma_map(space, memory, ELSEWHERE, true)?;
        dma_attach(space, held)?;
        let both = match claim_both {
            false => None,
            true => {
                let (other, _) = pci_claim(control, second)?;
                let space = dma_create(BUDGET)?;
                dma_map(space, memory, ELSEWHERE, true)?;
                Some((other, space))
            }
        };
        println!("ports: attached; watching");
        let never = create_notification(BUDGET)?;
        let _ = wait_until(never, u64::MAX, clock() + WATCH_NS);
        if let Some((other, space2)) = both {
            // Both were claimed before the port changed: the attach finds it.
            if dma_attach(space2, other) != Err(Error::NotPermitted)
                || dma_info(held)?.0 & quality::ATTACHED != 0
                || dma_attach(space, held) != Err(Error::NotPermitted)
                || at(control, first)?.reason != reason::GROUP_CHANGED
                || at(control, second)?.reason != reason::GROUP_CHANGED
            {
                println!("ports: WRONG, an attach after a port changed did not cut both off");
            } else {
                println!("ports: a port changed before the second attach: both are cut off");
            }
            return Ok(());
        }
        match pci_claim(control, second) {
            Ok((other, _)) => {
                let space = dma_create(BUDGET)?;
                dma_map(space, memory, ELSEWHERE, true)?;
                dma_attach(space, other)?;
                let both = [held, other].map(|device| dma_info(device).map(|info| info.0 & quality::ATTACHED != 0));
                if both != [Ok(true), Ok(true)] {
                    println!("ports: WRONG, one claim took the other's attachment");
                }
                println!("ports: both claimed and attached, each behind its own port");
            }
            Err(Error::NotPermitted) => {
                let attached = dma_info(held)?.0 & quality::ATTACHED != 0;
                if attached
                    || dma_attach(space, held) != Err(Error::NotPermitted)
                    || at(control, first)?.reason != reason::GROUP_CHANGED
                    || at(control, second)?.reason != reason::GROUP_CHANGED
                {
                    println!("ports: WRONG, the driver was not cut off");
                } else {
                    println!("ports: a port changed: the driver is cut off, and nothing behind its device is handed out");
                }
            }
            Err(error) => return Err(error),
        }
        // Both are held to the end: a released function is spent, and no port
        // is opened again.
        Ok(())
    }
}

/// The virtio region query on a function handed out trusted
/// (`trusted-dma=`): it is answered before the claim, as for a confined one.
#[cfg(target_arch = "x86_64")]
fn trusted_virtio(control: u64) -> Result<(), Error> {
    let mut index = 0;
    while let Some(function) = user::pci_info(control, index, 0)? {
        if function.vendor == 0x1af4 && function.quality & abi::dma::quality::TRUSTED != 0 {
            match user::pci_virtio(control, index, 1)? {
                Some(region) if region.length > 0 => {
                    println!("virtio: a trusted function's common configuration is in BAR {}", region.bar);
                }
                _ => println!("virtio: WRONG, no region for a trusted function"),
            }
        }
        index += 1;
    }
    Ok(())
}

fn main(_: usize) {
    #[cfg(target_arch = "x86_64")]
    if let Err(error) = trusted_virtio(CONTROL) {
        println!("virtio: WRONG, {error:?}");
    }
    #[cfg(target_arch = "x86_64")]
    if let Err(error) = dma::run(CONTROL) {
        println!("dma: WRONG, {error:?}");
    }
    #[cfg(target_arch = "x86_64")]
    if let Err(error) = shared::run(CONTROL) {
        println!("shared: WRONG, {error:?}");
    }
    #[cfg(target_arch = "x86_64")]
    if let Err(error) = ports::run(CONTROL) {
        println!("ports: WRONG, {error:?}");
    }
    if let Err(error) = run() {
        println!("serial: WRONG, {error:?}");
    }
}

fn run() -> Result<(), Error> {
    // What the kernel keeps to itself.
    let refused = port::REFUSED_MEMORY
        .iter()
        .all(|&base| device_memory(CONTROL, base, 1) == Err(Error::NotPermitted))
        && interrupt_create(CONTROL, port::REFUSED_LINE) == Err(Error::NotPermitted)
        && port::check_refusals(CONTROL);
    if !refused {
        println!("serial: WRONG, something of the kernel's was not refused");
    }
    let (device, line) = port::take(CONTROL)?;
    let interrupt = interrupt_create(CONTROL, line)?;
    if interrupt_create(CONTROL, line) != Err(Error::Full) {
        println!("serial: WRONG, the line was given twice");
    }
    let fired = create_notification(BUDGET)?;
    interrupt_bind(interrupt, fired, 1)?;
    for _ in 0..2 {
        if wait_until(fired, 0, 0) != Err(Error::TimedOut) {
            println!("serial: WRONG, an interrupt nobody asked for");
        }
        port::transmit_interrupt_on();
        wait_until(fired, 0, clock() + PATIENCE_NS)?;
        port::transmit_interrupt_off();
        // Whatever arrived while the line was masked is cleared before the
        // acknowledgement unmasks it.
        let _ = wait_until(fired, 0, 0);
        interrupt_ack(interrupt)?;
    }
    println!("serial: woken by the transmit interrupt twice");
    delete(interrupt)?;
    port::give_up(device)?;
    println!("serial: touching the port after giving it up");
    port::touch();
    println!("serial: WRONG, the port could still be reached");
    Ok(())
}

const _: () = assert!(user::mapping::apart(&[
    #[cfg(target_arch = "aarch64")]
    port::SPOTS,
    #[cfg(target_arch = "x86_64")]
    dma::SPOTS,
]));
