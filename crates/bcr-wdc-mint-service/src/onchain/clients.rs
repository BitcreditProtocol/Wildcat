// ----- standard library imports
use std::sync::Arc;
// ----- extra library imports
use async_trait::async_trait;
use bcr_common::{
    cashu,
    client::{
        admin::{clowder::Client as ClowderRestClient, core::RNFError},
        clowder::ClowderNatsClient,
    },
    core::{keys as core_keys, maturity::active_keyset, signature},
    ecash,
    wire::{
        attestation::AttestedFingerprints, clowder as wire_clowder, keys as wire_keys,
        melt as wire_melt, mint as wire_mint,
    },
};
use bitcoin::secp256k1::PublicKey;
use uuid::Uuid;
// ----- local imports
use crate::{
    core::{self as mint_core, service::ListFilters},
    error::{Error, Result},
    onchain::{ClowderClient, MeltOnchainOrder, VaultService, WildcatClient},
    vault, TStamp,
};

// ----- end imports

/// Gives onchain the view of core it needs. In the merged binary core is in-process, so every
/// call goes straight to the service.
pub struct WildcatCl {
    pub core: Arc<mint_core::service::Service>,
}

#[async_trait]
impl WildcatClient for WildcatCl {
    async fn sign(&self, blinds: Vec<cashu::BlindedMessage>) -> Result<Vec<cashu::BlindSignature>> {
        self.core.sign_blinds(&blinds).await
    }

    async fn burn(&self, inputs: Vec<cashu::Proof>) -> Result<()> {
        self.core.burn(inputs).await?;
        Ok(())
    }

    async fn reserve_inputs(&self, inputs: Vec<cashu::PublicKey>, deadline: TStamp) -> Result<()> {
        self.core.reserve(inputs, deadline).await
    }

    async fn keyset_info(&self, kid: cashu::Id) -> Result<ecash::KeySetInfo> {
        let info = self.core.info(kid).await?;
        Ok(info.into())
    }

    async fn keyset(&self, kid: cashu::Id) -> Result<ecash::KeySet> {
        let keyset = self.core.keys(kid).await?;
        Ok(core_keys::to_keyset(&keyset, None))
    }

    async fn get_active_keyset(&self) -> Result<cashu::Id> {
        let filters = ListFilters {
            unit: Some(ecash::DEFAULT_CURRENCY_UNIT),
            ..Default::default()
        };
        let infos: Vec<ecash::KeySetInfo> = self
            .core
            .list_info(filters)
            .await?
            .into_iter()
            .map(From::from)
            .collect();
        let now = TStamp::now_utc().unix_timestamp() as u64;
        active_keyset(&infos, true, now)
            .map(|info| info.id.into())
            .ok_or(Error::Internal(String::from(
                "no active debit keyset found",
            )))
    }

    async fn verify_fingerprints(&self, fps: &[wire_keys::ProofFingerprint]) -> Result<()> {
        let fps: Vec<signature::ProofFingerprint> = fps.iter().cloned().map(From::from).collect();
        self.core.verify_fingerprints(&fps).await
    }

    async fn verify_proofs(&self, ps: &[cashu::Proof]) -> Result<()> {
        self.core.verify_proofs(ps).await
    }

    async fn check_spendable(
        &self,
        proofs: Vec<cashu::PublicKey>,
    ) -> Result<Vec<cashu::ProofState>> {
        let now = TStamp::now_utc();
        self.core.check_state(&proofs, now).await
    }
}

pub struct ClowderCl {
    pub rest: Arc<ClowderRestClient>,
    pub nats: Arc<ClowderNatsClient>,
    pub min_confirmations: u32,
}

#[async_trait]
impl ClowderClient for ClowderCl {
    async fn request_to_pay_bill(
        &self,
        req: wire_clowder::RequestToPayEbillRequest,
        resp: wire_clowder::RequestToPayEbillResponse,
    ) -> Result<()> {
        self.nats.request_to_pay_bill(req, resp).await?;
        Ok(())
    }

    async fn request_onchain_mint_address(
        &self,
        qid: Uuid,
        kid: cashu::Id,
    ) -> Result<bitcoin::Address> {
        let (info, address_response) = futures::try_join!(
            self.rest.get_info(),
            self.rest.request_mint_address(qid, kid)
        )?;
        let address = address_response
            .address
            .require_network(info.network)
            .map_err(|e| Error::Internal(e.to_string()))?;
        Ok(address)
    }

    async fn verify_onchain_mint_payment(
        &self,
        qid: Uuid,
        kid: cashu::Id,
        payment_amount: bitcoin::Amount,
        expiry: TStamp,
    ) -> Result<bitcoin::Amount> {
        let expiry = expiry.unix_timestamp().max(0) as u64;
        let response = self
            .rest
            .verify_mint_payment(qid, kid, self.min_confirmations, payment_amount, expiry)
            .await?;
        Ok(response.amount)
    }

    async fn mint_onchain(
        &self,
        qid: Uuid,
        kid: cashu::Id,
        signatures: Vec<cashu::BlindSignature>,
    ) -> Result<Vec<cashu::BlindSignature>> {
        let output_amount = signatures
            .iter()
            .fold(0u64, |acc, sig| acc + sig.amount.to_u64());
        let request = wire_clowder::MintOnchainRequest {
            quote_id: qid,
            keyset_id: kid,
            amount: output_amount,
            reclaim: None,
        };
        let response = wire_clowder::MintOnchainResponse { signatures };
        let response = self.nats.mint_onchain(request, response).await?;
        Ok(response.signatures)
    }

    async fn sign_onchain_mint_response(
        &self,
        msg: &wire_mint::OnchainMintQuoteResponseBodyV1,
    ) -> Result<(String, secp256k1::schnorr::Signature)> {
        let request = wire_clowder::MintQuoteOnchainRequest {
            quote_id: msg.quote,
            address: msg.address.clone(),
            payment_amount: msg.payment_amount,
            expiry: msg.expiry,
            blinded_messages: msg.blinded_messages.clone(),
            wallet_key: msg.wallet_key,
        };
        let response = self.nats.mint_quote_onchain(request).await?;
        let (content, _) = signature::serialize_borsh_msg_b64(msg)?;
        Ok((content, response.commitment))
    }

    async fn sign_onchain_melt_response(
        &self,
        msg: &wire_melt::MeltQuoteOnchainResponseBody,
    ) -> Result<(String, secp256k1::schnorr::Signature)> {
        let request = wire_clowder::MeltQuoteOnchainRequest {
            quote_id: msg.quote,
            inputs: msg.inputs.clone(),
            address: msg.address.clone(),
            admin_fees: msg.melt_fee.to_sat(),
            credit_fee: msg.credit_fee.to_sat(),
            network_fees: msg.network_fee,
            expiry: msg.expiry,
            wallet_key: msg.wallet_key,
        };
        let response = self.nats.melt_quote_onchain(request).await?;
        let (content, _) = signature::serialize_borsh_msg_b64(msg)?;
        Ok((content, response.commitment))
    }

    async fn verify_onchain_address(
        &self,
        address: bitcoin::Address<bitcoin::address::NetworkUnchecked>,
    ) -> Result<bitcoin::Address> {
        let info = self.rest.get_info().await?;
        let address = address.require_network(info.network)?;
        Ok(address)
    }

    async fn melt_onchain(&self, req: MeltOnchainOrder) -> Result<bitcoin::Txid> {
        let request = wire_clowder::MeltOnchainRequest {
            quote: req.qid,
            address: req.address.into_unchecked(),
            amount: req.target,
            inputs: req.inputs,
            commitment: req.commitment,
            fees: req.fees,
            network_fee: Some(req.network_fee),
            credit_stored: vec![],
            exchange_proofs: vec![],
        };
        let response = self.nats.melt_onchain(request).await?;
        Ok(response.txid)
    }

    async fn fetch_mint_signatures(
        &self,
        qid: Uuid,
        mint_id: secp256k1::PublicKey,
    ) -> Result<Vec<cashu::BlindSignature>> {
        let response = self
            .rest
            .fetch_mint_onchain_signatures(&mint_id, &qid)
            .await?
            .ok_or(Error::ResourceNotFound(RNFError::Generic(format!(
                "on chain mint {qid} in {mint_id} not found"
            ))))?;
        Ok(response)
    }

    async fn estimate_onchain_tx(
        &self,
        amount: bitcoin::Amount,
        address: Option<bitcoin::Address<bitcoin::address::NetworkUnchecked>>,
    ) -> Result<wire_clowder::OnchainTxEstimateResponse> {
        let response = self.rest.onchain_tx_estimate(amount, address).await?;
        Ok(response)
    }

    async fn get_onchain_reserve(&self) -> Result<bitcoin::Amount> {
        let collaterals = self.rest.get_mint_collateral().await?;
        Ok(collaterals.onchain)
    }

    async fn authenticate_attestation(
        &self,
        alpha_id: &PublicKey,
        inputs: &AttestedFingerprints,
    ) -> Result<()> {
        bcr_wdc_utils::attestation::authenticate_with_betas(&self.rest, alpha_id, inputs).await?;
        Ok(())
    }
}

#[cfg(feature = "test-utils")]
pub struct DummyClowderClient;

#[cfg(feature = "test-utils")]
#[async_trait]
impl ClowderClient for DummyClowderClient {
    async fn request_to_pay_bill(
        &self,
        _req: wire_clowder::RequestToPayEbillRequest,
        _resp: wire_clowder::RequestToPayEbillResponse,
    ) -> Result<()> {
        Ok(())
    }

    async fn request_onchain_mint_address(
        &self,
        _qid: Uuid,
        _kid: cashu::Id,
    ) -> Result<bitcoin::Address> {
        Err(Error::Internal(String::from("dummy clowder client")))
    }

    async fn verify_onchain_mint_payment(
        &self,
        _qid: Uuid,
        _kid: cashu::Id,
        _payment_amount: bitcoin::Amount,
        _expiry: TStamp,
    ) -> Result<bitcoin::Amount> {
        Ok(bitcoin::Amount::ZERO)
    }

    async fn mint_onchain(
        &self,
        _qid: Uuid,
        _kid: cashu::Id,
        signatures: Vec<cashu::BlindSignature>,
    ) -> Result<Vec<cashu::BlindSignature>> {
        Ok(signatures)
    }

    async fn sign_onchain_mint_response(
        &self,
        _msg: &wire_mint::OnchainMintQuoteResponseBodyV1,
    ) -> Result<(String, secp256k1::schnorr::Signature)> {
        Err(Error::Internal(String::from("dummy clowder client")))
    }

    async fn sign_onchain_melt_response(
        &self,
        _msg: &wire_melt::MeltQuoteOnchainResponseBody,
    ) -> Result<(String, secp256k1::schnorr::Signature)> {
        Err(Error::Internal(String::from("dummy clowder client")))
    }

    async fn verify_onchain_address(
        &self,
        address: bitcoin::Address<bitcoin::address::NetworkUnchecked>,
    ) -> Result<bitcoin::Address> {
        Ok(address.assume_checked())
    }

    async fn melt_onchain(&self, _req: MeltOnchainOrder) -> Result<bitcoin::Txid> {
        Err(Error::Internal(String::from("dummy clowder client")))
    }

    async fn fetch_mint_signatures(
        &self,
        qid: Uuid,
        _mint_id: secp256k1::PublicKey,
    ) -> Result<Vec<cashu::BlindSignature>> {
        Err(Error::ResourceNotFound(RNFError::Generic(qid.to_string())))
    }

    async fn estimate_onchain_tx(
        &self,
        _amount: bitcoin::Amount,
        _address: Option<bitcoin::Address<bitcoin::address::NetworkUnchecked>>,
    ) -> Result<wire_clowder::OnchainTxEstimateResponse> {
        Err(Error::Internal(String::from("dummy clowder client")))
    }

    async fn get_onchain_reserve(&self) -> Result<bitcoin::Amount> {
        Ok(bitcoin::Amount::ZERO)
    }

    async fn authenticate_attestation(
        &self,
        _alpha_id: &PublicKey,
        _inputs: &AttestedFingerprints,
    ) -> Result<()> {
        use bcr_common::client::admin::core::BRError;
        Err(Error::InvalidInput(BRError::Generic(String::from(
            "dummy clowder client",
        ))))
    }
}

pub struct VaultSrvc {
    pub vault: Arc<vault::Service>,
}

#[async_trait]
impl VaultService for VaultSrvc {
    async fn store_proofs(&self, proofs: Vec<cashu::Proof>) -> Result<()> {
        self.vault.store_proofs(proofs).await?;
        Ok(())
    }
}
