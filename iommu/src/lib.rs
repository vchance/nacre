//! Intel VT-d (docs/iommu.md section 11), portable and without `unsafe`: the
//! caller supplies the firmware's table as bytes, and access to a unit's
//! registers and to the frames its tables are in, so the same code runs on the
//! host against a model of the hardware.
//!
//! * [`dmar`]: the ACPI `DMAR` table, and which unit a PCI function is under.
//! * [`config`]: the boot options.
//! * [`vtd`]: a remapping unit: its capabilities, tables, invalidation,
//!   faults and interrupt remapping.
//! * [`rule`]: whether a PCI function may be handed out, and with what mark.
//! * [`share`]: the group of a function that shares one, whether one of its
//!   members may be handed out, and how the others are held off.
//! * [`ports`]: whether an endpoint behind a root port that is one of several
//!   functions may be handed out, and how the other ports are kept from it.
//! * [`report`]: all of the above as text, for a machine nothing is known of
//!   (docs/design-nvme.md section 7). It only reads.
//!
//! Everything read from a table, a register or a file is untrusted in form:
//! every walk is bounded and nothing panics on what it finds. In meaning it
//! is trusted (ARCHITECTURE.md section 3: firmware's tables are).
//!
//! Section numbers are of the VT-d specification, revision 4.0 (June 2022,
//! D51397-015).
#![no_std]
#![forbid(unsafe_code)]

pub mod config;
pub mod dmar;
pub mod ports;
pub mod report;
pub mod rule;
pub mod share;
pub mod vtd;
