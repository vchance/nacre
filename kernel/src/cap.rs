//! Capabilities: a program's only way to name a kernel object. A program refers
//! to one by its slot number; the table itself lives in the kernel, so a program
//! cannot forge an entry or name an object it was not given. Portable.
#![forbid(unsafe_code)]

pub const SLOTS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EndpointId(pub usize);

#[derive(Clone, Copy)]
pub enum Right {
    Send,
    Receive,
}

#[derive(Clone, Copy)]
pub enum Capability {
    Empty,
    Endpoint {
        endpoint: EndpointId,
        send: bool,
        receive: bool,
    },
}

impl Capability {
    pub fn send(endpoint: EndpointId) -> Self {
        Capability::Endpoint {
            endpoint,
            send: true,
            receive: false,
        }
    }

    pub fn receive(endpoint: EndpointId) -> Self {
        Capability::Endpoint {
            endpoint,
            send: false,
            receive: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    NoCapability,
    NotPermitted,
}

pub struct Table([Capability; SLOTS]);

impl Table {
    /// Fills the first slots from `initial`; panics if it does not fit.
    pub fn new(initial: &[Capability]) -> Self {
        let mut slots = [Capability::Empty; SLOTS];
        slots[..initial.len()].copy_from_slice(initial);
        Table(slots)
    }

    /// The endpoint in `slot`, if the capability there allows `right`.
    pub fn endpoint(&self, slot: u64, right: Right) -> Result<EndpointId, Error> {
        let slot = usize::try_from(slot).map_err(|_| Error::NoCapability)?;
        match self.0.get(slot) {
            Some(&Capability::Endpoint {
                endpoint,
                send,
                receive,
            }) => {
                let allowed = match right {
                    Right::Send => send,
                    Right::Receive => receive,
                };
                if allowed {
                    Ok(endpoint)
                } else {
                    Err(Error::NotPermitted)
                }
            }
            _ => Err(Error::NoCapability),
        }
    }
}
