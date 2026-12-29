// ----- standard library imports
use std::{collections::HashMap, sync::Arc};
// ----- extra library imports
use async_trait::async_trait;
use bcr_common::{
    cashu,
    client::clowder::ClowderNatsClient,
    client::{
        admin::clowder::Client as ClowderRestClient,
        core::{web_ep, Client as CoreClient, Error as CoreError},
    },
    core::{maturity::active_keyset, signature},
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
    error::{Error, Result},
    onchain::{ClowderClient, MeltOnchainOrder, VaultService, WildcatClient},
    vault, TStamp,
};

// ----- end imports

#[derive(Clone, Debug)]
pub struct WildcatCl {
    pub core_cl: Arc<CoreClient>,
    pub core_url: reqwest::Url,
}

impl WildcatCl {
    /// Signatures core already made for `blinds`, `None` where it has yet to sign.
    async fn held_signatures(
        &self,
        blinds: &[cashu::BlindedMessage],
    ) -> Result<Vec<Option<cashu::BlindSignature>>> {
        let url = self
            .core_url
            .join(web_ep::RESTORE_V1)
            .expect("restore relative path");
        let request = cashu::RestoreRequest {
            outputs: blinds.to_vec(),
        };
        let response: cashu::RestoreResponse = reqwest::Client::new()
            .post(url)
            .json(&request)
            .send()
            .await
            .and_then(|response| response.error_for_status())
            .map_err(CoreError::from)?
            .json()
            .await
            .map_err(CoreError::from)?;
        let held: HashMap<_, _> = response
            .outputs
            .iter()
            .map(|blind| blind.blinded_secret)
            .zip(response.signatures)
            .collect();
        Ok(blinds
            .iter()
            .map(|blind| {
                held.get(&blind.blinded_secret)
                    .filter(|s| s.amount == blind.amount && s.keyset_id == blind.keyset_id)
                    .cloned()
            })
            .collect())
    }
}

#[async_trait]
impl WildcatClient for WildcatCl {
    async fn sign(
        &self,
        c_blinds: Vec<cashu::BlindedMessage>,
    ) -> Result<Vec<cashu::BlindSignature>> {
        let held = self.held_signatures(&c_blinds).await?;
        let missing = c_blinds
            .into_iter()
            .zip(&held)
            .filter(|(_, signature)| signature.is_none())
            .map(|(blind, _)| ecash::BlindedMessage::try_from(blind))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut signed = self.core_cl.sign(&missing).await?.into_iter();
        Ok(held
            .into_iter()
            .filter_map(|signature| signature.or_else(|| signed.next().map(From::from)))
            .collect())
    }

    async fn is_signed(&self, blinds: &[cashu::BlindedMessage]) -> Result<bool> {
        let held = self.held_signatures(blinds).await?;
        Ok(held.iter().any(Option::is_some))
    }

    async fn burn(&self, c_inputs: Vec<cashu::Proof>) -> Result<()> {
        let inputs = c_inputs
            .into_iter()
            .map(ecash::Proof::try_from)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        self.core_cl.burn(inputs).await?;
        Ok(())
    }

    async fn recover(&self, c_proofs: Vec<cashu::Proof>) -> Result<()> {
        let proofs = c_proofs
            .into_iter()
            .map(ecash::Proof::try_from)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        self.core_cl.recover(proofs).await?;
        Ok(())
    }

    async fn reserve_inputs(
        &self,
        c_inputs: Vec<cashu::PublicKey>,
        deadline: TStamp,
    ) -> Result<()> {
        let inputs = c_inputs
            .iter()
            .map(|y| {
                PublicKey::from_slice(&y.to_bytes()).expect("cashu::PublicKey <-> secp::PublicKey")
            })
            .collect();
        self.core_cl.reserve(inputs, deadline).await?;
        Ok(())
    }

    async fn keyset_info(&self, kid: cashu::Id) -> Result<ecash::KeySetInfo> {
        let info = self.core_cl.keyset_info(kid).await?;
        Ok(info)
    }

    async fn keyset(&self, kid: cashu::Id) -> Result<ecash::KeySet> {
        let keyset = self.core_cl.keys(kid).await?;
        Ok(keyset)
    }

    async fn get_active_keyset(&self) -> Result<cashu::Id> {
        let filter = wire_keys::KeysetInfoFilters {
            unit: Some(ecash::DEFAULT_CURRENCY_UNIT),
            ..Default::default()
        };
        let infos = self.core_cl.list_keyset_info(filter).await?;
        let now = TStamp::now_utc().unix_timestamp() as u64;
        active_keyset(&infos, true, now)
            .map(|info| info.id.into())
            .ok_or(Error::Internal(String::from(
                "no active debit keyset found",
            )))
    }

    async fn verify_fingerprints(&self, fps: &[wire_keys::ProofFingerprint]) -> Result<()> {
        for fp in fps {
            self.core_cl.verify_fingerprint(fp).await?;
        }
        Ok(())
    }

    async fn verify_proofs(&self, c_proofs: &[cashu::Proof]) -> Result<()> {
        for c_proof in c_proofs {
            let c_proof = ecash::Proof::try_from(c_proof.clone())?;
            self.core_cl.verify_proof(&c_proof).await?;
        }
        Ok(())
    }

    async fn check_spendable(
        &self,
        proofs: Vec<cashu::PublicKey>,
    ) -> Result<Vec<cashu::ProofState>> {
        let states = self.core_cl.check_state(proofs).await?;
        Ok(states)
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
    ) -> Result<Option<bitcoin::Amount>> {
        let expiry = expiry.unix_timestamp().max(0) as u64;
        let response = self
            .rest
            .verify_mint_payment(qid, kid, self.min_confirmations, payment_amount, expiry)
            .await?;
        Ok(response.settled.then_some(response.amount))
    }

    async fn verify_onchain_mint_reclaim(
        &self,
        qid: Uuid,
        kid: cashu::Id,
    ) -> Result<bitcoin::Amount> {
        let response = self
            .rest
            .verify_mint_reclaim(qid, kid, self.min_confirmations)
            .await?;
        Ok(response.uncredited)
    }

    async fn mint_deposits(
        &self,
        qid: Uuid,
        kid: cashu::Id,
        payment_amount: bitcoin::Amount,
        expiry: TStamp,
    ) -> Result<Vec<wire_mint::OnchainMintDeposit>> {
        let expiry = expiry.unix_timestamp().max(0) as u64;
        let response = self
            .rest
            .mint_deposits(qid, kid, self.min_confirmations, payment_amount, expiry)
            .await?;
        Ok(response.deposits)
    }

    fn min_confirmations(&self) -> u32 {
        self.min_confirmations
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

    async fn reclaim_onchain(
        &self,
        qid: Uuid,
        kid: cashu::Id,
        reclaim: wire_clowder::MintOnchainReclaim,
        signatures: Vec<cashu::BlindSignature>,
    ) -> Result<Vec<cashu::BlindSignature>> {
        let output_amount = signatures
            .iter()
            .fold(0u64, |acc, sig| acc + sig.amount.to_u64());
        let request = wire_clowder::MintOnchainRequest {
            quote_id: qid,
            keyset_id: kid,
            amount: output_amount,
            reclaim: Some(Box::new(reclaim)),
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
            credit_stored: req.credit_stored,
            exchange_proofs: req.exchange_proofs,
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
            .ok_or(Error::ResourceNotFound(format!(
                "on chain mint {qid} in {mint_id} not found"
            )))?;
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

pub struct VaultSrvc {
    pub vault: Arc<vault::Service>,
    pub reserve: vault::Reserve,
}

#[async_trait]
impl VaultService for VaultSrvc {
    async fn store_proofs(&self, proofs: Vec<cashu::Proof>) -> Result<()> {
        self.vault.store_proofs(proofs).await?;
        Ok(())
    }

    async fn store_reserve(&self, proofs: Vec<cashu::Proof>) -> Result<()> {
        self.reserve.0.store_proofs(proofs).await?;
        Ok(())
    }

    async fn remove_reserve(&self, proofs: &[cashu::Proof]) -> Result<()> {
        self.reserve.0.remove_proofs(proofs).await?;
        Ok(())
    }

    async fn reserve_debit(
        &self,
        amount: cashu::Amount,
        now: TStamp,
        deadline: TStamp,
    ) -> Result<Vec<cashu::Proof>> {
        let proofs = self.reserve.0.reserve_debit(amount, now, deadline).await?;
        Ok(proofs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::State, routing::post, Json, Router};
    use bcr_common::{client::core::admin_ep, core_tests};
    use bcr_wdc_utils::signatures::test_utils as signatures_test;
    use std::sync::Mutex;

    #[tokio::test]
    async fn sign_returns_the_signatures_core_already_holds_and_signs_only_the_rest() {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let amounts = [8u64, 16].map(cashu::Amount::from);
        let blinds: Vec<_> = signatures_test::generate_blinds(keyset.id.into(), &amounts)
            .into_iter()
            .map(|(blind, _, _)| cashu::BlindedMessage::from(blind))
            .collect();
        let signatures: Vec<cashu::BlindSignature> = blinds
            .iter()
            .map(|blind| signature::sign_ecash(&keyset, blind).unwrap())
            .collect();
        let held = cashu::RestoreResponse {
            outputs: vec![blinds[1].clone()],
            signatures: vec![signatures[1].clone()],
        };
        let requested = Arc::new(Mutex::new(Vec::<cashu::BlindedMessage>::new()));
        let signed = signatures[0].clone();
        let core = Router::new()
            .route(
                web_ep::RESTORE_V1,
                post(|| async move { Json(held.clone()) }),
            )
            .route(
                admin_ep::SIGN,
                post(
                    |State(requested): State<Arc<Mutex<Vec<_>>>>,
                     Json(blinds): Json<Vec<cashu::BlindedMessage>>| async move {
                        *requested.lock().unwrap() = blinds;
                        Json(vec![signed.clone()])
                    },
                ),
            )
            .with_state(requested.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let core_url: reqwest::Url = format!("http://{}", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        tokio::spawn(async move { axum::serve(listener, core).await.unwrap() });
        let client = WildcatCl {
            core_cl: Arc::new(CoreClient::new(core_url.clone())),
            core_url,
        };

        let returned = client.sign(blinds.clone()).await.unwrap();

        assert_eq!(returned, signatures);
        assert_eq!(*requested.lock().unwrap(), blinds[..1]);
    }
}
