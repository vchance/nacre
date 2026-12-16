//! PCI functions and Intel VT-d (`docs/iommu.md` sections 11 and 12).

/// Until the units are driven: a machine with no PCI functions to hand out.
impl nacre_core::dma::DmaHost for crate::machine::Hw {}
