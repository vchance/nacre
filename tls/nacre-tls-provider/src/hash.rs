//! SHA-256 and SHA-384 for rustls. Upstream wrote one macro with `paste` to make the names;
//! here one generic type does it.
use alloc::boxed::Box;
use core::marker::PhantomData;

use digest::{Digest, OutputSizeUser};
use rustls::crypto::hash;
use sha2::{Sha256, Sha384};

struct Alg<D>(PhantomData<fn() -> D>, hash::HashAlgorithm);

struct Ctx<D>(D);

impl<D> hash::Hash for Alg<D>
where
    D: Digest + Clone + Send + Sync + 'static,
{
    fn start(&self) -> Box<dyn hash::Context> {
        Box::new(Ctx(D::new()))
    }

    fn hash(&self, data: &[u8]) -> hash::Output {
        hash::Output::new(&D::digest(data)[..])
    }

    fn output_len(&self) -> usize {
        <D as OutputSizeUser>::output_size()
    }

    fn algorithm(&self) -> hash::HashAlgorithm {
        self.1
    }
}

impl<D> hash::Context for Ctx<D>
where
    D: Digest + Clone + Send + Sync + 'static,
{
    fn fork_finish(&self) -> hash::Output {
        hash::Output::new(&self.0.clone().finalize()[..])
    }

    fn fork(&self) -> Box<dyn hash::Context> {
        Box::new(Ctx(self.0.clone()))
    }

    fn finish(self: Box<Self>) -> hash::Output {
        hash::Output::new(&self.0.finalize()[..])
    }

    fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }
}

pub const SHA256: &dyn hash::Hash = &Alg::<Sha256>(PhantomData, hash::HashAlgorithm::SHA256);
pub const SHA384: &dyn hash::Hash = &Alg::<Sha384>(PhantomData, hash::HashAlgorithm::SHA384);
