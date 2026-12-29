// ----- standard library imports
use std::sync::Arc;
// ----- extra library imports
use async_trait::async_trait;
use bcr_common::{
    cashu,
    client::{admin::clowder::Client as ClowderClient, mint::Client as MintClient},
    core::keys as core_keys,
    ecash,
    wire::{
        attestation as wire_attestation, clowder as wire_clowder, keys as wire_keys,
        swap as wire_swap,
    },
};
// ----- local imports
use crate::{
    core::{self, clients::TreasuryService},
    error::{Error, Result},
    persistence::SignatureOwner,
    vault, TStamp,
};

// ----- end imports

/// how long the mint commitment for a swap stays valid
const SWAP_COMMITMENT_EXPIRY: time::Duration = time::Duration::minutes(1);

/// Gives the vault the view of core it needs. In the merged binary core is in-process, so this
/// calls the service directly instead of going back out over HTTP.
pub struct WildcatCl {
    pub core: Arc<core::service::Service>,
    /// the local clowder node, to discover this mint's betas
    pub clowder: Arc<ClowderClient>,
}

/// the vault swaps as alpha, free of charge: core has no fees to hand over
struct NoFees;

#[async_trait]
impl TreasuryService for NoFees {
    async fn store_proofs(&self, proofs: Vec<cashu::Proof>) -> Result<()> {
        debug_assert!(proofs.is_empty(), "alpha swaps are free of charge");
        Ok(())
    }
}

impl WildcatCl {
    /// asks this mint's betas, in turn, to attest the issuance of `inputs`
    async fn attest_issuance(
        &self,
        inputs: Vec<wire_keys::ProofFingerprint>,
    ) -> Result<wire_attestation::IssuanceAttestation> {
        let betas = self.clowder.get_betas().await?.mints;
        // this mint is the alpha whose issuance the betas attest
        let alpha_id = self.core.alpha_id;
        let request = wire_attestation::IssuanceAttestationRequest { alpha_id, inputs };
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
                &alpha_id,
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
        // same call the /v1/checkstate handler makes, so the expiry cleanups it performs still
        // happen on the same schedule
        let now = time::OffsetDateTime::now_utc();
        let states = self.core.check_state(&ys, now).await?;
        Ok(states)
    }

    async fn keyset_info(&self, kid: cashu::Id) -> Result<ecash::KeySetInfo> {
        let kinfo = self.core.info(kid).await?;
        Ok(kinfo.into())
    }

    async fn keys(&self, kid: cashu::Id) -> Result<ecash::KeySet> {
        let keyset = self.core.keys(kid).await?;
        Ok(core_keys::to_keyset(&keyset, None))
    }
    async fn swap(
        &self,
        c_inputs: Vec<cashu::Proof>,
        c_outputs: Vec<cashu::BlindedMessage>,
        now: TStamp,
    ) -> Result<Vec<cashu::BlindSignature>> {
        // during the settlement window core only swaps beta-signed commitments: committing
        // now would reserve the inputs for a swap that is then refused
        if self.core.in_settle_window(now) {
            return Err(Error::ServiceUnavailable);
        }
        // betas attest and accept the swap only while they see this mint online
        let perceived = self.clowder.get_mint_perceived_state().await?;
        if perceived.alpha_state != wire_clowder::MintState::Online {
            tracing::warn!(
                "vault merge refused: betas perceive this mint as {:?}",
                perceived.alpha_state
            );
            return Err(Error::ServiceUnavailable);
        }
        let fps = wire_attestation::project_to_fingerprints(&c_inputs)?;
        let attestation = self.attest_issuance(fps.clone()).await?;
        let expiry = now + SWAP_COMMITMENT_EXPIRY;
        let request = wire_swap::SwapCommitmentRequest {
            inputs: wire_attestation::AttestedFingerprints {
                inputs: fps,
                attestation,
            },
            outputs: c_outputs
                .iter()
                .cloned()
                .map(ecash::BlindedMessage::try_from)
                .collect::<std::result::Result<_, _>>()
                .map_err(|e| Error::Internal(format!("vault outputs conversion: {e}")))?,
            expiry: expiry.unix_timestamp() as u64,
            wallet_key: self.core.alpha_id,
        };
        let (_, commitment) = self
            .core
            .commit_to_swap_privileged(request, now, SignatureOwner::Alpha)
            .await?;
        let inputs = c_inputs
            .into_iter()
            .map(ecash::Proof::try_from)
            .collect::<std::result::Result<_, _>>()
            .map_err(|e| Error::Internal(format!("vault inputs conversion: {e}")))?;
        let outputs = c_outputs
            .into_iter()
            .map(ecash::BlindedMessage::try_from)
            .collect::<std::result::Result<_, _>>()
            .map_err(|e| Error::Internal(format!("vault outputs conversion: {e}")))?;
        self.core
            .swap(&NoFees, inputs, outputs, commitment, now)
            .await
    }
}
