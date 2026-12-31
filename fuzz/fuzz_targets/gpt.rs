//! Arbitrary bytes as a disk with a GUID partition table, read whole and read
//! block by block as a driver does, for any size the first bytes claim. Nothing
//! may panic or allocate without bound, and every table that is accepted keeps
//! its own rules: partitions inside the disk, in order, not overlapping.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_gpt::{Error, partitions, partitions_capped};

fn check(blocks: u64, found: &[nacre_gpt::Partition]) {
    let mut last = None;
    for part in found {
        assert!(part.start <= part.end && part.end < blocks, "a partition outside the disk");
        assert!(part.blocks().is_some_and(|n| n >= 1));
        assert!(last.is_none_or(|end| part.start > end), "partitions overlap or are not in order");
        last = Some(part.end);
    }
}

fuzz_target!(|input: &[u8]| {
    let Some((&shape, rest)) = input.split_first() else { return };
    let block = if shape & 1 == 0 { 512 } else { 4096 };
    // Whole: only the bytes there are, cut to whole blocks.
    let whole = &rest[..rest.len() / block * block];
    if let Ok(found) = partitions(whole, block) {
        check((whole.len() / block) as u64, &found);
    }
    // As a driver reads: a disk of any size, of which the input is the start;
    // what is past it reads as zeros, and a read past the disk fails.
    let blocks = if rest.len() >= 8 { u64::from_le_bytes(rest[..8].try_into().expect("8 bytes")) } else { 2 };
    let most = if shape & 2 == 0 { usize::MAX } else { 4 };
    let mut read = |lba: u64, into: &mut [u8]| -> Result<(), Error> {
        assert!(into.len() <= 2 << 20, "one read asks for more than a table can hold");
        let end = lba.checked_add((into.len() / block) as u64).ok_or(Error::Read)?;
        if end > blocks {
            return Err(Error::Read);
        }
        let at = usize::try_from(lba).ok().and_then(|lba| lba.checked_mul(block));
        for (n, byte) in into.iter_mut().enumerate() {
            *byte = at.and_then(|at| at.checked_add(n)).and_then(|i| rest.get(i)).copied().unwrap_or(0);
        }
        Ok(())
    };
    if let Ok(found) = partitions_capped(blocks, block, most, &mut read) {
        check(blocks, &found);
    }
});
