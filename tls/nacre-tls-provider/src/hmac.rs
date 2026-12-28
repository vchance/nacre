//! HMAC-SHA-256 and HMAC-SHA-384 for rustls (and so HKDF). One generic type instead of
//! upstream's `paste` macro.
use alloc::boxed::Box;
use core::marker::PhantomData;

use crypto_common::OutputSizeUser;
use digest::block_api::EagerHash;
use hmac::{KeyInit, Mac};
use rustls::crypto;
use sha2::{Sha256, Sha384};

struct Alg<D>(PhantomData<fn() -> D>);

struct Key<D: EagerHash>(hmac::Hmac<D>);

impl<D> crypto::hmac::Hmac for Alg<D>
where
    D: EagerHash + Send + Sync + 'static,
    hmac::Hmac<D>: Clone + Send + Sync,
{
    fn with_key(&self, key: &[u8]) -> Box<dyn crypto::hmac::Key> {
        // HMAC takes a key of any length (RFC 2104): `new_from_slice` cannot fail here.
        #[allow(clippy::unwrap_used)]
        let mac = hmac::Hmac::<D>::new_from_slice(key).unwrap();
        Box::new(Key(mac))
    }

    fn hash_output_len(&self) -> usize {
        <D as OutputSizeUser>::output_size()
    }
}

impl<D> crypto::hmac::Key for Key<D>
where
    D: EagerHash + Send + Sync + 'static,
    hmac::Hmac<D>: Clone + Send + Sync,
{
    fn sign_concat(&self, first: &[u8], middle: &[&[u8]], last: &[u8]) -> crypto::hmac::Tag {
        let mut ctx = self.0.clone();
        ctx.update(first);
        for m in middle {
            ctx.update(m);
        }
        ctx.update(last);
        crypto::hmac::Tag::new(&ctx.finalize().into_bytes()[..])
    }

    fn tag_len(&self) -> usize {
        <D as OutputSizeUser>::output_size()
    }
}

pub const SHA256: &dyn crypto::hmac::Hmac = &Alg::<Sha256>(PhantomData);
pub const SHA384: &dyn crypto::hmac::Hmac = &Alg::<Sha384>(PhantomData);
