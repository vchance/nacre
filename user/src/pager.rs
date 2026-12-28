//! Region calls and pager messages (docs/pager.md, M1). Check
//! `version().features & abi::feature::REGIONS` before using them.

use crate::mapping::Addr;
use crate::{Error, Message, check, slots, syscall, syscall8};
use abi::{call, fault};

/// Reserve a range in a controlled domain. The ceiling uses `abi::access`.
/// The deadline is a duration in nanoseconds, or `abi::NEVER`.
pub fn create(
    domain: u64,
    address: Addr,
    pages: u64,
    ceiling: u64,
    deadline: u64,
) -> Result<u64, Error> {
    // OCCUPIED can mean an overlapping address range. Retrying through
    // slots::placed would consume every free slot for the same overlap.
    let destination = slots::take()?;
    let args = [domain, address.get() as u64, pages, ceiling, deadline, destination, 0, 0];
    if let Err(error) = check(syscall8(call::REGION_CREATE, args)[0]) {
        slots::release(destination);
        return Err(error);
    }
    Ok(destination)
}

/// Attach up to two memory slots and a SEND endpoint. The badge is
/// delivered in the first word of the region fault. `FULL` if the region's
/// domain has `abi::region::MAX_ATTACHED` attached regions already, or all
/// domains together have no pager place left.
pub fn attach(
    region: u64,
    sources: [Option<u64>; 2],
    endpoint: u64,
    badge: u64,
) -> Result<(), Error> {
    let [a, b] = sources.map(|source| source.unwrap_or(abi::NO_SLOT));
    check(
        syscall8(
            call::REGION_ATTACH,
            [region, a, b, endpoint, badge, 0, 0, 0],
        )[0],
    )
}

/// Map 1..=512 pages from source index 0 or 1. Both offsets count pages.
/// Access uses `abi::access`, not the fault access codes.
pub fn map(
    region: u64,
    page: u64,
    source: u64,
    object_page: u64,
    count: u64,
    access: u64,
) -> Result<(), Error> {
    let args = [region, page, source, object_page, count, access, 0, 0];
    check(syscall8(call::REGION_MAP, args)[0])
}

/// One bounded step. Repeat with the same arguments until true.
pub fn unmap_step(region: u64, page: u64, count: u64) -> Result<bool, Error> {
    syscall(call::REGION_UNMAP, [region, page, count, 0]).map(|[done, _]| done != 0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub badge: u64,
    pub page: u64,
    /// One of `abi::fault::access`.
    pub access: u64,
}

impl Request {
    /// Only the kernel can set FAULT. An ordinary call with the same label
    /// and words must never be interpreted as authority to service a fault.
    pub fn of(message: &Message) -> Option<Self> {
        let [badge, page, access] = fault::region_request(message.info(), message.words)?;
        Some(Self {
            badge,
            page,
            access,
        })
    }
}

/// Retry at the faulting instruction.
pub fn retry() -> Message {
    Message::new(fault::reply::RESUME, [0; 4])
}

/// Fail the access. The kernel decides whether to recover or notify a supervisor.
pub fn fail(cause: u32) -> Message {
    Message::new(fault::reply::FAIL, [u64::from(cause), 0, 0, 0])
}
