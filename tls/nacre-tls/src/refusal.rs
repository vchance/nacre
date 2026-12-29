//! Every reason a connection ends without the file.
use alloc::string::{String, ToString};
use core::fmt;

use crate::clock::Reading;
use rustls::CertificateError as C;
use rustls::{AlertDescription, Error as E};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The system has no good source of random numbers: nothing was sent.
    NoRandom,
    /// The system has no clock (nothing was sent), or its clock went back to before the roots'
    /// date during the handshake.
    NoClock,
    /// The clock is earlier than the list of authorities in this build (or than 2024): a dead
    /// battery or a default. Nothing was sent.
    ClockTooEarly { reading: Reading, floor: u64 },
    /// The server does not speak TLS 1.3 (it answered with another version, or with an alert
    /// for the version, or it has no suite or group in common).
    NoTls13,
    /// The certificate is not for the host name asked for.
    WrongName,
    /// The certificate's last day has passed, by the clock we have.
    Expired(Reading),
    /// The certificate's first day has not come, by the clock we have.
    NotYetValid(Reading),
    /// No authority we trust signed it (a self-signed certificate is this too).
    UnknownIssuer,
    /// The chain is not acceptable: a certificate that is not an authority is used as one, an end
    /// certificate is also a CA, the path is too long or breaks a constraint. (Without `std`,
    /// rustls does not say which.)
    BadChain,
    /// The certificate may not be used for a server (key usage, extended key usage).
    WrongUsage,
    /// A signature does not match: in a certificate, or the server's proof it holds the key.
    BadSignature,
    /// The signature algorithm is not one we accept.
    UnsupportedSignature,
    /// The certificate, or a message, could not be read.
    BadEncoding,
    /// Some other thing wrong with the certificate.
    BadCertificate,
    /// The server sent an alert; the description is its name.
    Alert(String),
    /// The server broke the protocol; what rustls says.
    Protocol(String),
    /// The connection ended without a `close_notify`: what came may be a part of the answer.
    Truncated,
    /// The connection ended before the answer began.
    Closed,
    /// The transport failed.
    Io,
    /// A time limit passed; which.
    Timeout(Phase),
    /// A size limit passed; which.
    TooLarge(Size),
    /// Our own caller's mistake (an empty or unusable host name, a request too big).
    Usage(&'static str),
    /// The caller's sink said stop.
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The handshake took longer than allowed.
    Handshake,
    /// The peer was silent longer than allowed.
    Silence,
    /// The whole connection took longer than allowed.
    Total,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Size {
    /// More than the limit of plaintext.
    Content,
    /// More than the limit of bytes before the handshake was done.
    Handshake,
    /// A record larger than the protocol allows, or than the buffer.
    Record,
    /// A handshake message larger than 65 535 bytes (rustls' limit).
    Message,
    /// More than ten certificates in the chain, the end certificate included (`nacre_tls_provider::aead::chain`).
    Chain,
}

impl Refusal {
    #[allow(deprecated)]
    /// What rustls said, in our words. `now` is what the clock read when the error came.
    pub(crate) fn from_rustls(e: E, now: impl FnOnce() -> Reading) -> Refusal {
        match e {
            E::FailedToGetRandomBytes => Refusal::NoRandom,
            E::FailedToGetCurrentTime => Refusal::NoClock,
            E::InvalidCertificate(c) => match c {
                C::NotValidForName | C::NotValidForNameContext { .. } => Refusal::WrongName,
                C::Expired | C::ExpiredContext { .. } => Refusal::Expired(now()),
                C::NotValidYet | C::NotValidYetContext { .. } => Refusal::NotYetValid(now()),
                C::UnknownIssuer => Refusal::UnknownIssuer,
                C::InvalidPurpose | C::InvalidPurposeContext { .. } => Refusal::WrongUsage,
                C::BadSignature => Refusal::BadSignature,
                C::UnsupportedSignatureAlgorithm
                | C::UnsupportedSignatureAlgorithmContext { .. }
                | C::UnsupportedSignatureAlgorithmForPublicKeyContext { .. } => Refusal::UnsupportedSignature,
                C::BadEncoding => Refusal::BadEncoding,
                C::Other(_) => Refusal::BadChain,
                _ => Refusal::BadCertificate,
            },
            E::PeerIncompatible(_) => Refusal::NoTls13,
            E::AlertReceived(AlertDescription::ProtocolVersion | AlertDescription::HandshakeFailure) => {
                Refusal::NoTls13
            }
            E::AlertReceived(a) => Refusal::Alert(alloc::format!("{a:?}")),
            E::PeerSentOversizedRecord | E::InvalidMessage(rustls::InvalidMessage::MessageTooLarge) => Refusal::TooLarge(Size::Record),
            E::InvalidMessage(rustls::InvalidMessage::HandshakePayloadTooLarge) => Refusal::TooLarge(Size::Message),
            E::General(what) if what == nacre_tls_provider::aead::chain::TOO_MANY => Refusal::TooLarge(Size::Chain),
            E::General(what) if what == nacre_tls_provider::aead::chain::TOO_BIG => Refusal::TooLarge(Size::Message),
            other => Refusal::Protocol(other.to_string()),
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::NoRandom => f.write_str("no good random source on this machine"),
            Refusal::NoClock => f.write_str("this machine has no clock set, or its clock went wrong, so certificates cannot be checked"),
            Refusal::ClockTooEarly { reading, floor } => {
                write!(f, "the clock is too early to be right: {reading}; this build's authorities are from ")?;
                crate::clock::date(*floor, f)
            }
            Refusal::NoTls13 => f.write_str("this server does not speak TLS 1.3"),
            Refusal::WrongName => f.write_str("the certificate is not for this host name"),
            Refusal::Expired(r) => write!(f, "the certificate has expired ({r})"),
            Refusal::NotYetValid(r) => write!(f, "the certificate is not valid yet ({r})"),
            Refusal::UnknownIssuer => f.write_str("the certificate was not issued by an authority this build trusts"),
            Refusal::BadChain => f.write_str("the certificate chain is not acceptable"),
            Refusal::WrongUsage => f.write_str("the certificate may not be used for a server"),
            Refusal::BadSignature => f.write_str("a signature in the handshake is wrong"),
            Refusal::UnsupportedSignature => f.write_str("the certificate uses a signature we do not accept"),
            Refusal::BadEncoding => f.write_str("a certificate could not be read"),
            Refusal::BadCertificate => f.write_str("the certificate is not acceptable"),
            Refusal::Alert(a) => write!(f, "the server refused: {a}"),
            Refusal::Protocol(p) => write!(f, "the server broke the protocol: {p}"),
            Refusal::Truncated => f.write_str("the connection ended before the server said it was done: the answer may be cut"),
            Refusal::Closed => f.write_str("the server closed the connection before it answered"),
            Refusal::Io => f.write_str("the connection failed"),
            Refusal::Timeout(Phase::Handshake) => f.write_str("the handshake took too long"),
            Refusal::Timeout(Phase::Silence) => f.write_str("the server was silent too long"),
            Refusal::Timeout(Phase::Total) => f.write_str("the transfer took too long"),
            Refusal::TooLarge(Size::Content) => f.write_str("the answer is larger than the limit"),
            Refusal::TooLarge(Size::Handshake) => f.write_str("the server sent too much before the handshake was done"),
            Refusal::TooLarge(Size::Record) => f.write_str("the server sent a record that is too large"),
            Refusal::TooLarge(Size::Message) => f.write_str("the server sent a handshake message that is too large"),
            Refusal::TooLarge(Size::Chain) => f.write_str("the server sent more than 10 certificates"),
            Refusal::Usage(s) => write!(f, "{s}"),
            Refusal::Stopped => f.write_str("stopped"),
        }
    }
}

impl core::error::Error for Refusal {}
