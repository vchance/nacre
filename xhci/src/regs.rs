//! Register offsets and bits. The capability registers are at the start of the
//! BAR; the operational, runtime and doorbell registers where they say
//! (`xHCI` 5).

// Capability registers (`xHCI` 5.3).

/// `CAPLENGTH` in bits 7:0: where the operational registers begin.
pub const CAPLENGTH: usize = 0x00;
/// Slots (7:0), interrupters (18:8) and ports (31:24).
pub const HCSPARAMS1: usize = 0x04;
/// Scratchpad buffers, in two fields (25:21 high, 31:27 low).
pub const HCSPARAMS2: usize = 0x08;
/// Addresses, context size, port power and the extended capabilities.
pub const HCCPARAMS1: usize = 0x10;
/// Where the doorbells are.
pub const DBOFF: usize = 0x14;
/// Where the runtime registers are.
pub const RTSOFF: usize = 0x18;
/// The shortest set of capability registers.
pub const CAPABILITY_BYTES: usize = 0x20;

/// `HCCPARAMS1`: 64-bit addresses.
pub const HCC_AC64: u32 = 1 << 0;
/// `HCCPARAMS1`: contexts of 64 bytes.
pub const HCC_CSZ: u32 = 1 << 2;
/// `HCCPARAMS1`: ports have power switches.
pub const HCC_PPC: u32 = 1 << 3;

// Operational registers, from `CAPLENGTH` (`xHCI` 5.4).

/// The command register.
pub const USBCMD: usize = 0x00;
/// The status register.
pub const USBSTS: usize = 0x04;
/// Bit n set: pages of 2^(n+12) bytes.
pub const PAGESIZE: usize = 0x08;
/// The command ring control register, 64 bits.
pub const CRCR: usize = 0x18;
/// The device context base address array pointer, 64 bits.
pub const DCBAAP: usize = 0x30;
/// Slots enabled.
pub const CONFIG: usize = 0x38;
/// The first port's status and control register; 16 bytes a port (5.4.8).
pub const PORTSC: usize = 0x400;
/// The registers of one port.
pub const PORT_BYTES: usize = 0x10;

/// `USBCMD`: Run/Stop.
pub const CMD_RUN: u32 = 1 << 0;
/// `USBCMD`: reset the controller.
pub const CMD_HCRST: u32 = 1 << 1;
/// `USBCMD`: interrupters may interrupt.
pub const CMD_INTE: u32 = 1 << 2;
/// `USBCMD`: tell the platform of a host system error.
pub const CMD_HSEE: u32 = 1 << 3;
/// `USBCMD`: an event when the frame index wraps.
pub const CMD_EWE: u32 = 1 << 10;

/// `USBSTS`: halted.
pub const STS_HCH: u32 = 1 << 0;
/// `USBSTS`: host system error.
pub const STS_HSE: u32 = 1 << 2;
/// `USBSTS`: event interrupt, write one to clear.
pub const STS_EINT: u32 = 1 << 3;
/// `USBSTS`: controller not ready.
pub const STS_CNR: u32 = 1 << 11;
/// `USBSTS`: host controller error.
pub const STS_HCE: u32 = 1 << 12;

/// `CRCR`: the ring's cycle state.
pub const CRCR_RCS: u32 = 1 << 0;
/// `CRCR`: abort the command being run.
pub const CRCR_CA: u32 = 1 << 2;
/// `CRCR`: the command ring is running.
pub const CRCR_CRR: u32 = 1 << 3;

// Port status and control (`xHCI` 5.4.8).

/// A device is connected.
pub const PORT_CCS: u32 = 1 << 0;
/// The port is enabled. Writing 1 **disables** it.
pub const PORT_PED: u32 = 1 << 1;
/// Over-current now.
pub const PORT_OCA: u32 = 1 << 3;
/// Port reset.
pub const PORT_PR: u32 = 1 << 4;
/// Port link state, bits 8:5.
pub const PORT_PLS_SHIFT: u32 = 5;
/// Port power.
pub const PORT_PP: u32 = 1 << 9;
/// Port speed, bits 13:10.
pub const PORT_SPEED_SHIFT: u32 = 10;
/// Connect status change.
pub const PORT_CSC: u32 = 1 << 17;
/// Enable change.
pub const PORT_PEC: u32 = 1 << 18;
/// Warm reset change.
pub const PORT_WRC: u32 = 1 << 19;
/// Over-current change.
pub const PORT_OCC: u32 = 1 << 20;
/// Reset change.
pub const PORT_PRC: u32 = 1 << 21;
/// Link state change.
pub const PORT_PLC: u32 = 1 << 22;
/// Configuration error.
pub const PORT_CEC: u32 = 1 << 23;
/// Cold attach status, USB 3 only (4.19.8).
pub const PORT_CAS: u32 = 1 << 24;
/// Warm port reset, USB 3 only.
pub const PORT_WPR: u32 = 1 << 31;
/// All the change bits, each cleared by writing 1.
pub const PORT_CHANGES: u32 =
    PORT_CSC | PORT_PEC | PORT_WRC | PORT_OCC | PORT_PRC | PORT_PLC | PORT_CEC;
/// The bits a write must give back as read: power, the indicator and the three
/// wake enables. Everything else does something when written 1.
pub const PORT_KEEP: u32 = PORT_PP | 3 << 14 | 7 << 25;
/// Link states that only a warm reset leaves: Inactive (the Error state of a
/// port) and Compliance. The port reads "not connected" in both.
pub const PLS_INACTIVE: u32 = 6;
/// See [`PLS_INACTIVE`].
pub const PLS_COMPLIANCE: u32 = 10;

// Runtime registers, from `RTSOFF`: interrupter 0 (`xHCI` 5.5.2).

/// Interrupter management.
pub const IMAN: usize = 0x20;
/// Interrupt moderation.
pub const IMOD: usize = 0x24;
/// Event ring segment table size.
pub const ERSTSZ: usize = 0x28;
/// Event ring segment table address, 64 bits.
pub const ERSTBA: usize = 0x30;
/// Event ring dequeue pointer, 64 bits.
pub const ERDP: usize = 0x38;
/// The runtime registers the driver uses end here.
pub const RUNTIME_BYTES: usize = 0x40;

/// `IMAN`: interrupt pending, write one to clear.
pub const IMAN_IP: u32 = 1 << 0;
/// `IMAN`: interrupt enable.
pub const IMAN_IE: u32 = 1 << 1;
/// `IMOD`: at least 125 µs between interrupts, in units of 250 ns (4.17.2).
pub const IMOD_INTERVAL: u32 = 500;
/// `ERDP`: event handler busy, write one to clear.
pub const ERDP_EHB: u32 = 1 << 3;

// Extended capabilities (`xHCI` 7).

/// Capability id: USB Legacy Support.
pub const CAP_LEGACY: u32 = 1;
/// Capability id: Supported Protocol.
pub const CAP_PROTOCOL: u32 = 2;
/// `USBLEGSUP`: the firmware owns the controller.
pub const LEGSUP_BIOS: u32 = 1 << 16;
/// `USBLEGSUP`: the system owns it.
pub const LEGSUP_OS: u32 = 1 << 24;
/// `USBLEGCTLSTS`, at this offset from `USBLEGSUP` (7.1.2).
pub const LEGCTLSTS: usize = 4;
/// `USBLEGCTLSTS`: the bits to give back as read (reserved, preserve). The SMI
/// enables are bits 0, 4, 13, 14 and 15.
pub const LEGCTL_PRESERVE: u32 = 7 << 1 | 0xff << 5 | 7 << 17;
/// `USBLEGCTLSTS`: the three SMI statuses, write one to clear.
pub const LEGCTL_STATUS: u32 = 7 << 29;
/// The Supported Protocol capability's name, `"USB "` (7.2.2).
pub const PROTOCOL_USB: u32 = 0x2042_5355;
