use alloc::sync::Arc;
use alloc::vec::Vec;

use rustls::client::Resumption;
use rustls::{ClientConfig, RootCertStore};

use crate::clock::{self, Clock, Reading};
use crate::refusal::Refusal;
use nacre_tls_provider::Fill;

/// The configuration of a connection: built once by the program, used for each `get`.
pub struct Config {
    pub(crate) rustls: Arc<ClientConfig>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) floor: u64,
    anchors: Vec<rustls::pki_types::TrustAnchor<'static>>,
    /// The protocol the server must select before anything is sent to it.
    pub(crate) must_select: Option<&'static [u8]>,
}

impl Config {
    /// The shipped configuration. TLS 1.3 only; trusts `webpki-roots` and nothing else; ALPN
    /// `http/1.1`; no client certificate, no resumption, no early data, no key logging
    /// (but see [`Config::for_key_establishment`]).
    ///
    /// `entropy` fills a slice with random bytes and says `false` if it cannot (the generator
    /// is not seeded): then every connection ends in [`Refusal::NoRandom`] before one byte is
    /// sent. It is called with nothing else in mind: it is not used to make anything weaker.
    pub fn new(entropy: Fill, clock: Arc<dyn Clock>) -> Result<Config, Refusal> {
        let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        Config::build(roots, entropy, clock)
    }

    /// Trust `roots` (DER certificates) **instead of** the shipped list. For tests only.
    #[cfg(feature = "test-roots")]
    pub fn with_test_roots(
        roots: &[&[u8]],
        entropy: Fill,
        clock: Arc<dyn Clock>,
    ) -> Result<Config, Refusal> {
        let mut store = RootCertStore::empty();
        for der in roots {
            store
                .add(rustls::pki_types::CertificateDer::from(der.to_vec()))
                .map_err(|_| Refusal::BadEncoding)?;
        }
        Config::build(store, entropy, clock)
    }

    /// Trust `roots` and use `provider` for the cryptography, **instead of** the shipped ones. For the
    /// fuzz target `tls_records`, whose provider has records with no encryption, so that the fuzzer's
    /// bytes reach the handshake parser. Only test builds have it (`scripts/check-tls.py`).
    #[cfg(feature = "test-provider")]
    pub fn with_test_provider(
        provider: rustls::crypto::CryptoProvider,
        roots: &[&[u8]],
        clock: Arc<dyn Clock>,
    ) -> Result<Config, Refusal> {
        let mut store = RootCertStore::empty();
        for der in roots {
            store
                .add(rustls::pki_types::CertificateDer::from(der.to_vec()))
                .map_err(|_| Refusal::BadEncoding)?;
        }
        Config::build_with(store, Arc::new(provider), clock)
    }

    fn build(roots: RootCertStore, entropy: Fill, clock: Arc<dyn Clock>) -> Result<Config, Refusal> {
        Config::build_with(roots, Arc::new(nacre_tls_provider::provider(entropy)), clock)
    }

    fn build_with(
        roots: RootCertStore,
        provider: Arc<rustls::crypto::CryptoProvider>,
        clock: Arc<dyn Clock>,
    ) -> Result<Config, Refusal> {
        let floor = clock::floor();
        let anchors = roots.roots.clone();
        let time = Arc::new(clock::Provider { clock: clock.clone(), floor });
        let mut config = ClientConfig::builder_with_details(provider, time)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| Refusal::Protocol(alloc::string::ToString::to_string(&e)))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = Vec::from([b"http/1.1".to_vec()]);
        config.resumption = Resumption::disabled();
        config.enable_early_data = false;
        config.enable_secret_extraction = false;
        config.enable_sni = true;
        Ok(Config { rustls: Arc::new(config), clock, floor, anchors, must_select: None })
    }

    /// The configuration for NTS key establishment (RFC 8915): this one, with
    /// ALPN `ntske/1`, and the connection's exporter secret given to `secret`
    /// and to nothing else. What is trusted and how it is checked are the
    /// same; `secret` takes no other secret of the connection (`nacre-nts`).
    /// Nothing is sent to a server that does not select the protocol.
    pub fn for_key_establishment(&self, secret: Arc<nacre_nts::Secret>) -> Config {
        let mut config = (*self.rustls).clone();
        config.alpn_protocols = Vec::from([nacre_nts::ke::ALPN.to_vec()]);
        config.key_log = secret;
        Config {
            rustls: Arc::new(config),
            clock: self.clock.clone(),
            floor: self.floor,
            anchors: self.anchors.clone(),
            must_select: Some(nacre_nts::ke::ALPN),
        }
    }

    /// The authorities this configuration trusts, which the host tests compare with
    /// `webpki-roots`: for the shipped configuration they are those and no others.
    pub fn trust_anchors(&self) -> &[rustls::pki_types::TrustAnchor<'static>] {
        &self.anchors
    }

    /// Rules 1 and 2 of design 7, now. `get` does this first.
    pub fn check_clock(&self) -> Result<u64, Refusal> {
        clock::check(&*self.clock, self.floor)
    }

    pub(crate) fn reading(&self) -> Reading {
        Reading { unix: self.clock.unix_time().unwrap_or(0), source: self.clock.source().into() }
    }
}
