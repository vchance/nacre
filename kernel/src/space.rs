//! A program's address space, from `nacre-core`, fixed to this machine.

use crate::machine::Hw;

pub use nacre_core::space::{USER_BASE, USER_END};

pub type AddressSpace = nacre_core::space::AddressSpace<Hw>;
