// ----- standard library imports
use std::sync::Arc;
// ----- extra library imports
use async_trait::async_trait;
use bcr_common::{
    cashu,
    client::{
        admin::{clowder::Client as ClowderClient, treasury::SUError},
        core::Client as CoreClient,
        mint::Client as MintClient,
    },
    ecash,
    wire::{attestation as wire_attestation, clowder as wire_clowder, keys as wire_keys},
};
use bitcoin::secp256k1;
// ----- local imports
use crate::{
    error::{Error, Result},
    vault, TStamp,
};

// ----- end imports

/// how long the mint commitment for a swap stays valid
const SWAP_COMMITMENT_EXPIRY: time::Duration = time::Duration::minutes(1);

#[derive(Clone)]
pub struct WildcatCl {
    pub core: Arc<CoreClient>,
    /// the local clowder node, to discover this mint's betas
    pub clowder: Arc<ClowderClient>,
    /// this mint's node id: the alpha to attest for, wallet key of the swap commitment and
    /// key the commitment is verified with
    pub my_pk: secp256k1::PublicKey,
}

impl WildcatCl {
    /// asks this mint's betas, in turn, to attest the issuance of `inputs`
    async fn attest_issuance(
        &self,
        inputs: Vec<wire_keys::ProofFingerprint>,
    ) -> Result<wire_attestation::IssuanceAttestation> {
        let betas = self.clowder.get_betas().await?.mints;
        let request = wire_attestation::IssuanceAttestationRequest {
            alpha_id: self.my_pk,
            inputs,
        };
        let mut last_err = Error::Internal(String::from("no beta available for attestation"));
        for beta in betas {
            let beta_cl = MintClient::new(beta.mint);
            let attestation = match beta_cl.post_attest_issuance(&request).await {
                Ok(attestation) => attestation,
                Err(e) => {
                    tracing::warn!("beta {} attestation failed: {e}", beta.node_id);
                    last_err = e.into();
                    continue;
                }
            };
            let checked = wire_attestation::authenticate_attestation_fingerprints(
                &self.my_pk,
                &request.inputs,
                &attestation,
                |beta_id| *beta_id == beta.node_id,
            );
            match checked {
                Ok(()) => return Ok(attestation),
                Err(e) => {
                    tracing::warn!("beta {} returned an invalid attestation: {e}", beta.node_id);
                    last_err = e.into();
                }
            }
        }
        Err(last_err)
    }
}

#[async_trait]
impl vault::WildcatClient for WildcatCl {
    async fn check_spent(&self, ys: Vec<cashu::PublicKey>) -> Result<Vec<cashu::ProofState>> {
        let states = self.core.check_state(ys).await?;
        Ok(states)
    }
    async fn keyset_info(&self, kid: cashu::Id) -> Result<ecash::KeySetInfo> {
        let kinfo = self.core.keyset_info(kid).await?;
        Ok(kinfo)
    }
    async fn keys(&self, kid: cashu::Id) -> Result<ecash::KeySet> {
        let keyset = self.core.keys(kid).await?;
        Ok(keyset)
    }
    async fn swap(
        &self,
        c_inputs: Vec<cashu::Proof>,
        c_outputs: Vec<cashu::BlindedMessage>,
        now: TStamp,
    ) -> Result<Vec<cashu::BlindSignature>> {
        // betas attest and accept the swap only while they see this mint online
        let perceived = self.clowder.get_mint_perceived_state().await?;
        if perceived.alpha_state != wire_clowder::MintState::Online {
            tracing::warn!(
                "vault merge refused: betas perceive this mint as {:?}",
                perceived.alpha_state
            );
            return Err(Error::ServiceUnavailable(SUError::Unknown));
        }
        let fps = wire_attestation::project_to_fingerprints(&c_inputs)?;
        let attestation = self.attest_issuance(fps.clone()).await?;
        let expiry = now + SWAP_COMMITMENT_EXPIRY;
        let (_, commitment) = self
            .core
            .commit_swap(
                fps,
                c_outputs
                    .iter()
                    .cloned()
                    .map(ecash::BlindedMessage::try_from)
                    .collect::<std::result::Result<Vec<_>, _>>()?,
                expiry.unix_timestamp() as u64,
                self.my_pk,
                self.my_pk,
                attestation,
            )
            .await?;
        let inputs = c_inputs
            .into_iter()
            .map(ecash::Proof::try_from)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let outputs = c_outputs
            .into_iter()
            .map(ecash::BlindedMessage::try_from)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let signatures = self.core.swap(inputs, outputs, commitment).await?;
        Ok(signatures.into_iter().map(From::from).collect())
    }
    async fn reserve(&self, ys: Vec<cashu::PublicKey>, deadline: TStamp) -> Result<()> {
        let ys = ys.into_iter().map(|y| *y).collect();
        self.core.reserve(ys, deadline).await?;
        Ok(())
    }
}
