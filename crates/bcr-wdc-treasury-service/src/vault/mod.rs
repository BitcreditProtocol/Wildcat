// ----- standard library imports
use std::sync::Arc;
// ----- extra library imports
use async_trait::async_trait;
use bcr_common::{cashu, ecash};
// ----- local modules
mod clients;
mod service;
// ----- local imports
use crate::{error::Result, TStamp};

// ----- end imports

pub use clients::WildcatCl;
pub use service::Service;

#[derive(Clone)]
pub struct Reserve(pub Arc<Service>);

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Balance {
    pub debit: cashu::Amount,
    pub debit_reserved: cashu::Amount,
    pub credit: cashu::Amount,
}

#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait Repository: Send + Sync {
    async fn store_proofs(&self, proofs: Vec<cashu::Proof>) -> Result<()>;
    async fn load_proofs(&self, ys: Vec<cashu::PublicKey>) -> Result<Vec<cashu::Proof>>;
    async fn list_ys(&self) -> Result<Vec<cashu::PublicKey>>;
    async fn delete_proofs(&self, ys: &[cashu::PublicKey]) -> Result<()>;
}

#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait WildcatClient: Send + Sync {
    async fn check_spent(&self, proofs: Vec<cashu::PublicKey>) -> Result<Vec<cashu::ProofState>>;
    async fn keyset_info(&self, kid: cashu::Id) -> Result<ecash::KeySetInfo>;
    async fn keys(&self, kid: cashu::Id) -> Result<ecash::KeySet>;
    /// canonical committed swap (beta attestation, mint commitment, swap), so clowder is
    /// informed of the movement. Every input must carry its DLEQ proof for the attestation
    async fn swap(
        &self,
        inputs: Vec<cashu::Proof>,
        outputs: Vec<cashu::BlindedMessage>,
        now: TStamp,
    ) -> Result<Vec<cashu::BlindSignature>>;
    async fn reserve(&self, ys: Vec<cashu::PublicKey>, deadline: TStamp) -> Result<()>;
}
