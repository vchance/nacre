//! Page tables, from `nacre-core`, fixed to this machine.

use nacre_core::arch::Arch;

use crate::machine::Hw;

pub use nacre_core::mm::{Kind, PAGE, Region, Table};

pub type Mapper<'a> = nacre_core::mm::Mapper<'a, Hw>;

/// Where the kernel sees the physical address `physical`. Only x86-64's page
/// table code needs it directly.
#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
pub fn virt(physical: usize) -> usize {
    Hw::virt(physical)
}
