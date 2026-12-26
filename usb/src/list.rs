//! Reading `xhci`'s list (`user::link::usb::LIST`), record by record. The
//! driver is not trusted to end it: a reading takes [`most_calls`] calls at
//! most, and stops when it is late, whatever is answered.

/// The index asked for once no more records are kept: past any list.
pub const PAST: u64 = 1 << 20;

/// What one call was answered with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    /// A record.
    Record([u64; 4]),
    /// No record at that place, and the port still being listed, or 0.
    End(u64),
    /// Something else: the reading ends.
    Other,
}

/// What was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Listed<const N: usize> {
    /// The first `count` are records.
    pub records: [[u64; 4]; N],
    /// How many are kept.
    pub count: usize,
    /// The port whose device is being listed or waits to be, or 0.
    pub busy: u64,
    /// There are more records than are kept.
    pub more: bool,
}

/// The calls a reading of `N` records takes at most: one for each, one that
/// finds there are more, and one past the end.
pub const fn most_calls(records: usize) -> usize {
    records + 2
}

/// Reads the list through `ask`, which is given the index. `late` is asked
/// before each call, and what it gives ends the reading as an error.
pub fn read<const N: usize, E>(
    mut ask: impl FnMut(u64) -> Result<Answer, E>,
    mut late: impl FnMut() -> Option<E>,
) -> Result<Listed<N>, E> {
    let mut listed = Listed {
        records: [[0; 4]; N],
        count: 0,
        busy: 0,
        more: false,
    };
    loop {
        if let Some(error) = late() {
            return Err(error);
        }
        // Past the records that are kept, the end is asked for at once.
        let index = if listed.more {
            PAST
        } else {
            listed.count as u64
        };
        match ask(index)? {
            Answer::Record(record) if listed.count < N => {
                listed.records[listed.count] = record;
                listed.count += 1;
            }
            Answer::Record(_) if !listed.more => listed.more = true,
            // A record past any list: a driver that would never end it.
            Answer::Record(_) | Answer::Other => return Ok(listed),
            Answer::End(busy) => {
                listed.busy = busy;
                return Ok(listed);
            }
        }
    }
}
