//! TLS 1.3 for `fetch https://`: the policy over rustls (docs/design-tls.md).
//!
//! What is here, and nothing more:
//! - [`Config`]: the one configuration a program gets. TLS 1.3 only; the trust anchors are
//!   `webpki-roots`' and nobody else's; no client certificate, no resumption, no early data
//!   (for NTS key establishment only, the exporter secret is handed to `nacre-nts`).
//! - [`Refusal`]: every reason a connection ends without the file, named, with the clock it
//!   saw when the reason is a date.
//! - the clock rules ([`clock`]): no clock, or a clock earlier than the list of authorities
//!   in the image, is refused before one byte is sent.
//! - [`limits`]: the bounds a hostile peer meets.
//! - [`get`]: the driving loop over rustls' unbuffered interface.
//! - [`known_answers`]: the provider's known-answer tests, as a function a program can call.
//!
//! **There is no way to verify less.** No feature, cfg, test hook or environment variable turns
//! the certificate check off or widens what is trusted for a shipped build. The one thing a
//! test build does differently is the list of trust anchors ("Test roots" below), and the
//! checks that keep that out of images are in `scripts/check-tls.py`.
//!
//! # Test roots
//! The feature `test-roots` adds [`Config::with_test_roots`], which trusts a given list of
//! certificates *instead of* webpki-roots. Everything else is as shipped: the same verifier,
//! the same provider, the same versions. Only the host tests turn it on; a test that depends
//! on it fails to compile without it; `scripts/check-tls.py` fails if any other manifest names
//! it or if the program's feature graph contains it; and a test proves that the shipped
//! configuration refuses a chain from the test authority.
#![no_std]
#![forbid(unsafe_code)]
#![warn(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
// The cfgs below are the crypto crates', set by the config; rustc does not know them.
#![allow(unexpected_cfgs)]

// The three bare targets are built with the portable backends of the crypto crates
// (docs/third-party.md): a cfg that is lost (a RUSTFLAGS in the environment replaces the
// config's) would give vector code, which a bare target must not have. Nothing else notices
// a lost cfg for these five and the one of curve25519-dalek, so this does.
#[cfg(all(
    target_os = "none",
    not(all(
        poly1305_backend = "soft",
        aes_backend = "soft",
        polyval_backend = "soft",
        chacha20_backend = "soft",
        sha2_backend = "soft",
        curve25519_dalek_backend = "serial"
    ))
))]
compile_error!(
    "the portable-backend cfgs of tls/.cargo/config.toml are not all set (a RUSTFLAGS in the environment \
     replaces them): the build would have vector code in it"
);


extern crate alloc;

pub mod clock;
mod config;
mod driver;
pub mod limits;
mod refusal;

pub use clock::{Clock, ROOTS_PUBLISHED, stale_roots};
pub use limits::Limits;
pub use config::Config;
pub use driver::{Io, IoError, Outcome, get};
pub use nacre_tls_provider::Fill;
pub use nacre_tls_provider::kat as known_answers;
pub use refusal::{Phase, Refusal, Size};
