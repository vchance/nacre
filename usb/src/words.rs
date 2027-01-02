//! Every word of the boot options that the kernel's parser (`iommu::config`)
//! or the root task's ([`crate::options`]) reads: the one list of each, so
//! that neither calls a word of the other's a mistake. An entry that ends in
//! `=` is the start of a word with a value; any other is a whole word. A test
//! (`iommu/tests/words.rs`) reads both parsers' source and fails for a word
//! that one of them reads and this file does not have.
//!
//! The words of test kernels (`kill-seed=` and the like) are not here: no
//! kernel for use reads them.

/// The kernel's own.
pub const KERNEL: &[&[u8]] = &[b"trusted-dma=", b"hot-plug-ports=", b"shared-groups=off", b"shared-groups=on"];

/// The root task's.
pub const ROOT: &[&[u8]] = &[b"usb=off", b"usb-keyboard=", b"usb-net=", b"usb-mouse=", b"nvme=off", b"nvme=on"];

/// What the kernel appends to the text it gives the root task
/// (`iommu::config::root_text`): no words of the owner's.
pub const FROM_KERNEL: &[&[u8]] = &[b"nacre-options=secure-boot", b"nacre-options=cut", b"nacre-options=unread"];

/// Whether `word` asks for no NVMe drive: it has `nvme` in it, in any case,
/// and is not exactly `nvme=on`. So a word run into its neighbour
/// (`usb-net=1,nvme=off`) still switches the drive off. It only narrows.
pub fn asks_no_nvme(word: &[u8]) -> bool {
    word != b"nvme=on" && word.windows(4).any(|four| four.eq_ignore_ascii_case(b"nvme"))
}

/// Whether `word` is one of `list`.
pub fn is_in(word: &[u8], list: &[&[u8]]) -> bool {
    list.iter().any(|&known| if known.ends_with(b"=") { word.starts_with(known) } else { word == known })
}
