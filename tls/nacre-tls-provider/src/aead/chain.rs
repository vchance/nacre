//! Limits on the handshake messages of the server, applied where their plaintext first appears: in the decrypter, before rustls joins the
//! records of a message and parses it into one allocation for each entry (rustls has no limit of its own below its message limit of 65 535
//! bytes, which holds about 10 000 certificates of one byte or 16 000 names of a `CertificateRequest`; the host peaks were 1.2 MiB and 769 KiB,
//! before any signature is checked: the reviews of T3, S1). No rustls code is changed: this is a filter on the bytes that the provider's own
//! decrypter hands to rustls. (The messages in the clear, before the first key, are limited by `nacre-tls` on the raw records: `driver.rs`.)
//!
//! It follows the framing of handshake messages across records (a message may span records, and a record may hold several messages), refuses a
//! message whose length is above the limit of its type as soon as its four header bytes are in, and, for a `Certificate` (type 11), reads the
//! lengths of its list and counts the entries and the extensions of each. It keeps no byte of any message.
//!
//! The limits and why a sound server stays below them (docs/design-tls.md, "T3 as built"):
//!
//! | message | most (bytes of body) | a sound server |
//! |---|---|---|
//! | `Certificate` | 65 535 (rustls'), at most [`MOST`] = 10 certificates in all, the end certificate included, and in each at most [`EXTENSIONS_MOST`] extensions of [`EXTENSIONS_BYTES_MOST`] bytes together | a chain of 2 to 5, with an OCSP staple and a few SCTs on the end certificate |
//! | `CertificateRequest` | [`REQUEST_MOST`] = 8 192 | none, or a list of a few authorities (about 100 bytes each); a server that lists a whole public root store (about 15 KiB) is refused: rare on public sites |
//! | `EncryptedExtensions` | [`ENCRYPTED_MOST`] = 4 096 | under 100 bytes (ALPN, supported groups, server name) |
//! | `CertificateVerify` | [`VERIFY_MOST`] = 2 048 | 4 + signature: 64 (ECDSA) to 1 024 (RSA-8192) |
//! | `Finished` | [`FINISHED_MOST`] = 64 | 32 or 48 (the hash) |
//! | `NewSessionTicket` | [`TICKET_MOST`] = 8 192 | 200 to 1 000 (some stateless ones 2 000) |
//! | `KeyUpdate` | [`KEY_UPDATE_MOST`] = 16 | 1 |
//! | anything else | [`OTHER_MOST`] = 256 | rustls refuses these messages anyway |
use alloc::boxed::Box;

use rustls::ContentType;
use rustls::crypto::cipher::{InboundOpaqueMessage, InboundPlainMessage, MessageDecrypter};

/// What the error of a chain that is too long says (`nacre-tls` maps it to a refusal of its own).
pub const TOO_MANY: &str = "nacre: more certificates in the chain than the limit";
/// What the error of an empty handshake message says.
pub const TOO_EMPTY: &str = "nacre: an empty handshake message";
/// What the error of a message, or a part of one, that is over its limit says.
pub const TOO_BIG: &str = "nacre: a handshake message, or a part of it, is larger than the limit";

/// The most certificates in a chain that is taken, **the end certificate included**: it, up to six intermediates (webpki's limit) and a root some
/// servers send, with room for one more.
pub const MOST: usize = 10;
/// The most extensions of one certificate entry.
pub const EXTENSIONS_MOST: usize = 8;
/// The most bytes of extensions of one certificate entry (an OCSP staple is 1 to 5 KiB).
pub const EXTENSIONS_BYTES_MOST: usize = 16 * 1024;
/// The limits of the other messages (see the table above).
pub const REQUEST_MOST: usize = 8 * 1024;
pub const ENCRYPTED_MOST: usize = 4 * 1024;
pub const VERIFY_MOST: usize = 2 * 1024;
pub const FINISHED_MOST: usize = 64;
pub const TICKET_MOST: usize = 8 * 1024;
pub const KEY_UPDATE_MOST: usize = 16;
pub const OTHER_MOST: usize = 256;
/// The most handshake messages that begin in one record. A server's whole handshake flight has five, and tickets come a few at a time; rustls
/// keeps 40 bytes for each message of a record, so a record filled with messages of one byte (3 200 of them) costs more than 100 KiB.
pub const RECORD_MESSAGES_MOST: usize = 32;
/// rustls' own limit of a handshake message.
pub const CERTIFICATE_MOST: usize = 0xffff;

const CERTIFICATE: u8 = 11;

/// The most bytes of the body of a handshake message of type `kind`.
pub const fn body_most(kind: u8) -> usize {
    match kind {
        CERTIFICATE => CERTIFICATE_MOST,
        13 => REQUEST_MOST,
        8 => ENCRYPTED_MOST,
        15 => VERIFY_MOST,
        20 => FINISHED_MOST,
        4 => TICKET_MOST,
        24 => KEY_UPDATE_MOST,
        _ => OTHER_MOST,
    }
}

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

/// What the message is over its limit in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Violation {
    /// More than [`MOST`] certificates.
    Certificates,
    /// A message with no body: no TLS 1.3 message of a server has none.
    Empty,
    /// A message, or the extensions of an entry, larger than its limit, or more extensions than [`EXTENSIONS_MOST`].
    Big,
}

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
    /// In the extensions of an entry: the bytes of the header of the extension seen (0 to 3), its body left, its length so far, how many.
    ext_head: usize,
    ext_body: usize,
    ext_len: usize,
    ext_count: usize,
    /// What the filter has refused: it refuses the same for ever (a refused connection is dead, and the state is not that of a message).
    failed: Option<Violation>,
}

impl Default for Chain {
    fn default() -> Self {
        Chain::new()
    }
}

impl Chain {
    pub const fn new() -> Chain {
        Chain {
            head: [0; 4],
            head_have: 0,
            kind: 0,
            left: 0,
            part: Part::ContextLen,
            need: 1,
            value: 0,
            certificates: 0,
            ext_head: 0,
            ext_body: 0,
            ext_len: 0,
            ext_count: 0,
            failed: None,
        }
    }

    /// Takes the handshake plaintext of the next record: one call for each record, since the messages that begin in it are counted. `Err` when a message is over the limit of its type, or a `Certificate` holds more than [`MOST`]
    /// certificates, or an entry's extensions are over theirs. A message whose lengths are not those of a message is not this filter's to refuse:
    /// rustls does.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<(), Violation> {
        if let Some(violation) = self.failed {
            return Err(violation);
        }
        let verdict = self.parse(bytes);
        if let Err(violation) = verdict {
            self.failed = Some(violation);
        }
        verdict
    }

    fn parse(&mut self, mut bytes: &[u8]) -> Result<(), Violation> {
        let mut messages = 0;
        while let Some((&first, rest)) = bytes.split_first() {
            if self.left == 0 && self.head_have < 4 {
                if let Some(slot) = self.head.get_mut(self.head_have) {
                    *slot = first;
                }
                self.head_have += 1;
                bytes = rest;
                if self.head_have == 4 {
                    messages += 1;
                    if messages > RECORD_MESSAGES_MOST {
                        return Err(Violation::Big);
                    }
                    let [kind, a, b, c] = self.head;
                    self.kind = kind;
                    self.left = usize::from(a) << 16 | usize::from(b) << 8 | usize::from(c);
                    if self.left > body_most(kind) {
                        return Err(Violation::Big);
                    }
                    if self.left == 0 {
                        return Err(Violation::Empty);
                    }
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

    fn byte(&mut self, b: u8) -> Result<(), Violation> {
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
                                return Err(Violation::Certificates);
                            }
                            self.start(Part::Entry, n)
                        }
                        _ => {
                            if n > EXTENSIONS_BYTES_MOST {
                                return Err(Violation::Big);
                            }
                            self.ext_head = 0;
                            self.ext_body = 0;
                            self.ext_count = 0;
                            self.start(Part::Ext, n)
                        }
                    }
                }
            }
            Part::Ext => {
                if self.ext_body > 0 {
                    self.ext_body -= 1;
                } else {
                    // A header byte: two of type, two of length.
                    match self.ext_head {
                        2 => self.ext_len = usize::from(b) << 8,
                        3 => {
                            self.ext_len |= usize::from(b);
                            self.ext_count += 1;
                            if self.ext_count > EXTENSIONS_MOST {
                                return Err(Violation::Big);
                            }
                            self.ext_body = self.ext_len;
                        }
                        _ => {}
                    }
                    self.ext_head = if self.ext_head == 3 { 0 } else { self.ext_head + 1 };
                }
                self.need -= 1;
                if self.need == 0 {
                    self.after(Part::Ext);
                }
            }
            Part::Context | Part::Entry => {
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
        if plain.typ == ContentType::Handshake {
            match self.chain.feed(plain.payload) {
                Ok(()) => {}
                Err(Violation::Certificates) => return Err(rustls::Error::General(TOO_MANY.into())),
                Err(Violation::Big) => return Err(rustls::Error::General(TOO_BIG.into())),
                Err(Violation::Empty) => return Err(rustls::Error::General(TOO_EMPTY.into())),
            }
        }
        Ok(plain)
    }
}
