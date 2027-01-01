//! The two pieces of Network Time Security (RFC 8915) that rustls and our
//! provider do not give (`docs/design-time.md`).
//!
//! **The exporter.** NTS takes the keys of its time packets from the TLS
//! connection that agreed them (RFC 8915 section 5.1). rustls 0.23 exports
//! them from its connection with `std` only, and we drive the unbuffered one,
//! so `Secret` takes the connection's exporter secret through rustls' key log
//! hook and does the derivation of RFC 8446 section 7.5 itself. The secret is
//! held in this program's memory alone, is written to no log, and is wiped
//! when the keys are taken (`take_keys`), and on drop. The keys are `Key`s:
//! not copied, never printed, wiped on drop. Wiping is by plain stores that
//! the compiler is told are looked at; what the crates under this keep in
//! their own state while they work is theirs (`aes` and `digest` wipe it, as
//! the provider turns their `zeroize` on).
//!
//! **AES-SIV** (RFC 5297), as `AEAD_AES_SIV_CMAC_256`, which RFC 8915 makes
//! mandatory: `seal` and `open`, over the `aes-siv` crate.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod cert;
pub mod ke;
pub mod ntp;
pub mod policy;

use alloc::vec::Vec;
use core::fmt;
use core::sync::atomic::{AtomicU8, AtomicUsize, Ordering::SeqCst};

use aes_siv::KeyInit;
use aes_siv::siv::Aes128Siv;
use rustls::KeyLog;
use rustls::crypto::hash::Hash;
use rustls::crypto::tls13::{Hkdf, HkdfUsingHmac, OkmBlock};

/// The label NTS exports its keys with (RFC 8915 section 5.1).
pub const NTS_LABEL: &[u8] = b"EXPORTER-network-time-security";
/// `AEAD_AES_SIV_CMAC_256`'s number.
pub const AEAD_AES_SIV_CMAC_256: u16 = 15;
/// The bytes of one of its keys.
pub const KEY: usize = 32;

/// The longest exporter secret: SHA-384's.
const SECRET_MOST: usize = 48;

/// HKDF-Expand-Label (RFC 8446 section 7.1) of `secret`, with the hash its
/// length says (32 bytes SHA-256, 48 SHA-384). False, and `out` is not to be
/// used, for another length of secret or more output than HKDF gives.
pub fn expand_label(secret: &[u8], label: &[u8], context: &[u8], out: &mut [u8]) -> bool {
    let hkdf = match secret.len() {
        32 => HkdfUsingHmac(nacre_tls_provider::hmac::SHA256),
        48 => HkdfUsingHmac(nacre_tls_provider::hmac::SHA384),
        _ => return false,
    };
    let (Ok(length), Ok(label_length), Ok(context_length)) =
        (u16::try_from(out.len()), u8::try_from(6 + label.len()), u8::try_from(context.len()))
    else {
        return false;
    };
    hkdf.expander_for_okm(&OkmBlock::new(secret))
        .expand_slice(&[&length.to_be_bytes(), &[label_length], b"tls13 ", label, &[context_length], context], out)
        .is_ok()
}

/// One key of `AEAD_AES_SIV_CMAC_256`. It cannot be copied, prints nothing of
/// itself and is wiped when it is dropped.
pub struct Key([u8; KEY]);

impl Key {
    /// `bytes` is copied, and the caller's array wiped.
    pub fn new(bytes: &mut [u8; KEY]) -> Self {
        let key = Key(*bytes);
        erase(bytes);
        key
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        erase(&mut self.0);
    }
}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Key(..)")
    }
}

/// The two keys of one key establishment.
#[derive(Debug)]
pub struct Keys {
    pub to_server: Key,
    pub to_client: Key,
}

fn erase(bytes: &mut [u8]) {
    bytes.fill(0);
    core::hint::black_box(bytes);
}

/// The exporter secret of one connection. Give it to the connection's
/// `ClientConfig` as its `key_log`; use one for one connection.
pub struct Secret {
    bytes: [AtomicU8; SECRET_MOST],
    length: AtomicUsize,
}

impl Secret {
    pub const fn new() -> Self {
        Secret { bytes: [const { AtomicU8::new(0) }; SECRET_MOST], length: AtomicUsize::new(0) }
    }

    /// TLS-Exporter (RFC 8446 section 7.5). False if the connection has not
    /// given its secret, or it was wiped.
    pub fn export(&self, label: &[u8], context: &[u8], out: &mut [u8]) -> bool {
        let length = self.length.load(SeqCst);
        let hash: &dyn Hash = match length {
            32 => nacre_tls_provider::hash::SHA256,
            48 => nacre_tls_provider::hash::SHA384,
            _ => return false,
        };
        let mut secret = [0; SECRET_MOST];
        for (to, from) in secret.iter_mut().zip(&self.bytes) {
            *to = from.load(SeqCst);
        }
        let mut derived = [0; SECRET_MOST];
        let done = expand_label(&secret[..length], label, hash.hash(b"").as_ref(), &mut derived[..length])
            && expand_label(&derived[..length], b"exporter", hash.hash(context).as_ref(), out);
        erase(&mut secret);
        erase(&mut derived);
        done
    }

    /// The client's and the server's key for `AEAD_AES_SIV_CMAC_256` (RFC
    /// 8915 section 5.1; the protocol is NTPv4, number 0). They are taken
    /// once: the secret is wiped, whether or not there were keys to give.
    pub fn take_keys(&self) -> Option<Keys> {
        let aead = AEAD_AES_SIV_CMAC_256.to_be_bytes();
        let mut keys = Keys { to_server: Key([0; KEY]), to_client: Key([0; KEY]) };
        let done = self.export(NTS_LABEL, &[0, 0, aead[0], aead[1], 0], &mut keys.to_server.0)
            && self.export(NTS_LABEL, &[0, 0, aead[0], aead[1], 1], &mut keys.to_client.0);
        self.wipe();
        done.then_some(keys)
    }

    pub fn wipe(&self) {
        self.length.store(0, SeqCst);
        for byte in &self.bytes {
            byte.store(0, SeqCst);
        }
    }
}

impl Default for Secret {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.wipe();
    }
}

/// Says nothing of what it holds.
impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

impl KeyLog for Secret {
    fn will_log(&self, label: &str) -> bool {
        label == "EXPORTER_SECRET"
    }

    fn log(&self, label: &str, _client_random: &[u8], secret: &[u8]) {
        if !self.will_log(label) || secret.len() > SECRET_MOST {
            return;
        }
        for (to, &from) in self.bytes.iter().zip(secret) {
            to.store(from, SeqCst);
        }
        self.length.store(secret.len(), SeqCst);
    }
}

/// `AEAD_AES_SIV_CMAC_256`: the synthetic IV, then the ciphertext. `headers`
/// are authenticated and not encrypted; for NTS they are the packet up to the
/// field and then the nonce (RFC 8915 section 5.6). `None` for more headers
/// than SIV takes.
pub fn seal(key: &Key, headers: &[&[u8]], plaintext: &[u8]) -> Option<Vec<u8>> {
    Aes128Siv::new((&key.0).into()).encrypt(headers, plaintext).ok()
}

/// The plaintext of `sealed`, if the key, the headers and every byte are as
/// they were sealed.
pub fn open(key: &Key, headers: &[&[u8]], sealed: &[u8]) -> Option<Vec<u8>> {
    Aes128Siv::new((&key.0).into()).decrypt(headers, sealed).ok()
}
