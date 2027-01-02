//! `parts` (`docs/design-strands.md` 7.5): which partitions the pool is made
//! of, and what is done with each. Asked of the file service.

use core::fmt::{Display, Formatter, Write};

use console::shell::Failure;
use user::files::proto::{PART_BYTES, PartLine};

use super::storage;
use super::volumes::{self, Sources};
use super::waiting::{self, What};

/// The most partitions that are printed: as many as the service can be given.
const MOST: usize = user::files::wiring::PARTS_MOST;

/// A size as people say it, in tenths, never more than it is.
struct Size(u64);

impl Display for Size {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        let (shift, unit) = if self.0 >= 1 << 30 { (30, "GiB") } else { (20, "MiB") };
        let tenths = u128::from(self.0) * 10 >> shift;
        write!(f, "{}.{} {unit}", tenths / 10, tenths % 10)
    }
}

/// So many blocks of the format, as a size.
fn blocks(count: u64) -> Size {
    Size(count.saturating_mul(nacre_fs::device::BLOCK as u64))
}

pub fn run(sources: Sources, out: &mut impl Write) -> Result<(), Failure> {
    let Some(grant) = sources.files else {
        return Err(Failure::Said("there is no file system"));
    };
    if sources.off {
        return Err(Failure::Said(volumes::OFF));
    }
    let named = volumes::pool_named(grant);
    let mut held = [0; MOST * PART_BYTES];
    let (count, free, data) = waiting::for_answer(What::Files, || {
        let mut session = storage::open(grant)?;
        let asked = (|| -> Result<(usize, u64, u64), Failure> {
            let [bytes, free, data, _] = session.parts().map_err(storage::said)?;
            let bytes = usize::try_from(bytes).ok().filter(|&bytes| bytes <= held.len() && bytes % PART_BYTES == 0);
            let bytes = bytes.ok_or(Failure::Said("the file system's answer makes no sense"))?;
            session.fetch(&mut held[..bytes]).map_err(storage::said)?;
            Ok((bytes / PART_BYTES, free, data))
        })();
        let _ = session.close();
        asked
    })?;
    match named.and_then(|named| console::volume::name(&[named], 0)) {
        Some(name) => write!(out, "{name}")?,
        None => write!(out, "the pool")?,
    }
    writeln!(out, "   {}, {} free", blocks(data), blocks(free))?;
    for line in held.as_chunks::<PART_BYTES>().0[..count].iter().map(PartLine::decode) {
        match line.place {
            Some(place) => write!(out, "  partition at {}", Size(place))?,
            None => write!(out, "  partition")?,
        }
        write!(out, "   {}   ", blocks(line.blocks))?;
        match line.state {
            0 => writeln!(out, "was once meant for this volume and is not part of it")?,
            1 => writeln!(out, "in use")?,
            2 => writeln!(out, "leaving: {} still to move", blocks(line.left))?,
            3 => writeln!(out, "leaving: empty")?,
            _ => writeln!(out, "has left")?,
        }
    }
    Ok(())
}
