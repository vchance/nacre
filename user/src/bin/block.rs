//! One virtio-blk function (`docs/virtio-blk.md`). The note is a proposal,
//! and this program is not embedded: `boot::MAX_IMAGES` is 17, and once the
//! root task has given up the boot seed it has ten slots for the nine it
//! needs (`abi/CHANGELOG.md`).
//!
//! What `PCI_INFO` can answer is decided here, before `PCI_CLAIM`. The
//! common configuration lives in a BAR, and the kernel measures BAR
//! addresses only as it hands the function out, so the feature bits are
//! not visible until then.
#![no_std]
#![no_main]

use nacre_blk::{decide, BeforeClaim, Refuse};
use user::{pci_info, println};

user::program!(main);

/// The device control, the slot root lends.
const CONTROL: u64 = 0;

fn main(_argument: usize) {
    // The mark bits `decide` uses are `abi::dma::quality`.
    const _: () = assert!(abi::dma::quality::CONFINED == 1);
    const _: () = assert!(abi::dma::quality::WEAKER == 2);
    const _: () = assert!(abi::dma::quality::TRUSTED == 4);
    match scan() {
        Ok(what) => println!("block: {what}"),
        Err(what) => println!("block: {what}"),
    }
}

fn scan() -> Result<&'static str, &'static str> {
    let mut index = 0;
    loop {
        let Some(function) = pci_info(CONTROL, index, 0).map_err(|_| "no device control")? else {
            return Err("no virtio-blk function");
        };
        match decide(function.vendor, function.device, function.quality) {
            BeforeClaim::Refuse(Refuse::NotBlock) => index += 1,
            BeforeClaim::Refuse(_) => return Err("virtio-blk was refused before it was claimed"),
            BeforeClaim::Proceed(_) => {
                return Ok(
                    "virtio-blk may be claimed; its registers are in a BAR the kernel does not locate",
                );
            }
        }
    }
}
