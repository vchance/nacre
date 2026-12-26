//! The chip as a whole: which it is, stopping it, bringing it up, its link and
//! its interrupt. Every wait has a deadline.
//!
//! The order of a bring-up is the caller's: [`stop`] first, before the device
//! is given a DMA space (the firmware may have left it running), then the DMA
//! windows, then [`start`] with what `stop` returned, then the first receive
//! posts.
//!
//! # How long it takes
//!
//! Every wait is bounded, and they add up. [`stop`] takes 13 ms at least and
//! about 0.45 s at most; [`start`] at most about 0.5 s. On QEMU 11.2's `igb`
//! a stop takes 33 ms and a start about 70 ms.

use core::sync::atomic::{fence, Ordering};

use nacre_virtio::net::RESET_PATIENCE_NS;

use crate::regs::*;
use crate::rings::RING_BYTES;
use crate::Hw;

/// The wait after a software reset before any register is touched: the I210
/// asks for 3 ms (`I210` 4.3.1), the 82576 for 1 (`82576` 4.2.1.6.1). Both get
/// the longer.
pub const RESET_SETTLE_NS: u64 = 3_000_000;
/// The wait between turning the queues off and the reset, for frames under
/// way, as FreeBSD's `e1000_reset_hw_82575` waits.
pub const DRAIN_NS: u64 = 10_000_000;
/// How long the semaphore with the firmware, the PHY's configuration and one
/// MDIO transaction may each take. Under the 100 ms for which software may
/// hold the semaphore (`I210` 4.6.1).
pub const PHY_PATIENCE_NS: u64 = 20_000_000;
/// How long a bring-up gives the link to show before it restarts
/// auto-negotiation. The MAC follows a PHY that has a link at once; a link
/// that is good is so left as it is.
pub const LINK_PATIENCE_NS: u64 = 50_000_000;
/// How long the 82576's `Auto_RD` is waited for after `CTRL.RST` reads 0.
pub const RELOAD_PATIENCE_NS: u64 = 20_000_000;

/// The two chips.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chip {
    /// The 82576, QEMU's `igb`.
    I82576,
    /// The I210.
    I210,
}

/// Why the driver refuses a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refuse {
    /// Neither chip, or a variant of one that is not for copper: the driver
    /// knows only the internal copper PHY.
    NotSupported,
    /// An I210 whose flash is blank.
    Blank,
    /// Receive address 0 is not marked valid.
    NoMac,
    /// An address with the group bit set, or all zero.
    BadMac,
}

/// The chip a function's identifiers name. To be asked before the claim.
pub fn identify(vendor: u16, device: u16) -> Result<Chip, Refuse> {
    match (vendor, device) {
        (VENDOR, DEVICE_I210) => Ok(Chip::I210),
        (VENDOR, DEVICE_82576) => Ok(Chip::I82576),
        (VENDOR, DEVICE_I210_BLANK) => Err(Refuse::Blank),
        _ => Err(Refuse::NotSupported),
    }
}

/// Which network driver a kernel that carries both is to run, from each of
/// the machine's functions: its identifiers, and whether it may be handed to a
/// driver (confined and not trusted). A card that may be handed out decides
/// before one that may not, so that a refused card does not keep a good one
/// out. Where no card of either kind may be, the cards that are there decide,
/// so that the refusal names what is wrong; with no card at all, `vnet`.
pub fn driver_for(functions: impl Iterator<Item = (u16, u16, bool)> + Clone) -> &'static str {
    let among = |all: bool| {
        let mut found = None;
        for (vendor, device, may) in functions.clone() {
            if !may && !all {
                continue;
            }
            if nacre_virtio::net::is_net(vendor, device).is_ok() {
                return Some("vnet");
            }
            if matches!(identify(vendor, device), Ok(_) | Err(Refuse::Blank)) {
                found = Some("igb");
            }
        }
        found
    };
    among(false).or_else(|| among(true)).unwrap_or("vnet")
}

impl Chip {
    /// The flash or EEPROM control register (`I210` 8.4.1, `82576` 8.4.1).
    pub fn eec(self) -> usize {
        match self {
            Chip::I82576 => 0x0010,
            Chip::I210 => 0x12010,
        }
    }

    /// The register with `CFG_DONE` (`I210` 8.4.9.1, `82576` 8.4.8.1).
    pub fn eemngctl(self) -> usize {
        match self {
            Chip::I82576 => 0x1010,
            Chip::I210 => 0x12030,
        }
    }

    /// Which port this function is: the 82576 has two.
    fn port(self, status: u32) -> u32 {
        match self {
            Chip::I82576 => status >> STATUS_LAN_ID_SHIFT & 1,
            Chip::I210 => 0,
        }
    }

    /// The internal PHY's address in `MDIC`: 1 on the 82576 (`82576`
    /// 3.5.7.8.3.16); the I210 has no such field there (`I210` 8.2.4).
    fn phy_address(self) -> u32 {
        match self {
            Chip::I82576 => 1,
            Chip::I210 => 0,
        }
    }
}

/// Waits for `done`, no longer than until `deadline`.
fn wait<H: Hw>(hw: &mut H, deadline: u64, mut done: impl FnMut(&mut H) -> bool) -> bool {
    let mut turn = 0;
    loop {
        if done(hw) {
            return true;
        }
        if hw.now() >= deadline {
            return false;
        }
        hw.idle(deadline, turn);
        turn = turn.saturating_add(1);
    }
}

fn pause(hw: &mut impl Hw, ns: u64) {
    let until = hw.now().saturating_add(ns);
    wait(hw, until, |hw| hw.now() >= until);
}

fn within(hw: &mut impl Hw, ns: u64) -> u64 {
    hw.now().saturating_add(ns)
}

fn mask_all(hw: &mut impl Hw) {
    hw.write32(EIMC, u32::MAX);
    hw.write32(IMC, u32::MAX);
}

fn set(hw: &mut impl Hw, register: usize, bits: u32) {
    let value = hw.read32(register);
    hw.write32(register, value | bits);
}

/// Blocks new master requests and waits until none is pending (`I210`
/// 5.2.3.3, `82576` 5.2.3.2).
fn master_off(hw: &mut impl Hw, deadline: u64) -> bool {
    // Not `CTRL_RST` again, were it still set.
    let control = hw.read32(CTRL) & !CTRL_RST;
    hw.write32(CTRL, control | CTRL_GIO_MASTER_DISABLE);
    wait(hw, deadline, |hw| {
        let status = hw.read32(STATUS);
        status != u32::MAX && status & STATUS_GIO_MASTER_ENABLE == 0
    })
}

/// The device can no longer write to memory. [`start`] takes it, so that a
/// bring-up follows a stop, and one stop.
#[derive(Debug, PartialEq, Eq)]
pub struct Stopped {
    reset: bool,
    pending: bool,
}

impl Stopped {
    /// The software reset was seen to complete. If not, the device writes
    /// nothing all the same, but [`start`] refuses it: the caller may take its
    /// buffers back, and then stops it again or gives up.
    pub fn reset(&self) -> bool {
        self.reset
    }

    /// Master requests were still pending when the reset was given, after the
    /// whole wait: the device is not well. Worth saying; nothing to do.
    pub fn pending(&self) -> bool {
        self.pending
    }
}

/// The device did not stop, or its registers read all ones: it may still
/// write to memory. The caller must end the program, so that the kernel turns
/// bus mastering off, before it gives anyone a buffer back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stuck;

/// Whether the reset just given has completed. `CTRL.RST` clears itself
/// (`82576` 4.2.1.6.1: check it after 1 ms). The I210 also wants `Auto_RD`
/// and `PF_RST_DONE` (`I210` 4.3.1). On the 82576 `Auto_RD` is waited for, but
/// its absence is accepted: QEMU's model never sets it.
fn reset_done(hw: &mut impl Hw, chip: Chip) -> bool {
    let deadline = within(hw, RESET_PATIENCE_NS);
    let done = wait(hw, deadline, |hw| {
        hw.read32(CTRL) & CTRL_RST == 0
            && (chip != Chip::I210
                || hw.read32(chip.eec()) & EEC_AUTO_RD != 0 && hw.read32(STATUS) & STATUS_PF_RST_DONE != 0)
    });
    if done && chip == Chip::I82576 {
        let deadline = within(hw, RELOAD_PATIENCE_NS);
        wait(hw, deadline, |hw| hw.read32(chip.eec()) & EEC_AUTO_RD != 0);
    }
    done
}

/// Stops the device and resets it. `Ok` only when it has said that it has no
/// master request pending and will make none: it is left with master requests
/// blocked, which [`start`] undoes.
///
/// The order is the datasheets': mask; the queues off, then the MAC's receiver
/// and transmitter (`I210` 4.5.9.2 and 4.5.10, `82576` 4.5.9.2 and 4.5.10.1:
/// the path only after its queues, and an 82576's queue enable reads 0 once it
/// is off, `82576` 8.10.10); master requests off; reset (`I210` 4.3.1 and
/// 5.2.3.3). `FreeBSD`'s `e1000_reset_hw_82575` taught that a failed wait does
/// not stop the reset, and the drain before it. The reset does not reset the
/// DMA logic, so it proves nothing by itself: what proves it is the status
/// bit, read after it.
pub fn stop(hw: &mut impl Hw, chip: Chip) -> Result<Stopped, Stuck> {
    if hw.read32(STATUS) == u32::MAX {
        return Err(Stuck);
    }
    mask_all(hw);
    for queue in [RXDCTL0, TXDCTL0] {
        let control = hw.read32(queue);
        hw.write32(queue, control & !DCTL_ENABLE);
    }
    let deadline = within(hw, RESET_PATIENCE_NS);
    wait(hw, deadline, |hw| hw.read32(RXDCTL0) & DCTL_ENABLE == 0 && hw.read32(TXDCTL0) & DCTL_ENABLE == 0);
    hw.write32(RCTL, 0);
    let control = hw.read32(TCTL);
    hw.write32(TCTL, control & !TCTL_EN);
    let deadline = within(hw, RESET_PATIENCE_NS);
    let pending = !master_off(hw, deadline);
    pause(hw, DRAIN_NS);

    set(hw, CTRL, CTRL_RST);
    pause(hw, RESET_SETTLE_NS);
    let reset = reset_done(hw, chip);
    mask_all(hw);
    hw.read32(ICR);
    // The reset cleared the block, and on the 82576 it turns queue 0 on again.
    let deadline = within(hw, RESET_PATIENCE_NS);
    if !master_off(hw, deadline) {
        return Err(Stuck);
    }
    Ok(Stopped { reset, pending })
}

/// What became of the PHY at bring-up. None of these stops the bring-up: the
/// link may come all the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phy {
    /// The link was up: the PHY was not touched.
    Up,
    /// The link was down, the PHY on and negotiating: auto-negotiation was
    /// restarted.
    Restarted,
    /// The link was down and the PHY powered down or not negotiating: it was
    /// set right and started.
    Woken,
    /// The firmware or another driver kept the semaphore.
    Busy,
    /// An MDIO transaction failed.
    Failed,
}

/// That a program may once take `SWSM.SMBI` away from whoever holds it. One per
/// program, made at its start.
///
/// The bit is taken by reading it and cleared only by writing 0 or by a PCIe
/// reset (`I210` 8.7.1 and table 4-3 note 5; `CTRL.RST` leaves it), so a
/// driver ended while it held it would keep every later one from the PHY. The
/// function has one owner, this program; and the holder is waited for longer
/// than a driver ever holds it. The firmware is not in question: `SMBI` is the
/// semaphore between software drivers only, and its claim is `SWESMBI` and its
/// own bits of `SW_FW_SYNC`, which are checked after as always (`I210` 4.6.1,
/// `82576` 4.6.1). An 82576 has two functions that share the bit: a driver of
/// the other one that was held off the processor for [`PHY_PATIENCE_NS`] while
/// holding it would lose it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StaleSemaphore {
    taken: bool,
}

/// Why the semaphores were not had.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Denied {
    /// `SMBI` was never free: another software driver, or one that is gone.
    Software,
    /// The firmware.
    Firmware,
}

/// Takes `SW_FW_SYNC`'s bit for this PHY, under the two semaphores of `SWSM`
/// (`I210` 4.6.1, `82576` 4.6.1).
fn acquire(hw: &mut impl Hw, resource: u32) -> Result<(), Denied> {
    let deadline = within(hw, PHY_PATIENCE_NS);
    let mut had_smbi = false;
    let taken = wait(hw, deadline, |hw| {
        // Reading takes SMBI: 0 means it is now ours.
        if hw.read32(SWSM) & SWSM_SMBI != 0 {
            return false;
        }
        had_smbi = true;
        set_swesmbi(hw);
        let mut taken = false;
        if hw.read32(SWSM) & SWSM_SWESMBI != 0 {
            let sync = hw.read32(SW_FW_SYNC);
            if sync & (resource | resource << SYNC_FIRMWARE_SHIFT) == 0 {
                hw.write32(SW_FW_SYNC, sync | resource);
                taken = true;
            }
        }
        hw.write32(SWSM, 0);
        taken
    });
    match taken {
        true => Ok(()),
        false if had_smbi => Err(Denied::Firmware),
        false => Err(Denied::Software),
    }
}

fn set_swesmbi(hw: &mut impl Hw) {
    // SMBI reads 1 here and stays ours.
    set(hw, SWSM, SWSM_SWESMBI);
}

/// Gives the bit back. If the semaphores cannot be had, it is left: the
/// firmware takes a bit held over a second, and a reset clears it.
fn release(hw: &mut impl Hw, resource: u32) {
    let deadline = within(hw, PHY_PATIENCE_NS);
    wait(hw, deadline, |hw| {
        if hw.read32(SWSM) & SWSM_SMBI != 0 {
            return false;
        }
        set_swesmbi(hw);
        let ours = hw.read32(SWSM) & SWSM_SWESMBI != 0;
        if ours {
            let sync = hw.read32(SW_FW_SYNC);
            hw.write32(SW_FW_SYNC, sync & !resource);
        }
        hw.write32(SWSM, 0);
        ours
    });
}

/// One MDIO transaction. `None` if it did not end or failed.
fn mdio(hw: &mut impl Hw, chip: Chip, command: u32) -> Option<u16> {
    hw.write32(MDIC, command | chip.phy_address() << MDIC_PHY_SHIFT);
    let deadline = within(hw, PHY_PATIENCE_NS);
    let mut value = 0;
    let ready = wait(hw, deadline, |hw| {
        value = hw.read32(MDIC);
        value & MDIC_READY != 0
    });
    (ready && value & MDIC_ERROR == 0).then_some(value as u16)
}

fn mdio_read(hw: &mut impl Hw, chip: Chip, register: u32) -> Option<u16> {
    mdio(hw, chip, MDIC_READ | register << MDIC_REG_SHIFT)
}

fn mdio_write(hw: &mut impl Hw, chip: Chip, register: u32, value: u16) -> Option<()> {
    mdio(hw, chip, MDIC_WRITE | register << MDIC_REG_SHIFT | u32::from(value)).map(|_| ())
}

/// Powers the PHY up and restarts auto-negotiation. The I210's registers are
/// in pages: page 0 is selected first, and it has a second power-down bit
/// there (`I210` 8.27.3.1, 8.27.3.15 and 8.27.3.21).
fn restart_phy(hw: &mut impl Hw, chip: Chip) -> Option<Phy> {
    let mut off = false;
    if chip == Chip::I210 {
        mdio_write(hw, chip, PHY_PAGE, 0)?;
        let copper = mdio_read(hw, chip, PHY_COPPER_CONTROL)?;
        if copper & PHY_COPPER_POWER_DOWN != 0 {
            mdio_write(hw, chip, PHY_COPPER_CONTROL, copper & !PHY_COPPER_POWER_DOWN)?;
            off = true;
        }
    }
    let control = mdio_read(hw, chip, PHY_CONTROL)?;
    off |= control & PHY_POWER_DOWN != 0 || control & PHY_AUTONEG == 0;
    mdio_write(hw, chip, PHY_CONTROL, control & !PHY_POWER_DOWN | PHY_AUTONEG | PHY_RESTART)?;
    Some(if off { Phy::Woken } else { Phy::Restarted })
}

/// Leaves a link that is up alone; otherwise starts the PHY. A software reset
/// leaves the PHY as it was (`I210` 4.3.1), so what the firmware or another
/// system set stays. Also whether the chip said the PHY's configuration was
/// done (`I210` 4.2): QEMU's model does not, so it is gone on with.
fn link(hw: &mut impl Hw, chip: Chip, stale: &mut StaleSemaphore) -> (Phy, bool) {
    let port = chip.port(hw.read32(STATUS));
    let done = CFG_DONE_PORT0 << port;
    let deadline = within(hw, PHY_PATIENCE_NS);
    let configured = wait(hw, deadline, |hw| hw.read32(chip.eemngctl()) & done != 0);
    let deadline = within(hw, LINK_PATIENCE_NS);
    if wait(hw, deadline, |hw| link_up(hw) == Some(true)) {
        return (Phy::Up, configured);
    }
    let resource = if port == 0 { SYNC_PHY0 } else { SYNC_PHY1 };
    let mut had = acquire(hw, resource);
    if had == Err(Denied::Software) && !stale.taken {
        stale.taken = true;
        hw.write32(SWSM, 0);
        had = acquire(hw, resource);
    }
    if had.is_err() {
        return (Phy::Busy, configured);
    }
    let outcome = restart_phy(hw, chip).unwrap_or(Phy::Failed);
    release(hw, resource);
    (outcome, configured)
}

/// The station's address from receive address 0, which the reset loaded from
/// flash. Each register is read once.
fn mac(hw: &mut impl Hw) -> Result<[u8; 6], Refuse> {
    let low = hw.read32(RAL0).to_le_bytes();
    let high = hw.read32(RAH0);
    if high & RAH_AV == 0 {
        return Err(Refuse::NoMac);
    }
    let [a, b, ..] = high.to_le_bytes();
    let mac = [low[0], low[1], low[2], low[3], a, b];
    if mac[0] & 1 != 0 || mac == [0; 6] {
        return Err(Refuse::BadMac);
    }
    Ok(mac)
}

/// Where the device finds the two rings, each [`RING_BYTES`] at a multiple of
/// 128.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rings {
    /// The receive ring.
    pub rx: u64,
    /// The transmit ring.
    pub tx: u64,
}

/// Why a bring-up failed. The caller stops the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failed {
    /// The registers read all ones.
    Gone,
    /// The stop did not see its reset complete ([`Stopped::reset`]).
    NotReset,
    /// The device is not one the driver serves.
    Refused(Refuse),
    /// A queue did not report that it is enabled in time.
    Queue,
}

/// A device that has been brought up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Up {
    /// The station's address.
    pub mac: [u8; 6],
    /// What became of the PHY.
    pub phy: Phy,
    /// The chip said the PHY's configuration was done. If not, a warning.
    pub configured: bool,
}

/// One queue: the ring's address and length, then enable (`I210` 4.5.9 and
/// 4.5.10). Enabling sets head and tail to zero.
fn enable(hw: &mut impl Hw, [low, high, length, control]: [usize; 4], ring: u64, thresholds: u32) {
    hw.write32(low, ring as u32);
    hw.write32(high, (ring >> 32) as u32);
    hw.write32(length, RING_BYTES as u32);
    hw.write32(control, thresholds | DCTL_ENABLE);
}

/// Waits until a queue reports that it is enabled.
fn enabled(hw: &mut impl Hw, control: usize) -> bool {
    let deadline = within(hw, RESET_PATIENCE_NS);
    wait(hw, deadline, |hw| hw.read32(control) & DCTL_ENABLE != 0)
}

/// Brings up a device that [`stop`] has reset, on rings that are zeroed: link,
/// filters, the two queues and the interrupt (`I210` 4.5, `82576` 4.5). No
/// receive buffer is posted: the caller does that next.
///
/// Each queue is enabled, then the MAC's side of it, and only then is the
/// queue's bit polled and its tail written. `82576` 4.5.9 polls before the
/// receiver is on, but 8.10.10 and 8.12.13 say the bit reads 0 until it is;
/// this order holds under both, and a queue whose tail is its head has nothing
/// to write to.
///
/// Flow control is off both ways: resolving it needs the partner's abilities,
/// and obeying pause frames lets the partner stop transmission.
pub fn start(
    hw: &mut impl Hw,
    chip: Chip,
    stopped: Stopped,
    rings: Rings,
    stale: &mut StaleSemaphore,
) -> Result<Up, Failed> {
    if !stopped.reset {
        return Err(Failed::NotReset);
    }
    if hw.read32(STATUS) == u32::MAX {
        return Err(Failed::Gone);
    }
    // Every cause is masked whatever the interrupt mode; the mode is set below,
    // before anything is allowed.
    mask_all(hw);
    let control = hw.read32(CTRL);
    let cleared = CTRL_GIO_MASTER_DISABLE
        | CTRL_ILOS
        | CTRL_FRCSPD
        | CTRL_FRCDPLX
        | CTRL_RFCE
        | CTRL_TFCE
        | CTRL_VME
        | CTRL_PHY_RST
        | CTRL_RST;
    hw.write32(CTRL, control & !cleared | CTRL_SLU);
    let mac = mac(hw).map_err(Failed::Refused)?;
    for word in 0..TABLE_WORDS {
        hw.write32(MTA + 4 * word, 0);
        if chip == Chip::I82576 {
            hw.write32(UTA + 4 * word, 0);
        }
    }
    hw.write32(MRQC, 0);
    hw.write32(RXCSUM, 0);
    let (phy, configured) = link(hw, chip, stale);

    // Both off while the queues are set. `TCTL`'s reserved bits are kept.
    hw.write32(RCTL, 0);
    let fields = TCTL_EN | TCTL_CT_AND_BST;
    let transmit = hw.read32(TCTL) & !fields | TCTL_PSP | TCTL_COLLISION;
    hw.write32(TCTL, transmit);
    // The rings' zeros are written before the device can read them.
    fence(Ordering::SeqCst);
    hw.write32(SRRCTL0, SRRCTL_2K | SRRCTL_ADVANCED_ONE | SRRCTL_DROP_EN);
    enable(hw, [RDBAL0, RDBAH0, RDLEN0, RXDCTL0], rings.rx, RXDCTL_THRESHOLDS);
    hw.write32(RCTL, RCTL_RXEN | RCTL_BAM | RCTL_DPF | RCTL_SECRC);
    if !enabled(hw, RXDCTL0) {
        return Err(Failed::Queue);
    }
    hw.write32(RDT0, 0);
    enable(hw, [TDBAL0, TDBAH0, TDLEN0, TXDCTL0], rings.tx, TXDCTL_THRESHOLDS);
    hw.write32(TCTL, transmit | TCTL_EN);
    if !enabled(hw, TXDCTL0) {
        return Err(Failed::Queue);
    }
    hw.write32(TDT0, 0);

    // One vector for both queues and the link (`I210` 7.3.3.11, `82576` 7.3).
    // The mode is set before the other interrupt registers are touched.
    hw.write32(GPIE, GPIE_NSICR | GPIE_MULTIPLE_MSIX | GPIE_PBA_SUPPORT);
    hw.write32(IVAR0, IVAR_VALID | IVAR_VALID << 8);
    hw.write32(IVAR_MISC, IVAR_VALID << 8);
    hw.write32(EITR0, EITR_INTERVAL_US << 2);
    hw.write32(EIAC, VECTOR);
    hw.write32(EIAM, 0);
    hw.read32(ICR);
    hw.write32(IMS, ICR_LSC);
    hw.write32(EIMS, VECTOR);
    Ok(Up { mac, phy, configured })
}

/// The one MSI-X vector, as a bit of the extended interrupt registers.
const VECTOR: u32 = 1;

/// Keeps the device from sending its message, for a driver that finds it
/// storming ([`nacre_virtio::net::Wakes`]).
pub fn mask(hw: &mut impl Hw) {
    hw.write32(EIMC, VECTOR);
}

/// Allows the message again.
pub fn unmask(hw: &mut impl Hw) {
    hw.write32(EIMS, VECTOR);
}

/// Whether the link status changed since the last call. Reading clears the
/// cause, which lets the next change send a message.
pub fn link_changed(hw: &mut impl Hw) -> bool {
    hw.read32(ICR) & ICR_LSC != 0
}

/// Whether the link is up. `None` if the registers read all ones.
pub fn link_up(hw: &mut impl Hw) -> Option<bool> {
    let status = hw.read32(STATUS);
    (status != u32::MAX).then_some(status & STATUS_LU != 0)
}

#[cfg(test)]
mod tests;
