//! Page tables, from `nacre-core`, fixed to this machine.

use crate::machine::Hw;

pub use nacre_core::mm::{Kind, PAGE, Region, Table};

pub type Mapper<'a> = nacre_core::mm::Mapper<'a, Hw>;
