//! A limit on the number of certificates in the server's `Certificate` message, applied where the handshake's plaintext first appears: in the
//! decrypter, before rustls joins the records of the message and parses it into one allocation for each certificate (rustls has no limit
//! of its own; its message limit is 65 535 bytes, which holds about 10 000 certificates of one byte, and a vector of them is over 1 MiB
//! of heap, before any signature is checked: the review of T3, S1). No rustls code is changed: this is a filter on the bytes that the
//! provider's own decrypter hands to rustls.
//!
//! It follows the framing of handshake messages across records (a message may span records, and a record may hold several messages)
//! and, for a `Certificate` (type 11), reads the lengths of its list and counts the entries. It keeps no byte of the message.
use alloc::boxed::Box;

use rustls::ContentType;
use rustls::crypto::cipher::{InboundOpaqueMessage, InboundPlainMessage, MessageDecrypter};

/// What the error of a chain that is too long says (`nacre-tls` maps it to a refusal of its own).
pub const TOO_MANY: &str = "nacre: more certificates in the chain than the limit";

/// The most certificates in a chain that is taken: the end certificate, up to six intermediates (webpki's limit) and a root some servers send.
pub const MOST: usize = 10;

const CERTIFICATE: u8 = 11;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    /// The length of the request context (1 byte), the context, then the list's length (3 bytes).
    ContextLen,
    Context,
    ListLen,
    /// The length of a certificate (3 bytes), the certificate, the length of its extensions (2 bytes), the extensions.
    EntryLen,
    Entry,
    ExtLen,
    Ext,
    /// Past the list.
    Done,
}

/// The chain has more certificates than [`MOST`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooMany;

/// The state of the filter: where in a handshake message the next byte of plaintext is.
#[derive(Clone, Debug)]
pub struct Chain {
    head: [u8; 4],
    head_have: usize,
    kind: u8,
    /// Bytes of the current message's body not yet seen.
    left: usize,
    part: Part,
    /// Bytes of the current part not yet seen (a length's bytes while it is read).
    need: usize,
    value: usize,
    certificates: usize,
}

impl Default for Chain {
    fn default() -> Self {
        Chain::new()
    }
}

impl Chain {
    pub const fn new() -> Chain {
        Chain { head: [0; 4], head_have: 0, kind: 0, left: 0, part: Part::ContextLen, need: 1, value: 0, certificates: 0 }
    }

    /// Takes the next bytes of handshake plaintext. `Err` when a `Certificate` message holds more than [`MOST`] certificates. A message
    /// whose lengths are not those of a message is not this filter's to refuse: rustls does.
    pub fn feed(&mut self, mut bytes: &[u8]) -> Result<(), TooMany> {
        while let Some((&first, rest)) = bytes.split_first() {
            if self.left == 0 && self.head_have < 4 {
                if let Some(slot) = self.head.get_mut(self.head_have) {
                    *slot = first;
                }
                self.head_have += 1;
                bytes = rest;
                if self.head_have == 4 {
                    let [kind, a, b, c] = self.head;
                    self.kind = kind;
                    self.left = usize::from(a) << 16 | usize::from(b) << 8 | usize::from(c);
                    self.head_have = if self.left == 0 { 0 } else { 4 };
                    self.part = Part::ContextLen;
                    self.need = 1;
                    self.value = 0;
                    self.certificates = 0;
                }
                continue;
            }
            // Inside a body: the bytes of this message.
            let take = bytes.len().min(self.left);
            let (body, later) = bytes.split_at_checked(take).unwrap_or((&[], &[]));
            if self.kind == CERTIFICATE {
                for &b in body {
                    self.byte(b)?;
                }
            }
            bytes = later;
            self.left -= take;
            if self.left == 0 {
                self.head_have = 0;
            }
        }
        Ok(())
    }

    fn byte(&mut self, b: u8) -> Result<(), TooMany> {
        match self.part {
            Part::ContextLen | Part::ListLen | Part::EntryLen | Part::ExtLen => {
                self.value = self.value << 8 | usize::from(b);
                self.need -= 1;
                if self.need == 0 {
                    let n = self.value;
                    self.value = 0;
                    match self.part {
                        Part::ContextLen => self.start(Part::Context, n),
                        Part::ListLen if n == 0 => self.part = Part::Done,
                        Part::ListLen => self.start(Part::EntryLen, 3),
                        Part::EntryLen => {
                            self.certificates += 1;
                            if self.certificates > MOST {
                                return Err(TooMany);
                            }
                            self.start(Part::Entry, n)
                        }
                        _ => self.start(Part::Ext, n),
                    }
                }
            }
            Part::Context | Part::Entry | Part::Ext => {
                self.need -= 1;
                if self.need == 0 {
                    self.after(self.part);
                }
            }
            Part::Done => {}
        }
        Ok(())
    }

    /// Next come `n` bytes of `part` (a length or a body); a body of none is over at once.
    fn start(&mut self, part: Part, n: usize) {
        self.part = part;
        self.need = n;
        if n == 0 {
            self.after(part);
        }
    }

    /// What follows a body that is over.
    fn after(&mut self, body: Part) {
        match body {
            Part::Context => self.start(Part::ListLen, 3),
            Part::Entry => self.start(Part::ExtLen, 2),
            _ => self.start(Part::EntryLen, 3),
        }
    }
}

/// A decrypter that passes on what the inner one opens, after the filter has seen the handshake bytes of it.
pub struct Watch {
    inner: Box<dyn MessageDecrypter>,
    chain: Chain,
}

impl Watch {
    pub fn around(inner: Box<dyn MessageDecrypter>) -> Box<dyn MessageDecrypter> {
        Box::new(Watch { inner, chain: Chain::new() })
    }
}

impl MessageDecrypter for Watch {
    fn decrypt<'a>(&mut self, m: InboundOpaqueMessage<'a>, seq: u64) -> Result<InboundPlainMessage<'a>, rustls::Error> {
        let plain = self.inner.decrypt(m, seq)?;
        if plain.typ == ContentType::Handshake && self.chain.feed(plain.payload).is_err() {
            return Err(rustls::Error::General(TOO_MANY.into()));
        }
        Ok(plain)
    }
}
