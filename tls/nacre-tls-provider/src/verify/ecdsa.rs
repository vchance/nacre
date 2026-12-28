//! ECDSA verification. Upstream built the type names with `paste`; each algorithm is a
//! block-local type here, so the macro has nothing to concatenate.
use der::Decode;
use digest::Digest;
use pki_types::{AlgorithmIdentifier, InvalidSignature, SignatureVerificationAlgorithm, alg_id};
use signature::hazmat::PrehashVerifier;

macro_rules! ecdsa_verifier {
    ($name:ident, $public_key_algo:expr, $signature_alg_id:expr, $verifying_key:ty, $signature:ty, $hash:ty) => {
        pub const $name: &dyn SignatureVerificationAlgorithm = {
            #[derive(Debug)]
            struct Verifier;

            impl SignatureVerificationAlgorithm for Verifier {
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
                    let signature = <$signature>::from_der(signature).map_err(|_| InvalidSignature)?;
                    let verifying_key = <$verifying_key>::from_sec1_bytes(public_key).map_err(|_| InvalidSignature)?;
                    let digest = &<$hash>::digest(message);
                    verifying_key.verify_prehash(digest, &signature).map_err(|_| InvalidSignature)
                }
            }
            &Verifier
        };
    };
}

ecdsa_verifier! {ECDSA_P256_SHA256, alg_id::ECDSA_P256, alg_id::ECDSA_SHA256, p256::ecdsa::VerifyingKey, p256::ecdsa::DerSignature, sha2::Sha256}
ecdsa_verifier! {ECDSA_P256_SHA384, alg_id::ECDSA_P256, alg_id::ECDSA_SHA384, p256::ecdsa::VerifyingKey, p256::ecdsa::DerSignature, sha2::Sha384}
ecdsa_verifier! {ECDSA_P384_SHA256, alg_id::ECDSA_P384, alg_id::ECDSA_SHA256, p384::ecdsa::VerifyingKey, p384::ecdsa::DerSignature, sha2::Sha256}
ecdsa_verifier! {ECDSA_P384_SHA384, alg_id::ECDSA_P384, alg_id::ECDSA_SHA384, p384::ecdsa::VerifyingKey, p384::ecdsa::DerSignature, sha2::Sha384}
