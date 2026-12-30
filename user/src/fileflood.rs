//! A program with a budget that floods the file service (`docs/realtime.md`
//! 9): what the service does for it is charged to it, and another program's
//! reservation holds meanwhile.

use crate::files::{Error, Session, wiring};
use crate::{clock, context_info, println};
use nacre_files::proto::{self, kind};

/// Names in the folder each listing reads.
const NAMES: usize = 300;
/// How long each of the two floods goes on.
const FLOOD_NS: u64 = 1_000_000_000;

/// Floods the service, paying from the context in [`wiring::HOME`], which the
/// program's one thread is bound to, and says what that budget was charged.
pub fn flood() -> Result<(), Error> {
    let mut session = Session::open(wiring::SERVICE)?;
    let root = proto::ROOT_HANDLE;
    let folder = match session.lookup(root, 0, "flood") {
        Ok(folder) => folder,
        Err(_) => session.create(root, 0, "flood", kind::DIR, 0, false)?,
    };
    let mut name = *b"entry000";
    for n in 0..NAMES {
        (name[5], name[6], name[7]) = (b'0' + (n / 100) as u8, b'0' + (n / 10 % 10) as u8, b'0' + (n % 10) as u8);
        let name = core::str::from_utf8(&name).unwrap_or("entry");
        let entry = session.create(folder, 0, name, kind::FILE, 0, false)?;
        session.release(entry)?;
    }
    // Not on the stack: this is inlined into the `main` every role shares.
    let mut into = alloc::vec![0u8; 16 * 1024];
    let charged = || context_info(wiring::HOME).map(|info| info.used).map_err(Error::Call);
    // A request with next to nothing for the service to do, then one with much.
    let (mut small, before, until) = (0u64, charged()?, clock() + FLOOD_NS);
    while clock() < until {
        session.stat(folder, 0)?;
        small += 1;
    }
    let small_ns = charged()? - before;
    let (mut listings, before, until) = (0u64, charged()?, clock() + FLOOD_NS);
    while clock() < until {
        session.list_stat(folder, 0, b"", &mut into)?;
        listings += 1;
    }
    let listing_ns = charged()? - before;
    println!(
        "fileflood: {small} stats charged {} us, {} ns each; {listings} listings of {NAMES} names (a part each) charged {} us, {} ns each",
        small_ns / 1000,
        small_ns / small.max(1),
        listing_ns / 1000,
        listing_ns / listings.max(1),
    );
    session.close()?;
    Ok(())
}

/// The other program: it wants the CPU all the time, so it has its whole
/// budget each period or misses one.
pub fn tick() -> Result<(), Error> {
    let until = clock() + 3 * FLOOD_NS;
    while clock() < until {
        core::hint::spin_loop();
    }
    let info = context_info(wiring::HOME).map_err(Error::Call)?;
    println!(
        "fileflood: the other program: {} periods, {} us used, {} periods missed",
        info.periods,
        info.used / 1000,
        info.misses
    );
    Ok(())
}
