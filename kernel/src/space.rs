//! A program's address space, from `nacre-core`, fixed to this machine. Only
//! the page-table test builds one itself; the scheduler makes the rest.

use crate::machine::Hw;

pub use nacre_core::space::USER_BASE;

pub type AddressSpace = nacre_core::space::AddressSpace<Hw>;
