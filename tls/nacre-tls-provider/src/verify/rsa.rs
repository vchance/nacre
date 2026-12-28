//! RSA verification (PKCS#1 v1.5 and PSS). Changes from upstream: no `paste`; and the key's
//! size is checked, 2048 to 8192 bits as `ring` does, because webpki leaves it to the provider and
//! the `rsa` crate itself takes keys from 1024 bits (so the lower bound is ours). The crate also
//! refuses a modulus above 8192 bits when it reads the key, so the upper bound here is a second
//! check of the same number, kept so that this file says what it accepts without the crate's help.
use pki_types::{AlgorithmIdentifier, InvalidSignature, SignatureVerificationAlgorithm, alg_id};
use rsa::pkcs1::DecodeRsaPublicKey;
use rsa::traits::PublicKeyParts;
use rsa::{PublicKey, pkcs1v15, pss};
use sha2::{Sha256, Sha384, Sha512};
use signature::Verifier;

/// Bits in the modulus: what `ring` accepts, and what CAs issue.
const MIN_BITS: usize = 2048;
const MAX_BITS: usize = 8192;

macro_rules! rsa_verifier {
    ($name:ident, $public_key_algo:expr, $signature_alg_id:expr, $verifying_key:ty, $signature:ty) => {
        pub const $name: &dyn SignatureVerificationAlgorithm = {
            #[derive(Debug)]
            struct V;

            impl SignatureVerificationAlgorithm for V {
                fn public_key_alg_id(&self) -> AlgorithmIdentifier {
                    $public_key_algo
                }

                fn signature_alg_id(&self) -> AlgorithmIdentifier {
                    $signature_alg_id
                }

                fn verify_signature(
                    &self,
                    public_key: &[u8],
                    message: &[u8],
                    signature: &[u8],
                ) -> Result<(), InvalidSignature> {
                    let public_key = PublicKey::from_pkcs1_der(public_key).map_err(|_| InvalidSignature)?;
                    let bits = public_key.n().bit_width() as usize;
                    if !(MIN_BITS..=MAX_BITS).contains(&bits) {
                        return Err(InvalidSignature);
                    }
                    let signature = <$signature>::try_from(signature).map_err(|_| InvalidSignature)?;
                    <$verifying_key>::new(public_key).verify(message, &signature).map_err(|_| InvalidSignature)
                }
            }
            &V
        };
    };
}

rsa_verifier!(RSA_PKCS1_SHA256, alg_id::RSA_ENCRYPTION, alg_id::RSA_PKCS1_SHA256, pkcs1v15::VerifyingKey<Sha256>, pkcs1v15::Signature);
rsa_verifier!(RSA_PKCS1_SHA384, alg_id::RSA_ENCRYPTION, alg_id::RSA_PKCS1_SHA384, pkcs1v15::VerifyingKey<Sha384>, pkcs1v15::Signature);
rsa_verifier!(RSA_PKCS1_SHA512, alg_id::RSA_ENCRYPTION, alg_id::RSA_PKCS1_SHA512, pkcs1v15::VerifyingKey<Sha512>, pkcs1v15::Signature);
rsa_verifier!(RSA_PSS_SHA256, alg_id::RSA_ENCRYPTION, alg_id::RSA_PSS_SHA256, pss::VerifyingKey<Sha256>, pss::Signature);
rsa_verifier!(RSA_PSS_SHA384, alg_id::RSA_ENCRYPTION, alg_id::RSA_PSS_SHA384, pss::VerifyingKey<Sha384>, pss::Signature);
rsa_verifier!(RSA_PSS_SHA512, alg_id::RSA_ENCRYPTION, alg_id::RSA_PSS_SHA512, pss::VerifyingKey<Sha512>, pss::Signature);
