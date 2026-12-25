//! Registers and bits the driver uses, and every point where the two chips
//! differ. Offsets are in the memory BAR (BAR0). Each item cites the section of
//! the I210 datasheet, then of the 82576's.
//!
//! Everything here is below [`REGISTER_BYTES`], so the driver needs no more of
//! the BAR than the first 128 KiB: a card that shows its flash behind them
//! (`I210` 8.1) loses nothing by being handed over without it.
//!
//! # Where the chips differ
//!
//! The driver chooses by device identifier
//! ([`identify`](super::device::identify)), [`DEVICE_I210`] or
//! [`DEVICE_82576`], and refuses every other variant.
//!
//! | | 82576 | I210 | The driver |
//! |---|---|---|---|
//! | `EEC` | `0x00010` | `0x12010` | by chip |
//! | `EEMNGCTL` | `0x01010` | `0x12030` | by chip |
//! | `STATUS.PF_RST_DONE` | reserved | bit 21 | waited for on the I210 only |
//! | What shows a finished reset | `CTRL.RST` reads 0 | and `Auto_RD`, `PF_RST_DONE` | by chip; the 82576's `Auto_RD` is waited for, not required |
//! | PHY registers | not paged here | paged; a second power-down bit | page 0 and `16_0.2` on the I210 |
//! | Wait after `CTRL.RST` | 1 ms | 3 ms | 3 ms for both |
//! | Ports | two, `STATUS` bits 3:2 | one | picks the `CFG_DONE` and PHY semaphore bits |
//! | PHY address in `MDIC` | 1 | no such field | by chip |
//! | Unicast table `UTA` | present | none | cleared on the 82576 |
//! | Queues after a reset | queue 0 enabled | disabled | master requests are blocked again after the reset either way |
//! | Longest frame with `LPE` off | states 1 522 | 1 518, 1 522, 1 526 by tags | [`MAX_WRITTEN`](super::rings::MAX_WRITTEN) covers both |
//! | Queues, vectors | 16 each way, 25 | 4, 5 | queue 0, vector 0; `IVAR0`, `IVAR_MISC` read the same |
//! | `EITR` of 0 | no throttling | not valid | never written |
//!
//! # What has run, and what is not verified
//!
//! `tests/qemu.rs` runs the crate against QEMU's model of the 82576 (with no
//! guest, over the qtest protocol): stop, bring-up, link, interrupt, frames
//! both ways across the ring's end, restart. It passed on QEMU 11.2. That
//! model does not set `Auto_RD` or `CFG_DONE`, raises the link only after
//! auto-negotiation is restarted, and does not know the interrupt registers at
//! `0x1500`.
//!
//! Not verified:
//!
//! - Nothing has run on a chip; the I210 has no model at all, and the unit
//!   tests' fake is written from the datasheets.
//! - Whether an 82576's queue enable bit reads 0 while the MAC is off, and
//!   what the device does between the two (the order in
//!   [`start`](super::device::start) holds either way).
//! - The 82576 datasheet used is revision 2.0, not the latest; neither chip's
//!   specification update (errata) was read.
//! - That the I210 module's receive address is loaded from its flash, that its
//!   PHY comes up as written, and that a filled flash shows only above 128 KiB.
//! - Four memory fences, which no test can see: in
//!   [`start`](super::device::start) before the queues are enabled, before a
//!   tail is written ([`rings`](super::rings)), after the done bit of a
//!   received descriptor, and after the done bit of a sent one.

/// What the driver maps of BAR0.
pub const REGISTER_BYTES: usize = 128 << 10;

/// Intel's vendor identifier.
pub const VENDOR: u16 = 0x8086;
/// I210, copper, with a programmed flash (`I210` 9.3.2).
pub const DEVICE_I210: u16 = 0x1533;
/// I210 with a blank flash: "tools only, not for driver" (`I210` 9.3.2).
pub const DEVICE_I210_BLANK: u16 = 0x1531;
/// 82576, copper (`82576` 9.4.2). QEMU's `igb`.
pub const DEVICE_82576: u16 = 0x10c9;

/// Device control (`I210` 8.2.1, `82576` 8.2.1).
pub const CTRL: usize = 0x0000;
/// Block new master requests (`I210` 5.2.3.3, `82576` 5.2.3.2).
pub const CTRL_GIO_MASTER_DISABLE: u32 = 1 << 2;
/// Set link up: the MAC listens to the PHY.
pub const CTRL_SLU: u32 = 1 << 6;
/// Invert loss-of-signal; 0 with an internal PHY.
pub const CTRL_ILOS: u32 = 1 << 7;
/// Force the MAC's speed. Set after reset; clear to follow the PHY.
pub const CTRL_FRCSPD: u32 = 1 << 11;
/// Force the MAC's duplex.
pub const CTRL_FRCDPLX: u32 = 1 << 12;
/// Software reset. Self-clearing.
pub const CTRL_RST: u32 = 1 << 26;
/// Obey received pause frames.
pub const CTRL_RFCE: u32 = 1 << 27;
/// Send pause frames.
pub const CTRL_TFCE: u32 = 1 << 28;
/// Strip VLAN tags.
pub const CTRL_VME: u32 = 1 << 30;
/// Hold the internal PHY in reset.
pub const CTRL_PHY_RST: u32 = 1 << 31;

/// Device status (`I210` 8.2.2, `82576` 8.2.2).
pub const STATUS: usize = 0x0008;
/// Link up.
pub const STATUS_LU: u32 = 1 << 1;
/// Which port of an 82576 this function is (bits 3:2). Reserved on the I210.
pub const STATUS_LAN_ID_SHIFT: u32 = 2;
/// Cleared once master requests are blocked and none is pending.
pub const STATUS_GIO_MASTER_ENABLE: u32 = 1 << 19;
/// Software reset has completed. I210 only.
pub const STATUS_PF_RST_DONE: u32 = 1 << 21;

/// MDI control, the way to the PHY's registers (`I210` 8.2.4, `82576` 8.2.4).
pub const MDIC: usize = 0x0020;
/// The PHY register number, bits 20:16.
pub const MDIC_REG_SHIFT: u32 = 16;
/// The PHY address, bits 25:21. Reserved on the I210.
pub const MDIC_PHY_SHIFT: u32 = 21;
/// Opcode 01b: write.
pub const MDIC_WRITE: u32 = 1 << 26;
/// Opcode 10b: read.
pub const MDIC_READ: u32 = 2 << 26;
/// The transaction has ended.
pub const MDIC_READY: u32 = 1 << 28;
/// It failed.
pub const MDIC_ERROR: u32 = 1 << 30;

/// PHY register 0, control (IEEE 802.3 clause 22; `I210` 8.27.3.1, `82576`
/// 8.24.1).
pub const PHY_CONTROL: u32 = 0;
/// PHY register 16 of page 0, Copper Specific Control 1. I210 only (`I210`
/// 8.27.3.15).
pub const PHY_COPPER_CONTROL: u32 = 16;
/// Its power-down bit: this one and [`PHY_POWER_DOWN`] must both be clear.
pub const PHY_COPPER_POWER_DOWN: u16 = 1 << 2;
/// PHY register 22, the page the others are of. I210 only (`I210` 8.27.3.21).
pub const PHY_PAGE: u32 = 22;
/// Restart auto-negotiation.
pub const PHY_RESTART: u16 = 1 << 9;
/// Power down.
pub const PHY_POWER_DOWN: u16 = 1 << 11;
/// Auto-negotiation enabled.
pub const PHY_AUTONEG: u16 = 1 << 12;

/// The flash or EEPROM control bit that says the reload after a reset is over
/// (`I210` 8.4.1, `82576` 8.4.1). Its register: [`Chip::eec`](super::device::Chip::eec).
pub const EEC_AUTO_RD: u32 = 1 << 9;
/// `EEMNGCTL.CFG_DONE` of port 0: the PHY may be touched (`I210` 8.4.9.1,
/// `82576` 8.4.8.1). Port 1's is the next bit. Its register:
/// [`Chip::eemngctl`](super::device::Chip::eemngctl).
pub const CFG_DONE_PORT0: u32 = 1 << 18;

/// Software semaphore (`I210` 8.7.1, `82576` 8.7.1).
pub const SWSM: usize = 0x5b50;
/// Taken by reading: reads 0 once, then 1 until written 0.
pub const SWSM_SMBI: u32 = 1 << 0;
/// The software side of the semaphore with the firmware: set, then read back.
pub const SWSM_SWESMBI: u32 = 1 << 1;
/// Who owns what, software's bits below, firmware's at 16 and up (`I210` 4.6
/// and 8.7.3, `82576` 4.6 and 8.7.3).
pub const SW_FW_SYNC: usize = 0x5b5c;
/// The PHY of port 0 (the I210's only PHY).
pub const SYNC_PHY0: u32 = 1 << 1;
/// The PHY of port 1 of an 82576.
pub const SYNC_PHY1: u32 = 1 << 2;
/// How far the firmware's bits are above software's.
pub const SYNC_FIRMWARE_SHIFT: u32 = 16;

// The next three are used at the addresses that both chips keep for older
// drivers, beside `0x1500`, `0x1508` and `0x150c`: QEMU's model knows only
// these (`I210` 8.1.3 and table 8-6, `82576` 8.1.3).

/// Interrupt cause, read and cleared (`I210` 8.8.9, `82576` 8.8.7).
pub const ICR: usize = 0x00c0;
/// Interrupt mask set (`I210` 8.8.11, `82576` 8.8.9).
pub const IMS: usize = 0x00d0;
/// Interrupt mask clear (`I210` 8.8.12, `82576` 8.8.10).
pub const IMC: usize = 0x00d8;
/// The link status changed, in `ICR`, `IMS` and `IMC`.
pub const ICR_LSC: u32 = 1 << 2;
/// General purpose interrupt enable (`I210` 8.8.17, `82576` 8.8.15).
pub const GPIE: usize = 0x1514;
/// Every read of `ICR` clears it.
pub const GPIE_NSICR: u32 = 1 << 0;
/// MSI-X with vectors, not the MSI mode (`I210` 7.3.3.11).
pub const GPIE_MULTIPLE_MSIX: u32 = 1 << 4;
/// Set in MSI-X mode.
pub const GPIE_PBA_SUPPORT: u32 = 1 << 31;
/// Extended interrupt mask set (`I210` 8.8.5, `82576` 8.8.3).
pub const EIMS: usize = 0x1524;
/// Extended interrupt mask clear (`I210` 8.8.6, `82576` 8.8.4).
pub const EIMC: usize = 0x1528;
/// Causes cleared when the message is sent (`I210` 8.8.7, `82576` 8.8.5).
pub const EIAC: usize = 0x152c;
/// Causes masked when the message is sent; unused (`I210` 8.8.8, `82576` 8.8.6).
pub const EIAM: usize = 0x1530;
/// Throttle of vector 0 (`I210` 8.8.14, `82576` 8.8.12).
pub const EITR0: usize = 0x1680;
/// The least time between two messages, microseconds, at bits 14:2. The I210
/// says zero is not a valid value.
pub const EITR_INTERVAL_US: u32 = 50;
/// Vectors of receive and transmit queue 0 in the first two bytes (`I210`
/// 8.8.15 and table 7-49, `82576` 8.8.13 and table 7-43).
pub const IVAR0: usize = 0x1700;
/// Vector of the "other" causes, the link's among them, in the second byte
/// (`I210` 8.8.16, `82576` 8.8.14).
pub const IVAR_MISC: usize = 0x1740;
/// The valid bit of one byte of `IVAR`.
pub const IVAR_VALID: u32 = 0x80;

/// Receive control (`I210` 8.10.1, `82576` 8.10.1).
pub const RCTL: usize = 0x0100;
/// Receiver enable.
pub const RCTL_RXEN: u32 = 1 << 1;
/// Accept broadcast.
pub const RCTL_BAM: u32 = 1 << 15;
/// Discard pause frames.
pub const RCTL_DPF: u32 = 1 << 22;
/// Strip the frame check sequence.
pub const RCTL_SECRC: u32 = 1 << 26;
// Left clear: SBP (bad packets are not stored), UPE and MPE (no promiscuity),
// LPE (no long packets), VFE (no VLAN filter), BSIZE (00b: 2 048 bytes).

/// Split and replication control of queue 0 (`I210` 8.10.2, `82576` 8.10.2).
pub const SRRCTL0: usize = 0xc00c;
/// `BSIZEPACKET` in KiB.
pub const SRRCTL_2K: u32 = 2;
/// `DESCTYPE` 001b: advanced descriptors, one buffer.
pub const SRRCTL_ADVANCED_ONE: u32 = 1 << 25;
/// Drop a packet for which there is no descriptor.
pub const SRRCTL_DROP_EN: u32 = 1 << 31;

/// Receive queue 0: ring address, low (`I210` 8.10.4, `82576` 8.10.5).
pub const RDBAL0: usize = 0xc000;
/// Ring address, high.
pub const RDBAH0: usize = 0xc004;
/// Ring length in bytes, a multiple of 128.
pub const RDLEN0: usize = 0xc008;
/// Receive tail (`I210` 8.10.8, `82576` 8.10.9).
pub const RDT0: usize = 0xc018;
/// Receive descriptor control (`I210` 8.10.9, `82576` 8.10.10).
pub const RXDCTL0: usize = 0xc028;
/// Transmit queue 0: ring address, low (`I210` 8.12.10, `82576` 8.12.8).
pub const TDBAL0: usize = 0xe000;
/// Ring address, high.
pub const TDBAH0: usize = 0xe004;
/// Ring length.
pub const TDLEN0: usize = 0xe008;
/// Transmit tail (`I210` 8.12.14, `82576` 8.12.12).
pub const TDT0: usize = 0xe018;
/// Transmit descriptor control (`I210` 8.12.15, `82576` 8.12.13).
pub const TXDCTL0: usize = 0xe028;
/// Queue enable, in `RXDCTL` and `TXDCTL`. Reads 0 only once the queue's
/// memory accesses are done (`I210` 4.5.9.2); on the 82576 also while the
/// MAC's receiver or transmitter is off (`82576` 8.10.10 and 8.12.13).
pub const DCTL_ENABLE: u32 = 1 << 25;
/// Prefetch 8, host threshold 8, write back each receive descriptor.
pub const RXDCTL_THRESHOLDS: u32 = 8 | 8 << 8 | 1 << 16;
/// All zero: a transmit descriptor with `RS` is written back when done.
pub const TXDCTL_THRESHOLDS: u32 = 0;

/// Transmit control (`I210` 8.12.1, `82576` 8.12.1).
pub const TCTL: usize = 0x0400;
/// Transmit enable.
pub const TCTL_EN: u32 = 1 << 1;
/// Pad short packets to 64 bytes. The frame given must be 17 bytes or more.
pub const TCTL_PSP: u32 = 1 << 3;
/// Where the collision threshold and the back-off slot are, bits 21:4.
pub const TCTL_CT_AND_BST: u32 = 0x3_ffff << 4;
/// Collision threshold 15 and back-off slot 64, the reset values.
pub const TCTL_COLLISION: u32 = 0xf << 4 | 0x40 << 12;

/// Receive checksum control; written 0, offload off (`I210` 8.10.12, `82576`
/// 8.10.13).
pub const RXCSUM: usize = 0x5000;
/// Multicast table, 128 words (`I210` 8.10.15, `82576` 8.10.16).
pub const MTA: usize = 0x5200;
/// Words of `MTA`, and of `UTA`.
pub const TABLE_WORDS: usize = 128;
/// Receive address 0, low: the station's address, loaded from flash by the
/// reset (`I210` 8.10.16, `82576` 8.10.17).
pub const RAL0: usize = 0x5400;
/// High half and the valid bit (`I210` 8.10.17, `82576` 8.10.18).
pub const RAH0: usize = 0x5404;
/// The address is in use.
pub const RAH_AV: u32 = 1 << 31;
/// Multiple receive queues; written 0 (`I210` 8.10.20, `82576` 8.10.20).
pub const MRQC: usize = 0x5818;
/// Unicast table; 82576 only (`82576` 8.14.19). Write-only.
pub const UTA: usize = 0xa000;
