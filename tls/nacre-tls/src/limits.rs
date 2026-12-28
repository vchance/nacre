//! What a hostile peer meets (docs/design-tls.md 8, "Sizes", and 9, "The power of a hostile
//! server"). Every bound is here, with the reason, and each has a test.

/// All of these are the defaults of [`Limits`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The whole handshake, from the first byte sent to the first byte of application data
    /// being possible. Design: 20 s.
    pub handshake_ms: u64,
    /// No byte from the peer for this long, at any time. Design: 20 s.
    pub silence_ms: u64,
    /// The whole connection. Design: the ten minutes `fetch` has.
    pub total_ms: u64,
    /// Plaintext we accept from the peer, in all. Design: 16 MiB.
    pub content_bytes: u64,
    /// Bytes the peer may send before the handshake is done: its certificate message is at
    /// most 65 535 bytes (rustls' own limit, a 3-byte length makes 16 MiB possible and rustls
    /// stops it) and the rest is small. So 160 KiB is generous.
    pub handshake_bytes: usize,
    /// What we send as the request, at most.
    pub request_bytes: usize,
}

impl Limits {
    pub const DEFAULT: Limits = Limits {
        handshake_ms: 20_000,
        silence_ms: 20_000,
        total_ms: 600_000,
        content_bytes: 16 * 1024 * 1024,
        handshake_bytes: 160 * 1024,
        request_bytes: 16 * 1024,
    };
}

impl Default for Limits {
    fn default() -> Limits {
        Limits::DEFAULT
    }
}

/// The input buffer. rustls joins the records of one handshake message *in this buffer*, and a message
/// may be 65 535 bytes (its own limit; the design's 8 and 9): up to five records of 5 bytes of header and
/// at most 16 384 + 256 of ciphertext (RFC 8446 section 5.2), and the one that follows. Six whole
/// records are the buffer (97.5 KiB), it never grows, and a peer cannot make us hold more. (It was
/// two records, and a message above about 33 000 bytes was refused although the design allows it.)
pub const INCOMING_BYTES: usize = 6 * (5 + 16_384 + 256);
