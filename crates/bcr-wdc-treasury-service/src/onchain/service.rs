// ----- standard library imports
use std::{
    collections::HashSet,
    str::FromStr,
    sync::{Arc, Mutex},
};
// ----- extra library imports
use bcr_common::{
    cashu::{self, ProofsMethods},
    client::admin::treasury::SUError,
    core::mint::{issued, quote_id},
    ecash,
    wire::{
        attestation as wire_attestation, clowder as wire_clowder, keys as wire_keys,
        melt as wire_melt, mint as wire_mint,
    },
};
use bitcoin::secp256k1::PublicKey;
use uuid::Uuid;
// ----- local imports
use crate::{
    error::{Error, Result},
    onchain::{
        self, ClowderClient, DeniedMeltOperation, MintOperation, MintReclaim, MintStatus,
        Repository, WildcatClient,
    },
    TStamp,
};

// ----- end imports

const MELT_RESERVE_ATTEMPTS: usize = 5;

pub struct Service {
    pub wdc: Arc<dyn WildcatClient>,
    pub repo: Arc<dyn Repository>,
    pub clowder_cl: Arc<dyn ClowderClient>,
    pub melt_quote_expiry: time::Duration,
    pub mint_quote_expiry: time::Duration,
    pub min_mint_threshold: bitcoin::Amount,
    pub mint_reclaim_fee: bitcoin::Amount,
    pub melt_fee_ppk: u64,
    pub min_feerate_sat_per_vb: f64,
    pub alpha_id: PublicKey,
    pub melts_in_flight: Mutex<HashSet<Uuid>>,
}

struct MeltClaim<'a> {
    in_flight: &'a Mutex<HashSet<Uuid>>,
    qid: Uuid,
}

impl<'a> MeltClaim<'a> {
    fn acquire(in_flight: &'a Mutex<HashSet<Uuid>>, qid: Uuid) -> Result<Self> {
        let mut held = in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if !held.insert(qid) {
            return Err(Error::ServiceUnavailable(SUError::Unknown));
        }
        Ok(Self { in_flight, qid })
    }
}

impl Drop for MeltClaim<'_> {
    fn drop(&mut self) {
        let mut held = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        held.remove(&self.qid);
    }
}

impl Service {
    pub async fn create_onchain_mint_quote(
        &self,
        request: wire_mint::OnchainMintQuoteRequest,
        now: TStamp,
    ) -> Result<wire_mint::OnchainMintQuoteResponse> {
        let blinds: Vec<_> = request
            .blinded_messages
            .iter()
            .cloned()
            .map(ecash::BlindedMessage::try_from)
            .collect::<std::result::Result<_, _>>()
            .map_err(|e| Error::InvalidInput(e.to_string()))?;
        bcr_wdc_utils::signatures::basic_blinds_checks(&blinds)
            .map_err(|e| Error::InvalidInput(e.to_string()))?;
        let qid = quote_id(&request.wallet_key);
        let blinds_camount = request
            .blinded_messages
            .iter()
            .fold(cashu::Amount::ZERO, |total, b| total + b.amount);
        let blinds_amount = bitcoin::Amount::from_sat(blinds_camount.into());
        let target = request.amount.unwrap_or(blinds_amount);
        if target < self.min_mint_threshold {
            return Err(Error::InvalidInput(String::from("mint amount too low")));
        }
        if target > blinds_amount {
            return Err(Error::InvalidInput(String::from(
                "mint amount exceeds the blinded messages",
            )));
        }
        let covered = issued(
            &request.blinded_messages,
            |b| b.amount.to_u64(),
            target.to_sat(),
        )
        .into_iter()
        .fold(0, |total, b| total + b.amount.to_u64());
        if covered != target.to_sat() {
            return Err(Error::InvalidInput(String::from(
                "blinded messages do not add up to the mint amount",
            )));
        }
        let kid = self.wdc.get_active_keyset().await?;
        let same_kid = request.blinded_messages.iter().all(|b| b.keyset_id == kid);
        if !same_kid {
            return Err(Error::InvalidInput(String::from("invalid keyset id")));
        }
        self.check_denominations(kid, &request.blinded_messages)
            .await?;
        let address = self
            .clowder_cl
            .request_onchain_mint_address(qid, kid)
            .await?;
        let expiry = now + self.mint_quote_expiry;
        let body = wire_mint::OnchainMintQuoteResponseBodyV1 {
            quote: qid,
            address: address.to_string(),
            payment_amount: target,
            blinded_messages: request.blinded_messages.clone(),
            expiry: expiry.unix_timestamp().max(0) as u64,
            wallet_key: request.wallet_key,
        };
        // acquire clowder's commitment before persisting the quote locally
        let (content, commitment) = self.clowder_cl.sign_onchain_mint_response(&body).await?;
        let mintop = MintOperation {
            qid,
            kid,
            target,
            recipient: address.as_unchecked().clone(),
            expiry,
            wallet_key: Some(request.wallet_key),
            reclaim: None,
            status: MintStatus::Pending {
                blinds: request.blinded_messages,
            },
        };
        self.repo.store_mintop(mintop).await?;
        let response = wire_mint::OnchainMintQuoteResponse {
            commitment,
            content,
        };
        Ok(response)
    }

    pub async fn create_onchain_melt_quote(
        &self,
        request: wire_melt::MeltQuoteOnchainRequest,
        now: TStamp,
    ) -> Result<wire_melt::MeltQuoteOnchainResponse> {
        let wire_melt::MeltQuoteOnchainRequest {
            inputs,
            wallet_key,
            address,
            amount,
            network_fee,
        } = request;
        // valid fingerprints
        if inputs.inputs.is_empty() {
            return Err(Error::InvalidInput(String::from("missing inputs")));
        }
        // authenticate the Beta issuance attestation bound to this commitment
        self.clowder_cl
            .authenticate_attestation(&self.alpha_id, &inputs)
            .await?;
        let core_fps: Vec<_> = inputs
            .inputs
            .iter()
            .cloned()
            .map(bcr_common::core::signature::ProofFingerprint::from)
            .collect();
        bcr_wdc_utils::signatures::basic_fingerprints_checks(&core_fps)?;
        self.wdc.verify_fingerprints(&inputs.inputs).await?;
        check_sat_inputs(self.wdc.as_ref(), &inputs.inputs).await?;
        // Unspent fingerprints
        let mut input_ys = inputs
            .inputs
            .iter()
            .map(|fp| cashu::PublicKey::from(fp.y))
            .collect::<Vec<_>>();
        let states = self.wdc.check_spendable(input_ys.clone()).await?;
        let all_unspent = states
            .iter()
            .all(|s| matches!(s.state, cashu::State::Unspent));
        if !all_unspent {
            return Err(Error::InvalidInput(String::from("proofs already spent")));
        }
        let input_total =
            bitcoin::Amount::from_sat(inputs.inputs.iter().map(|fp| fp.amount).sum::<u64>());
        // valid address
        let checked_address = self
            .clowder_cl
            .verify_onchain_address(address.clone())
            .await?;
        let admin_fees = self.melt_fee(amount)?;
        let outflow = amount
            .checked_add(network_fee)
            .ok_or_else(|| Error::InvalidInput(String::from("amount overflow")))?;
        let expected = outflow
            .checked_add(admin_fees)
            .ok_or_else(|| Error::InvalidInput(String::from("amount overflow")))?;
        if input_total != expected {
            return Err(Error::InvalidInput(format!(
                "inputs {} != amount {} + network_fee {} + melt_fee {} sats",
                input_total.to_sat(),
                amount.to_sat(),
                network_fee.to_sat(),
                admin_fees.to_sat(),
            )));
        }
        // amount > dust (after fees)
        let dust = checked_address.script_pubkey().minimal_non_dust();
        if amount < dust {
            return Err(Error::InvalidInput(format!(
                "amount {} below dust limit {} sats",
                amount.to_sat(),
                dust.to_sat(),
            )));
        }
        let estimate = self
            .clowder_cl
            .estimate_onchain_tx(amount, Some(address.clone()))
            .await?;
        let min_fee = min_network_fee(estimate.tx_vsize, self.min_feerate_sat_per_vb);
        if network_fee < min_fee {
            return Err(Error::InvalidInput(format!(
                "network_fee {} below relay minimum {} sats",
                network_fee.to_sat(),
                min_fee.to_sat(),
            )));
        }
        // all ok, proceed
        let target = amount;
        let expiry = now + self.melt_quote_expiry;
        let qid = Uuid::new_v4();
        let body = wire_melt::MeltQuoteOnchainResponseBody {
            quote: qid,
            inputs: inputs.clone(),
            address: address.clone(),
            amount: target,
            network_fee,
            melt_fee: admin_fees,
            expiry: expiry.unix_timestamp().max(0) as u64,
            wallet_key,
        };
        input_ys.sort();
        let op = onchain::MeltOperation {
            qid,
            available: input_total.to_sat(),
            address: checked_address.to_string(),
            target,
            fees: admin_fees.to_sat(),
            expiry,
            wallet_key: cashu::PublicKey::from(wallet_key),
            input_ys,
            fp_digest: inputs.attestation.fp_digest,
            commitment: None,
            status: onchain::MeltStatus::Pending,
        };
        // insufficient funds in clowder
        let reserve = self.clowder_cl.get_onchain_reserve().await?;
        let committed = self.reserve_meltop(&op, now, reserve).await?;
        if committed > reserve {
            return Err(self.deny_meltop(&op, now).await);
        }
        let result = self.commit_meltop(&op, committed, &body, now).await;
        if result.is_err() {
            if let Err(err) = self
                .repo
                .update_meltop_status(qid, onchain::MeltStatus::Canceled)
                .await
            {
                tracing::error!("DB Failure, failed to cancel MeltOp with id {qid}: {err}");
            }
        }
        result
    }

    async fn reserve_meltop(
        &self,
        op: &onchain::MeltOperation,
        now: TStamp,
        reserve: bitcoin::Amount,
    ) -> Result<bitcoin::Amount> {
        for _ in 1..MELT_RESERVE_ATTEMPTS {
            match self.repo.reserve_meltop(op.clone(), now, reserve).await {
                Err(Error::TxConflict) => continue,
                result => return result,
            }
        }
        self.repo.reserve_meltop(op.clone(), now, reserve).await
    }

    async fn commit_meltop(
        &self,
        op: &onchain::MeltOperation,
        committed: bitcoin::Amount,
        body: &wire_melt::MeltQuoteOnchainResponseBody,
        now: TStamp,
    ) -> Result<wire_melt::MeltQuoteOnchainResponse> {
        if committed > self.clowder_cl.get_onchain_reserve().await? {
            return Err(self.deny_meltop(op, now).await);
        }
        self.wdc
            .reserve_inputs(op.input_ys.clone(), op.expiry)
            .await?;
        let (content, commitment) = self.clowder_cl.sign_onchain_melt_response(body).await?;
        self.repo.set_meltop_commitment(op.qid, commitment).await?;
        Ok(wire_melt::MeltQuoteOnchainResponse {
            content,
            commitment,
        })
    }

    async fn deny_meltop(&self, op: &onchain::MeltOperation, now: TStamp) -> Error {
        let denied = DeniedMeltOperation {
            qid: Uuid::new_v4(),
            inputs: bitcoin::Amount::from_sat(op.available),
            created: now,
        };
        if let Err(e) = self.repo.store_denied_meltop(denied).await {
            return e;
        }
        Error::ServiceUnavailable(SUError::MeltOpSuspended(String::from(
            "insufficient on-chain reserve, try again later",
        )))
    }

    fn melt_fee(&self, amount: bitcoin::Amount) -> Result<bitcoin::Amount> {
        amount
            .to_sat()
            .checked_mul(self.melt_fee_ppk)
            .map(|fees_sat| bitcoin::Amount::from_sat(fees_sat.div_ceil(1000)))
            .ok_or_else(|| Error::InvalidInput(String::from("amount overflow")))
    }

    pub async fn estimate_onchain_melt(
        &self,
        request: wire_melt::MeltOnchainEstimateRequest,
    ) -> Result<wire_melt::MeltOnchainEstimateResponse> {
        let wire_melt::MeltOnchainEstimateRequest { amount, address } = request;
        if let Some(address) = address.clone() {
            self.clowder_cl.verify_onchain_address(address).await?;
        }
        let estimate = self.clowder_cl.estimate_onchain_tx(amount, address).await?;
        Ok(wire_melt::MeltOnchainEstimateResponse {
            tx_vsize: estimate.tx_vsize,
            feerates: estimate.feerates,
            melt_fee: self.melt_fee(amount)?,
            melt_fee_ppk: self.melt_fee_ppk,
        })
    }

    pub async fn list_denied_meltops(&self) -> Result<Vec<DeniedMeltOperation>> {
        self.repo.list_denied_meltops().await
    }

    pub async fn delete_denied_meltop(&self, qid: Uuid) -> Result<()> {
        self.repo.delete_denied_meltop(qid).await
    }

    pub async fn melt_onchain(
        &self,
        request: wire_melt::MeltOnchainRequest,
        now: TStamp,
        vault: &dyn onchain::VaultService,
    ) -> Result<wire_melt::MeltOnchainResponse> {
        let wire_melt::MeltOnchainRequest { inputs, .. } = request;
        bcr_wdc_utils::signatures::basic_proofs_checks(&inputs)?;
        let c_inputs: Vec<cashu::Proof> = inputs.into_iter().map(From::from).collect();
        let qid = request.quote;
        let _claim = MeltClaim::acquire(&self.melts_in_flight, qid)?;
        let loaded = self.repo.load_meltop(qid).await;
        let input_fps = wire_attestation::project_to_fingerprints(&c_inputs)
            .map_err(|e| Error::InvalidInput(e.to_string()))?;
        let input_digest = wire_attestation::fp_digest(&input_fps);
        let committed = loaded.as_ref().is_ok_and(|op| op.fp_digest == input_digest);
        if let Ok(op) = &loaded {
            if let onchain::MeltStatus::Paid { tx } = op.status {
                if !committed {
                    return Err(Error::InvalidInput(String::from(
                        "melt proofs != committed fingerprints",
                    )));
                }
                return Ok(wire_melt::MeltOnchainResponse { txid: tx });
            }
        }
        // verify proofs
        self.wdc.verify_proofs(&c_inputs).await?;
        // verify not spent
        let p_ys = c_inputs.ys()?;
        let states = self.wdc.check_spendable(p_ys.clone()).await?;
        let any_spent = states
            .iter()
            .any(|s| matches!(s.state, cashu::State::Spent));
        if any_spent && committed {
            return Err(Error::ServiceUnavailable(SUError::MeltOpSuspended(
                format!("melt {qid} spent its inputs but has no recorded txid yet"),
            )));
        }
        if any_spent {
            return Err(Error::InvalidInput(String::from("proofs already spent")));
        }
        let op = loaded?;
        if now > op.expiry {
            return Err(Error::InvalidInput(String::from("Melt quote has expired")));
        }
        let commitment = op
            .commitment
            .ok_or_else(|| Error::InvalidInput(String::from("Melt quote not committed")))?;
        if !committed {
            return Err(Error::InvalidInput(String::from(
                "melt proofs != committed fingerprints",
            )));
        }
        // attestation was authenticated at quote time; op.fp_digest binds these proofs to it
        let unchecked = bitcoin::Address::from_str(&op.address)?;
        let recipient = self.clowder_cl.verify_onchain_address(unchecked).await?;
        let fees_pre = generate_fee_premints(&self.wdc, &c_inputs, op.fees).await?;
        let fees_signatures = self.wdc.sign(fees_pre.blinded_messages()).await?;
        let keyset = self.wdc.keyset(fees_pre.keyset_id).await?;
        let fees = extract_proofs(fees_pre, fees_signatures.clone(), &keyset)?;
        let network_fee = op
            .network_fee()
            .ok_or_else(|| Error::Internal(format!("meltop {qid} has inconsistent amounts")))?;
        let order = onchain::MeltOnchainOrder {
            qid,
            target: op.target,
            network_fee,
            address: recipient,
            inputs: c_inputs.clone(),
            fees: fees_signatures,
            commitment,
        };
        let txid = self.clowder_cl.melt_onchain(order).await?;
        if let Err(e) = self.wdc.burn(c_inputs).await {
            tracing::warn!("failed to mirror burn after settling melt {qid}: {e}");
        }
        if let Err(e) = vault.store_proofs(fees).await {
            tracing::warn!("failed to store fee proofs after settling melt {qid}: {e}");
        }
        let new = onchain::MeltStatus::Paid { tx: txid };
        if let Err(e) = self.repo.update_meltop_status(qid, new).await {
            tracing::error!("lost MeltStatus update for {qid} with txid {txid:?}: {e}");
        }
        let response = wire_melt::MeltOnchainResponse { txid };
        Ok(response)
    }

    pub async fn mint_onchain(
        &self,
        qid: Uuid,
        mint_id: secp256k1::PublicKey,
    ) -> Result<Vec<cashu::BlindSignature>> {
        let signatures = self.clowder_cl.fetch_mint_signatures(qid, mint_id).await?;
        Ok(signatures)
    }

    pub async fn onchain_mint_quote_status(
        &self,
        qid: Uuid,
    ) -> Result<wire_mint::OnchainMintQuoteStatusResponse> {
        let op = self.repo.load_mintop(qid).await?;
        let deposits = self
            .clowder_cl
            .mint_deposits(op.qid, op.kid, op.target, op.expiry)
            .await?;
        let state = match op.status {
            MintStatus::Pending { .. } => wire_mint::OnchainMintQuoteState::Open,
            MintStatus::Paid { .. } => wire_mint::OnchainMintQuoteState::Minted,
            MintStatus::Expired => wire_mint::OnchainMintQuoteState::Expired,
        };
        let uncredited = match state {
            wire_mint::OnchainMintQuoteState::Open => bitcoin::Amount::ZERO,
            _ => {
                self.clowder_cl
                    .verify_onchain_mint_reclaim(op.qid, op.kid)
                    .await?
            }
        };
        Ok(wire_mint::OnchainMintQuoteStatusResponse {
            state,
            payment_amount: op.target,
            expiry: op.expiry.unix_timestamp().max(0) as u64,
            deposits,
            uncredited,
        })
    }

    pub fn onchain_mint_config(&self) -> wire_mint::OnchainMintConfigResponse {
        wire_mint::OnchainMintConfigResponse {
            min_mint_threshold: self.min_mint_threshold,
            mint_quote_expiry_seconds: self.mint_quote_expiry.whole_seconds().max(0) as u64,
            min_confirmations: self.clowder_cl.min_confirmations(),
            reclaim_fee: self.mint_reclaim_fee,
        }
    }

    pub async fn reclaim_onchain_mint(
        &self,
        request: wire_mint::OnchainMintReclaimRequest,
    ) -> Result<Vec<cashu::BlindSignature>> {
        let blinds: Vec<_> = request
            .outputs
            .iter()
            .cloned()
            .map(ecash::BlindedMessage::try_from)
            .collect::<std::result::Result<_, _>>()
            .map_err(|e| Error::InvalidInput(e.to_string()))?;
        bcr_wdc_utils::signatures::basic_blinds_checks(&blinds)
            .map_err(|e| Error::InvalidInput(e.to_string()))?;
        let _claim = MeltClaim::acquire(&self.melts_in_flight, request.quote)?;
        let op = self.repo.load_mintop(request.quote).await?;
        let Some(wallet_key) = op
            .wallet_key
            .filter(|key| quote_id(key) == op.qid && request.verify_signature(key))
        else {
            return Err(Error::InvalidInput(String::from("invalid signature")));
        };
        if matches!(op.status, MintStatus::Pending { .. }) {
            return Err(Error::InvalidInput(String::from(
                "mint quote is not settled",
            )));
        }
        if let Some(unfinished) = op.reclaim {
            let answered = unfinished.outputs == request.outputs;
            let signatures = self.finish_reclaim(op.qid, wallet_key, unfinished).await?;
            if answered {
                return Ok(signatures);
            }
        }
        let kid = self.wdc.get_active_keyset().await?;
        let same_kid = request.outputs.iter().all(|b| b.keyset_id == kid);
        if !same_kid {
            return Err(Error::InvalidInput(String::from("invalid keyset id")));
        }
        self.check_denominations(kid, &request.outputs).await?;
        if self.wdc.is_signed(&request.outputs).await? {
            return Err(Error::InvalidInput(String::from("outputs already signed")));
        }
        let uncredited = self
            .clowder_cl
            .verify_onchain_mint_reclaim(op.qid, op.kid)
            .await?;
        let amount = uncredited
            .checked_sub(self.mint_reclaim_fee)
            .unwrap_or_default();
        let issued = issued(&request.outputs, |b| b.amount.to_u64(), amount.to_sat())
            .into_iter()
            .fold(bitcoin::Amount::ZERO, |total, b| {
                total + bitcoin::Amount::from_sat(b.amount.to_u64())
            });
        if issued == bitcoin::Amount::ZERO {
            return Err(Error::InvalidInput(String::from("nothing to reclaim")));
        }
        let reclaim = MintReclaim {
            outputs: request.outputs,
            signature: request.signature,
            issued,
            credited: issued + self.mint_reclaim_fee,
        };
        // signatures can be restored as soon as they exist, whether or not clowder debits them
        self.repo
            .start_mint_reclaim(op.qid, reclaim.clone())
            .await?;
        self.finish_reclaim(op.qid, wallet_key, reclaim).await
    }

    pub async fn finish_mint_reclaims(&self) -> Result<()> {
        for qid in self.repo.list_unfinished_mint_reclaims().await? {
            let Ok(_claim) = MeltClaim::acquire(&self.melts_in_flight, qid) else {
                continue;
            };
            let op = self.repo.load_mintop(qid).await?;
            let (Some(wallet_key), Some(reclaim)) = (op.wallet_key, op.reclaim) else {
                continue;
            };
            if let Err(error) = self.finish_reclaim(qid, wallet_key, reclaim).await {
                tracing::error!("reclaim of mintop {qid} failed: {error}");
            }
        }
        Ok(())
    }

    async fn finish_reclaim(
        &self,
        qid: Uuid,
        wallet_key: PublicKey,
        reclaim: MintReclaim,
    ) -> Result<Vec<cashu::BlindSignature>> {
        let issued: Vec<_> = issued(
            &reclaim.outputs,
            |b| b.amount.to_u64(),
            reclaim.issued.to_sat(),
        )
        .into_iter()
        .cloned()
        .collect();
        let Some(kid) = issued.first().map(|b| b.keyset_id) else {
            return Err(Error::Internal(format!("empty reclaim of mintop {qid}")));
        };
        let signatures = self.wdc.sign(issued).await?;
        let reclaim = wire_clowder::MintOnchainReclaim {
            amount: reclaim.credited.to_sat(),
            wallet_key,
            outputs: reclaim.outputs,
            signature: reclaim.signature,
        };
        let signatures = self
            .clowder_cl
            .reclaim_onchain(qid, kid, reclaim, signatures)
            .await?;
        self.repo.finish_mint_reclaim(qid).await?;
        Ok(signatures)
    }

    async fn check_denominations(
        &self,
        kid: cashu::Id,
        blinds: &[cashu::BlindedMessage],
    ) -> Result<()> {
        let keyset = self.wdc.keyset(kid).await?;
        let unsupported = blinds
            .iter()
            .find(|b| !keyset.keys.contains_key(&b.amount.to_u64()));
        if let Some(blind) = unsupported {
            return Err(Error::InvalidInput(format!(
                "unsupported amount {}",
                blind.amount
            )));
        }
        Ok(())
    }
}

fn min_network_fee(tx_vsize: u64, feerate_sat_per_vb: f64) -> bitcoin::Amount {
    let fees_sat = (tx_vsize as f64 * feerate_sat_per_vb).ceil() as u64;
    bitcoin::Amount::from_sat(fees_sat)
}

/// a melt pays one satoshi for each unit burned, so only sat e-cash can be melted
async fn check_sat_inputs(
    wdc: &dyn WildcatClient,
    inputs: &[wire_keys::ProofFingerprint],
) -> Result<()> {
    let kids: HashSet<cashu::Id> = inputs.iter().map(|fp| fp.keyset_id.into()).collect();
    for kid in kids {
        let unit = wdc.keyset_info(kid).await?.unit;
        if unit != ecash::DEFAULT_CURRENCY_UNIT {
            let msg = format!("{unit} e-cash cannot be melted on-chain");
            return Err(Error::InvalidInput(msg));
        }
    }
    Ok(())
}

async fn generate_fee_premints(
    wdc: &Arc<dyn WildcatClient>,
    inputs: &[cashu::Proof],
    fees: u64,
) -> Result<cashu::PreMintSecrets> {
    assert!(!inputs.is_empty());
    let p1 = inputs.first().unwrap();
    let mut kid = p1.keyset_id;
    let mut expiry = wdc.keyset_info(kid).await?.final_expiry.unwrap_or_default();
    for p in inputs {
        if p.keyset_id == kid {
            continue;
        }
        let new_expiry = wdc
            .keyset_info(p.keyset_id)
            .await?
            .final_expiry
            .unwrap_or_default();
        if new_expiry > expiry {
            kid = p.keyset_id;
            expiry = new_expiry;
        }
    }
    let keyset = wdc.keyset(kid).await?;
    let pre = cashu::PreMintSecrets::random(
        kid,
        cashu::Amount::from(fees),
        &cashu::amount::SplitTarget::None,
        &bcr_wdc_utils::keys::to_fee_and_amounts(&keyset),
    )?;
    Ok(pre)
}

/// keeps the DLEQ proofs, the vault needs them to swap these proofs later on
fn extract_proofs(
    premint: cashu::PreMintSecrets,
    signatures: Vec<cashu::BlindSignature>,
    keyset: &ecash::KeySet,
) -> Result<Vec<cashu::Proof>> {
    let mut prfs = Vec::with_capacity(signatures.len());
    for (signature, secret) in signatures.into_iter().zip(premint.secrets) {
        let proof =
            bcr_common::core::signature::unblind_ecash_signature(keyset, secret, signature)?;
        prfs.push(proof);
    }
    Ok(prfs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onchain::{MockClowderClient, MockRepository, MockVaultService, MockWildcatClient};
    use bcr_common::{
        core, core_tests,
        ecash::{self, ProofsMethods},
        wire::clowder as wire_clowder,
    };
    use bcr_wdc_utils::signatures::test_utils as signatures_test;
    use bitcoin::hashes::Hash;
    use cashu::Amount;
    use mockall::predicate::*;
    use std::str::FromStr;

    fn dummy_estimate(tx_vsize: u64, sat_per_vb: f32) -> wire_clowder::OnchainTxEstimateResponse {
        wire_clowder::OnchainTxEstimateResponse {
            tx_vsize,
            feerates: vec![wire_melt::FeeRateEstimate {
                target_blocks: 6,
                sat_per_vb,
            }],
        }
    }

    fn dummy_attestation() -> bcr_common::wire::attestation::IssuanceAttestation {
        let kp = core::generate_random_keypair();
        let signature = bitcoin::secp256k1::schnorr::Signature::from_slice(&[0; 64]).unwrap();
        bcr_common::wire::attestation::IssuanceAttestation {
            beta_id: kp.public_key(),
            fp_digest: [0u8; 32],
            coords_mac: [0u8; 32],
            signature,
        }
    }

    #[tokio::test]
    async fn new_onchain_mintop() {
        let mut wdc = MockWildcatClient::new();
        let mut repo = MockRepository::new();
        let mut clowder = MockClowderClient::new();
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        wdc.expect_get_active_keyset()
            .times(1)
            .returning(move || Ok(info.id.into()));
        let served = keyset.clone();
        wdc.expect_keyset()
            .returning(move |_| Ok(bcr_wdc_utils::keys::to_keyset(&served, None)));
        clowder
            .expect_request_onchain_mint_address()
            .times(1)
            .returning(|_, _| {
                Ok(
                    bitcoin::Address::from_str("1BwBExCU5qfkt1G7rqX8zDkKhhGe2p9Fdb")
                        .unwrap()
                        .assume_checked(),
                )
            });
        repo.expect_store_mintop().times(1).returning(|_| Ok(()));
        clowder
            .expect_sign_onchain_mint_response()
            .times(1)
            .returning(|_| {
                let signature =
                    bitcoin::secp256k1::schnorr::Signature::from_slice(&[0; 64]).unwrap();
                Ok((String::new(), signature))
            });
        let service = Service {
            wdc: Arc::new(wdc),
            repo: Arc::new(repo),
            clowder_cl: Arc::new(clowder),
            melt_quote_expiry: time::Duration::seconds(3600),
            mint_quote_expiry: time::Duration::seconds(3600),
            min_mint_threshold: bitcoin::Amount::ZERO,
            mint_reclaim_fee: bitcoin::Amount::ZERO,
            melt_fee_ppk: 10,
            min_feerate_sat_per_vb: 1.0,
            alpha_id: core::generate_random_keypair().public_key(),
            melts_in_flight: Default::default(),
        };
        let blinds: Vec<_> =
            signatures_test::generate_blinds(keyset.id.into(), &[Amount::from(8_u64)])
                .into_iter()
                .map(|b| b.0)
                .map(cashu::BlindedMessage::from)
                .collect();
        let request = wire_mint::OnchainMintQuoteRequest {
            blinded_messages: blinds,
            wallet_key: core::generate_random_keypair().public_key(),
            amount: None,
        };
        service
            .create_onchain_mint_quote(request, time::OffsetDateTime::now_utc())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn quote_status_lists_the_deposits_and_what_a_settled_quote_can_reclaim() {
        for (status, state, uncredited) in [
            (
                MintStatus::Pending { blinds: vec![] },
                wire_mint::OnchainMintQuoteState::Open,
                0,
            ),
            (
                MintStatus::Paid { signatures: vec![] },
                wire_mint::OnchainMintQuoteState::Minted,
                7,
            ),
            (
                MintStatus::Expired,
                wire_mint::OnchainMintQuoteState::Expired,
                7,
            ),
        ] {
            let mut repo = MockRepository::new();
            let mut clowder = MockClowderClient::new();
            let (_, keyset) = core_tests::generate_random_ecash_keyset();
            let op = MintOperation {
                qid: Uuid::new_v4(),
                kid: keyset.id.into(),
                recipient: bitcoin::Address::from_str("1BwBExCU5qfkt1G7rqX8zDkKhhGe2p9Fdb")
                    .unwrap(),
                target: bitcoin::Amount::from_sat(5),
                expiry: time::OffsetDateTime::now_utc(),
                wallet_key: None,
                reclaim: None,
                status,
            };
            let qid = op.qid;
            repo.expect_load_mintop().returning(move |_| Ok(op.clone()));
            let deposit = wire_mint::OnchainMintDeposit {
                txid: bitcoin::Txid::from_byte_array([1; 32]),
                amount: bitcoin::Amount::from_sat(12),
                confirmations: 2,
                counted: true,
            };
            let listed = deposit.clone();
            clowder
                .expect_mint_deposits()
                .returning(move |_, _, _, _| Ok(vec![listed.clone()]));
            clowder
                .expect_verify_onchain_mint_reclaim()
                .times(usize::from(uncredited > 0))
                .returning(|_, _| Ok(bitcoin::Amount::from_sat(7)));
            let service = Service {
                wdc: Arc::new(MockWildcatClient::new()),
                repo: Arc::new(repo),
                clowder_cl: Arc::new(clowder),
                melt_quote_expiry: time::Duration::seconds(3600),
                mint_quote_expiry: time::Duration::seconds(3600),
                min_mint_threshold: bitcoin::Amount::ZERO,
                mint_reclaim_fee: bitcoin::Amount::ZERO,
                melt_fee_ppk: 10,
                min_feerate_sat_per_vb: 1.0,
                alpha_id: core::generate_random_keypair().public_key(),
                melts_in_flight: Default::default(),
            };
            let status = service.onchain_mint_quote_status(qid).await.unwrap();
            assert_eq!(status.state, state);
            assert_eq!(status.deposits, [deposit]);
            assert_eq!(status.uncredited.to_sat(), uncredited);
        }
    }

    #[tokio::test]
    async fn reclaim_credits_what_it_issues_plus_the_fee_to_the_quote_wallet() {
        let mut wdc = MockWildcatClient::new();
        let mut repo = MockRepository::new();
        let mut clowder = MockClowderClient::new();
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let wallet = core::generate_random_keypair();
        let wallet_key = wallet.public_key();
        let op = MintOperation {
            qid: quote_id(&wallet_key),
            kid: keyset.id.into(),
            recipient: bitcoin::Address::from_str("1BwBExCU5qfkt1G7rqX8zDkKhhGe2p9Fdb").unwrap(),
            target: bitcoin::Amount::from_sat(5),
            expiry: time::OffsetDateTime::now_utc(),
            wallet_key: Some(wallet.public_key()),
            reclaim: None,
            status: MintStatus::Paid { signatures: vec![] },
        };
        let qid = op.qid;
        repo.expect_load_mintop().returning(move |_| Ok(op.clone()));
        wdc.expect_get_active_keyset()
            .returning(move || Ok(info.id.into()));
        let served = keyset.clone();
        wdc.expect_keyset()
            .returning(move |_| Ok(bcr_wdc_utils::keys::to_keyset(&served, None)));
        wdc.expect_is_signed().returning(|_| Ok(false));
        repo.expect_start_mint_reclaim()
            .times(1)
            .returning(|_, _| Ok(()));
        repo.expect_finish_mint_reclaim()
            .times(1)
            .returning(|_| Ok(()));
        clowder
            .expect_verify_onchain_mint_reclaim()
            .returning(|_, _| Ok(bitcoin::Amount::from_sat(16)));
        wdc.expect_sign()
            .withf(|blinds| blinds.iter().map(|b| b.amount.to_u64()).eq([1, 2, 8]))
            .times(1)
            .returning(|_| Ok(vec![]));
        clowder
            .expect_reclaim_onchain()
            .withf(move |_, _, reclaim, _| {
                reclaim.amount == 14
                    && reclaim.wallet_key == wallet_key
                    && reclaim.outputs.len() == 3
            })
            .times(1)
            .returning(|_, _, _, signatures| Ok(signatures));
        let service = Service {
            wdc: Arc::new(wdc),
            repo: Arc::new(repo),
            clowder_cl: Arc::new(clowder),
            melt_quote_expiry: time::Duration::seconds(3600),
            mint_quote_expiry: time::Duration::seconds(3600),
            min_mint_threshold: bitcoin::Amount::ZERO,
            mint_reclaim_fee: bitcoin::Amount::from_sat(3),
            melt_fee_ppk: 10,
            min_feerate_sat_per_vb: 1.0,
            alpha_id: core::generate_random_keypair().public_key(),
            melts_in_flight: Default::default(),
        };
        let amounts = [1u64, 2, 8].map(Amount::from);
        let blinds: Vec<_> = signatures_test::generate_blinds(keyset.id.into(), &amounts)
            .into_iter()
            .map(|b| b.0)
            .map(cashu::BlindedMessage::from)
            .collect();
        let request = wire_mint::OnchainMintReclaimRequest::new(qid, blinds.clone(), &wallet);
        service.reclaim_onchain_mint(request).await.unwrap();
        let stranger = core::generate_random_keypair();
        let request = wire_mint::OnchainMintReclaimRequest::new(qid, blinds, &stranger);
        service.reclaim_onchain_mint(request).await.unwrap_err();
    }

    #[tokio::test]
    async fn a_reclaim_clowder_refuses_is_finished_before_other_outputs_are_signed() {
        let mut wdc = MockWildcatClient::new();
        let mut repo = MockRepository::new();
        let mut clowder = MockClowderClient::new();
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let wallet = core::generate_random_keypair();
        let qid = quote_id(&wallet.public_key());
        let op = Arc::new(Mutex::new(MintOperation {
            qid,
            kid: keyset.id.into(),
            recipient: bitcoin::Address::from_str("1BwBExCU5qfkt1G7rqX8zDkKhhGe2p9Fdb").unwrap(),
            target: bitcoin::Amount::from_sat(5),
            expiry: time::OffsetDateTime::now_utc(),
            wallet_key: Some(wallet.public_key()),
            reclaim: None,
            status: MintStatus::Expired,
        }));
        let stored = op.clone();
        repo.expect_load_mintop()
            .returning(move |_| Ok(stored.lock().unwrap().clone()));
        let stored = op.clone();
        repo.expect_start_mint_reclaim()
            .returning(move |_, reclaim| {
                stored.lock().unwrap().reclaim = Some(reclaim);
                Ok(())
            });
        let stored = op.clone();
        repo.expect_finish_mint_reclaim().returning(move |_| {
            stored.lock().unwrap().reclaim = None;
            Ok(())
        });
        repo.expect_list_unfinished_mint_reclaims()
            .returning(move || Ok(vec![qid]));
        wdc.expect_get_active_keyset()
            .returning(move || Ok(info.id.into()));
        let served = keyset.clone();
        wdc.expect_keyset()
            .returning(move |_| Ok(bcr_wdc_utils::keys::to_keyset(&served, None)));
        wdc.expect_is_signed().returning(|_| Ok(false));
        let signed = Arc::new(Mutex::new(Vec::new()));
        let requested = signed.clone();
        wdc.expect_sign().returning(move |blinds| {
            requested.lock().unwrap().push(blinds);
            Ok(vec![])
        });
        clowder
            .expect_verify_onchain_mint_reclaim()
            .returning(|_, _| Ok(bitcoin::Amount::from_sat(8)));
        let mut refusals = 2;
        clowder
            .expect_reclaim_onchain()
            .times(3)
            .returning(move |_, _, _, signatures| {
                if refusals > 0 {
                    refusals -= 1;
                    return Err(Error::Internal(String::from("refused")));
                }
                Ok(signatures)
            });
        let service = Service {
            wdc: Arc::new(wdc),
            repo: Arc::new(repo),
            clowder_cl: Arc::new(clowder),
            melt_quote_expiry: time::Duration::seconds(3600),
            mint_quote_expiry: time::Duration::seconds(3600),
            min_mint_threshold: bitcoin::Amount::ZERO,
            mint_reclaim_fee: bitcoin::Amount::ZERO,
            melt_fee_ppk: 10,
            min_feerate_sat_per_vb: 1.0,
            alpha_id: core::generate_random_keypair().public_key(),
            melts_in_flight: Default::default(),
        };
        let outputs = || -> Vec<_> {
            signatures_test::generate_blinds(keyset.id.into(), &[Amount::from(8_u64)])
                .into_iter()
                .map(|b| cashu::BlindedMessage::from(b.0))
                .collect()
        };
        let first = outputs();
        for outputs in [first.clone(), outputs()] {
            let request = wire_mint::OnchainMintReclaimRequest::new(qid, outputs, &wallet);
            service.reclaim_onchain_mint(request).await.unwrap_err();
        }

        service.finish_mint_reclaims().await.unwrap();

        assert!(op.lock().unwrap().reclaim.is_none());
        assert!(signed.lock().unwrap().iter().all(|blinds| *blinds == first));
    }

    #[tokio::test]
    async fn reclaim_refuses_a_quote_id_that_does_not_commit_to_the_wallet_key() {
        let mut repo = MockRepository::new();
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let wallet = core::generate_random_keypair();
        let op = MintOperation {
            qid: Uuid::new_v4(),
            kid: keyset.id.into(),
            recipient: bitcoin::Address::from_str("1BwBExCU5qfkt1G7rqX8zDkKhhGe2p9Fdb").unwrap(),
            target: bitcoin::Amount::from_sat(5),
            expiry: time::OffsetDateTime::now_utc(),
            wallet_key: Some(wallet.public_key()),
            reclaim: None,
            status: MintStatus::Paid { signatures: vec![] },
        };
        let qid = op.qid;
        repo.expect_load_mintop().returning(move |_| Ok(op.clone()));
        let service = Service {
            wdc: Arc::new(MockWildcatClient::new()),
            repo: Arc::new(repo),
            clowder_cl: Arc::new(MockClowderClient::new()),
            melt_quote_expiry: time::Duration::seconds(3600),
            mint_quote_expiry: time::Duration::seconds(3600),
            min_mint_threshold: bitcoin::Amount::ZERO,
            mint_reclaim_fee: bitcoin::Amount::ZERO,
            melt_fee_ppk: 10,
            min_feerate_sat_per_vb: 1.0,
            alpha_id: core::generate_random_keypair().public_key(),
            melts_in_flight: Default::default(),
        };
        let request = wire_mint::OnchainMintReclaimRequest::new(qid, vec![], &wallet);
        service.reclaim_onchain_mint(request).await.unwrap_err();
    }

    #[tokio::test]
    async fn new_onchain_mintop_named_amount_is_the_payment_amount() {
        let mut wdc = MockWildcatClient::new();
        let mut repo = MockRepository::new();
        let mut clowder = MockClowderClient::new();
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let named = bitcoin::Amount::from_sat(5);
        wdc.expect_get_active_keyset()
            .times(2)
            .returning(move || Ok(info.id.into()));
        let served = keyset.clone();
        wdc.expect_keyset()
            .returning(move |_| Ok(bcr_wdc_utils::keys::to_keyset(&served, None)));
        clowder
            .expect_request_onchain_mint_address()
            .times(1)
            .returning(|_, _| {
                Ok(
                    bitcoin::Address::from_str("1BwBExCU5qfkt1G7rqX8zDkKhhGe2p9Fdb")
                        .unwrap()
                        .assume_checked(),
                )
            });
        repo.expect_store_mintop()
            .withf(move |op| {
                op.target == named && op.wallet_key.is_some_and(|key| op.qid == quote_id(&key))
            })
            .times(1)
            .returning(|_| Ok(()));
        clowder
            .expect_sign_onchain_mint_response()
            .withf(move |body| body.payment_amount == named)
            .times(1)
            .returning(|_| {
                let signature =
                    bitcoin::secp256k1::schnorr::Signature::from_slice(&[0; 64]).unwrap();
                Ok((String::new(), signature))
            });
        let service = Service {
            wdc: Arc::new(wdc),
            repo: Arc::new(repo),
            clowder_cl: Arc::new(clowder),
            melt_quote_expiry: time::Duration::seconds(3600),
            mint_quote_expiry: time::Duration::seconds(3600),
            min_mint_threshold: bitcoin::Amount::ZERO,
            mint_reclaim_fee: bitcoin::Amount::ZERO,
            melt_fee_ppk: 10,
            min_feerate_sat_per_vb: 1.0,
            alpha_id: core::generate_random_keypair().public_key(),
            melts_in_flight: Default::default(),
        };
        let blinds: Vec<_> =
            signatures_test::generate_blinds(keyset.id.into(), &[1_u64, 4, 8].map(Amount::from))
                .into_iter()
                .map(|b| b.0)
                .map(cashu::BlindedMessage::from)
                .collect();
        let mut request = wire_mint::OnchainMintQuoteRequest {
            blinded_messages: blinds,
            wallet_key: core::generate_random_keypair().public_key(),
            amount: Some(named),
        };
        service
            .create_onchain_mint_quote(request.clone(), time::OffsetDateTime::now_utc())
            .await
            .unwrap();
        for not_covered in [6, 14] {
            request.amount = Some(bitcoin::Amount::from_sat(not_covered));
            service
                .create_onchain_mint_quote(request.clone(), time::OffsetDateTime::now_utc())
                .await
                .unwrap_err();
        }
        request.blinded_messages[0].amount = Amount::from(1_u64 << 49);
        request.amount = Some(bitcoin::Amount::from_sat(12));
        service
            .create_onchain_mint_quote(request, time::OffsetDateTime::now_utc())
            .await
            .unwrap_err();
    }

    #[tokio::test]
    async fn new_onchain_mintop_blinds_less_than_threshold() {
        let wdc = MockWildcatClient::new();
        let repo = MockRepository::new();
        let clowder = MockClowderClient::new();
        let service = Service {
            wdc: Arc::new(wdc),
            repo: Arc::new(repo),
            clowder_cl: Arc::new(clowder),
            melt_quote_expiry: time::Duration::seconds(3600),
            mint_quote_expiry: time::Duration::seconds(3600),
            min_mint_threshold: bitcoin::Amount::from_sat(1000),
            mint_reclaim_fee: bitcoin::Amount::ZERO,
            melt_fee_ppk: 10,
            min_feerate_sat_per_vb: 1.0,
            alpha_id: core::generate_random_keypair().public_key(),
            melts_in_flight: Default::default(),
        };
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let blinds: Vec<_> =
            signatures_test::generate_blinds(keyset.id.into(), &[Amount::from(8_u64)])
                .into_iter()
                .map(|b| b.0)
                .map(cashu::BlindedMessage::from)
                .collect();
        let request = wire_mint::OnchainMintQuoteRequest {
            blinded_messages: blinds,
            wallet_key: core::generate_random_keypair().public_key(),
            amount: None,
        };
        service
            .create_onchain_mint_quote(request, time::OffsetDateTime::now_utc())
            .await
            .unwrap_err();
    }

    #[tokio::test]
    async fn new_onchain_meltop_no_reserves() {
        let mut wdc = MockWildcatClient::new();
        let mut repo = MockRepository::new();
        let mut clowder = MockClowderClient::new();
        wdc.expect_verify_fingerprints()
            .times(1)
            .returning(|_| Ok(()));
        wdc.expect_keyset_info()
            .times(1)
            .returning(|kid| Ok(keyset_info_in(kid, ecash::DEFAULT_CURRENCY_UNIT)));
        wdc.expect_check_spendable().times(1).returning(|ys| {
            let mut states = Vec::with_capacity(ys.len());
            for y in ys {
                states.push(cashu::ProofState {
                    y,
                    state: cashu::State::Unspent,
                    witness: None,
                });
            }
            Ok(states)
        });
        clowder
            .expect_get_onchain_reserve()
            .times(1)
            .returning(|| Ok(bitcoin::Amount::from_sat(100_000)));
        clowder
            .expect_verify_onchain_address()
            .times(1)
            .returning(|addr| Ok(addr.assume_checked()));
        clowder
            .expect_estimate_onchain_tx()
            .times(1)
            .returning(|_, _| Ok(dummy_estimate(216, 1.0)));
        repo.expect_reserve_meltop()
            .times(1)
            .returning(|_, _, _| Ok(bitcoin::Amount::from_sat(100_001)));
        repo.expect_store_denied_meltop()
            .times(1)
            .returning(|_| Ok(()));
        clowder
            .expect_authenticate_attestation()
            .times(1)
            .returning(|_, _| Ok(()));
        let service = Service {
            wdc: Arc::new(wdc),
            repo: Arc::new(repo),
            clowder_cl: Arc::new(clowder),
            melt_quote_expiry: time::Duration::seconds(3600),
            mint_quote_expiry: time::Duration::seconds(3600),
            min_mint_threshold: bitcoin::Amount::ZERO,
            mint_reclaim_fee: bitcoin::Amount::ZERO,
            melt_fee_ppk: 10,
            min_feerate_sat_per_vb: 1.0,
            alpha_id: core::generate_random_keypair().public_key(),
            melts_in_flight: Default::default(),
        };
        let address = bitcoin::Address::from_str("1BwBExCU5qfkt1G7rqX8zDkKhhGe2p9Fdb").unwrap();
        let amounts = vec![Amount::from(512), Amount::from(512)];
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let fps = signatures_test::generate_fingerprints(&keyset, &amounts);
        let request = wire_melt::MeltQuoteOnchainRequest {
            inputs: bcr_common::wire::attestation::AttestedFingerprints {
                inputs: fps,
                attestation: dummy_attestation(),
            },
            address,
            amount: bitcoin::Amount::from_sat(800),
            network_fee: bitcoin::Amount::from_sat(216),
            wallet_key: core::generate_random_keypair().public_key(),
        };
        let response = service
            .create_onchain_melt_quote(request, time::OffsetDateTime::now_utc())
            .await;
        assert!(matches!(response, Err(Error::ServiceUnavailable(_))));
    }

    #[tokio::test]
    async fn new_onchain_meltop_ok() {
        let mut wdc = MockWildcatClient::new();
        let mut repo = MockRepository::new();
        let mut clowder = MockClowderClient::new();
        wdc.expect_verify_fingerprints()
            .times(1)
            .returning(|_| Ok(()));
        wdc.expect_keyset_info()
            .times(1)
            .returning(|kid| Ok(keyset_info_in(kid, ecash::DEFAULT_CURRENCY_UNIT)));
        wdc.expect_check_spendable().times(1).returning(|ys| {
            let mut states = Vec::with_capacity(ys.len());
            for y in ys {
                states.push(cashu::ProofState {
                    y,
                    state: cashu::State::Unspent,
                    witness: None,
                });
            }
            Ok(states)
        });
        wdc.expect_reserve_inputs()
            .times(1)
            .returning(|_, _| Ok(()));
        clowder
            .expect_get_onchain_reserve()
            .times(2)
            .returning(|| Ok(bitcoin::Amount::from_sat(100_000)));
        clowder
            .expect_verify_onchain_address()
            .times(1)
            .returning(|addr| Ok(addr.assume_checked()));
        clowder
            .expect_estimate_onchain_tx()
            .times(1)
            .returning(|_, _| Ok(dummy_estimate(216, 1.0)));
        repo.expect_reserve_meltop()
            .times(1)
            .returning(|op, _, _| Ok(op.outflow().unwrap()));
        clowder
            .expect_sign_onchain_melt_response()
            .times(1)
            .returning(|_| {
                let signature =
                    bitcoin::secp256k1::schnorr::Signature::from_slice(&[0; 64]).unwrap();
                Ok((String::new(), signature))
            });
        repo.expect_set_meltop_commitment()
            .times(1)
            .returning(|_, _| Ok(()));
        clowder
            .expect_authenticate_attestation()
            .times(1)
            .returning(|_, _| Ok(()));
        let service = Service {
            wdc: Arc::new(wdc),
            repo: Arc::new(repo),
            clowder_cl: Arc::new(clowder),
            melt_quote_expiry: time::Duration::seconds(3600),
            mint_quote_expiry: time::Duration::seconds(3600),
            min_mint_threshold: bitcoin::Amount::ZERO,
            mint_reclaim_fee: bitcoin::Amount::ZERO,
            melt_fee_ppk: 10,
            min_feerate_sat_per_vb: 1.0,
            alpha_id: core::generate_random_keypair().public_key(),
            melts_in_flight: Default::default(),
        };
        let address = bitcoin::Address::from_str("1BwBExCU5qfkt1G7rqX8zDkKhhGe2p9Fdb").unwrap();
        let amounts = vec![Amount::from(512), Amount::from(512)];
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let fps = signatures_test::generate_fingerprints(&keyset, &amounts);
        let request = wire_melt::MeltQuoteOnchainRequest {
            inputs: bcr_common::wire::attestation::AttestedFingerprints {
                inputs: fps,
                attestation: dummy_attestation(),
            },
            address,
            amount: bitcoin::Amount::from_sat(800),
            network_fee: bitcoin::Amount::from_sat(216),
            wallet_key: core::generate_random_keypair().public_key(),
        };
        service
            .create_onchain_melt_quote(request, time::OffsetDateTime::now_utc())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn melt_onchain_ok() {
        let mut wdc = MockWildcatClient::new();
        let mut repo = MockRepository::new();
        let mut clowder = MockClowderClient::new();
        let mut vault = MockVaultService::new();
        let (kinfo, keyset) = core_tests::generate_random_ecash_keyset();
        let c_proofs = core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(8_u64)]);
        let proofs: Vec<_> = c_proofs
            .iter()
            .cloned()
            .map(|p| ecash::Proof::try_from(p).unwrap())
            .collect();
        let input_ys = proofs.ys().unwrap();
        let qid = Uuid::new_v4();
        let signature = bitcoin::secp256k1::schnorr::Signature::from_slice(&[0; 64]).unwrap();
        let op = onchain::MeltOperation {
            qid,
            available: 8,
            address: String::from("1BwBExCU5qfkt1G7rqX8zDkKhhGe2p9Fdb"),
            target: bitcoin::Amount::from_sat(8),
            expiry: time::OffsetDateTime::now_utc() + time::Duration::seconds(3600),
            fees: 0,
            wallet_key: core::generate_random_keypair().public_key().into(),
            input_ys,
            fp_digest: wire_attestation::fp_digest(
                &wire_attestation::project_to_fingerprints(&c_proofs).unwrap(),
            ),
            commitment: Some(signature),
            status: onchain::MeltStatus::Pending,
        };
        wdc.expect_verify_proofs().times(1).returning(|_| Ok(()));
        wdc.expect_check_spendable().times(1).returning(|ys| {
            let mut states = Vec::with_capacity(ys.len());
            for y in ys {
                states.push(cashu::ProofState {
                    y,
                    state: cashu::State::Unspent,
                    witness: None,
                });
            }
            Ok(states)
        });
        repo.expect_load_meltop()
            .times(1)
            .returning(move |_| Ok(op.clone()));
        clowder
            .expect_verify_onchain_address()
            .times(1)
            .returning(|addr| Ok(addr.assume_checked()));
        wdc.expect_keyset_info()
            .times(1)
            .returning(move |_| Ok(kinfo.clone().into()));
        let cloned_keyset = keyset.clone();
        wdc.expect_keyset()
            .times(2)
            .returning(move |_| Ok(bcr_wdc_utils::keys::to_keyset(&cloned_keyset.clone(), None)));
        let cloned_keyset = keyset.clone();
        wdc.expect_sign().times(1).returning(move |blinds| {
            let amounts: Vec<_> = blinds.iter().map(|b| b.amount).collect();
            let signatures =
                signatures_test::generate_signatures(cloned_keyset.id.into(), &amounts);
            Ok(signatures)
        });
        vault.expect_store_proofs().times(1).returning(|_| Ok(()));
        wdc.expect_burn().times(1).returning(|_| Ok(()));
        clowder
            .expect_melt_onchain()
            .times(1)
            .returning(|_| Ok(bitcoin::Txid::all_zeros()));
        repo.expect_update_meltop_status()
            .times(1)
            .returning(|_, _| Ok(()));
        let service = Service {
            wdc: Arc::new(wdc),
            repo: Arc::new(repo),
            clowder_cl: Arc::new(clowder),
            melt_quote_expiry: time::Duration::seconds(3600),
            mint_quote_expiry: time::Duration::seconds(3600),
            min_mint_threshold: bitcoin::Amount::ZERO,
            mint_reclaim_fee: bitcoin::Amount::ZERO,
            melt_fee_ppk: 10,
            min_feerate_sat_per_vb: 1.0,
            alpha_id: core::generate_random_keypair().public_key(),
            melts_in_flight: Default::default(),
        };
        let request = wire_melt::MeltOnchainRequest {
            quote: qid,
            inputs: proofs,
        };
        service
            .melt_onchain(request, time::OffsetDateTime::now_utc(), &vault)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn melt_onchain_rejects_on_digest_mismatch() {
        let mut wdc = MockWildcatClient::new();
        let mut repo = MockRepository::new();
        let clowder = MockClowderClient::new();
        let vault = MockVaultService::new();
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let c_proofs = core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(8_u64)]);
        let proofs: Vec<_> = c_proofs
            .iter()
            .cloned()
            .map(|p| ecash::Proof::try_from(p).unwrap())
            .collect();
        let input_ys = proofs.ys().unwrap();
        let qid = Uuid::new_v4();
        let signature = bitcoin::secp256k1::schnorr::Signature::from_slice(&[0; 64]).unwrap();
        // quote digest over different fingerprints than the presented proofs
        let op = onchain::MeltOperation {
            qid,
            available: 8,
            address: String::from("1BwBExCU5qfkt1G7rqX8zDkKhhGe2p9Fdb"),
            target: bitcoin::Amount::from_sat(8),
            expiry: time::OffsetDateTime::now_utc() + time::Duration::seconds(3600),
            fees: 0,
            wallet_key: core::generate_random_keypair().public_key().into(),
            input_ys,
            fp_digest: [1u8; 32],
            commitment: Some(signature),
            status: onchain::MeltStatus::Pending,
        };
        wdc.expect_verify_proofs().times(1).returning(|_| Ok(()));
        wdc.expect_check_spendable().times(1).returning(|ys| {
            let mut states = Vec::with_capacity(ys.len());
            for y in ys {
                states.push(cashu::ProofState {
                    y,
                    state: cashu::State::Unspent,
                    witness: None,
                });
            }
            Ok(states)
        });
        repo.expect_load_meltop()
            .times(1)
            .returning(move |_| Ok(op.clone()));
        let service = Service {
            wdc: Arc::new(wdc),
            repo: Arc::new(repo),
            clowder_cl: Arc::new(clowder),
            melt_quote_expiry: time::Duration::seconds(3600),
            mint_quote_expiry: time::Duration::seconds(3600),
            min_mint_threshold: bitcoin::Amount::ZERO,
            mint_reclaim_fee: bitcoin::Amount::ZERO,
            melt_fee_ppk: 10,
            min_feerate_sat_per_vb: 1.0,
            alpha_id: core::generate_random_keypair().public_key(),
            melts_in_flight: Default::default(),
        };
        let request = wire_melt::MeltOnchainRequest {
            quote: qid,
            inputs: proofs,
        };
        let err = service
            .melt_onchain(request, time::OffsetDateTime::now_utc(), &vault)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)));
    }

    #[tokio::test]
    async fn melt_quote_rejects_when_attestation_invalid() {
        let wdc = MockWildcatClient::new();
        let repo = MockRepository::new();
        let mut clowder = MockClowderClient::new();
        // attestation is authenticated at quote (commitment) time, before any other work
        clowder
            .expect_authenticate_attestation()
            .times(1)
            .returning(|_, _| {
                Err(Error::Attestation(
                    bcr_common::wire::attestation::AttestationError::DigestMismatch,
                ))
            });
        let service = Service {
            wdc: Arc::new(wdc),
            repo: Arc::new(repo),
            clowder_cl: Arc::new(clowder),
            melt_quote_expiry: time::Duration::seconds(3600),
            mint_quote_expiry: time::Duration::seconds(3600),
            min_mint_threshold: bitcoin::Amount::ZERO,
            mint_reclaim_fee: bitcoin::Amount::ZERO,
            melt_fee_ppk: 10,
            min_feerate_sat_per_vb: 1.0,
            alpha_id: core::generate_random_keypair().public_key(),
            melts_in_flight: Default::default(),
        };
        let address = bitcoin::Address::from_str("1BwBExCU5qfkt1G7rqX8zDkKhhGe2p9Fdb").unwrap();
        let amounts = vec![Amount::from(512)];
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let fps = signatures_test::generate_fingerprints(&keyset, &amounts);
        let request = wire_melt::MeltQuoteOnchainRequest {
            inputs: bcr_common::wire::attestation::AttestedFingerprints {
                inputs: fps,
                attestation: dummy_attestation(),
            },
            address,
            amount: bitcoin::Amount::from_sat(512),
            network_fee: bitcoin::Amount::ZERO,
            wallet_key: core::generate_random_keypair().public_key(),
        };
        let err = service
            .create_onchain_melt_quote(request, time::OffsetDateTime::now_utc())
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            Error::Attestation(bcr_common::wire::attestation::AttestationError::DigestMismatch)
        ));
    }

    #[tokio::test]
    async fn new_onchain_mintop_blinds_different_kids() {
        let mut wdc = MockWildcatClient::new();
        let repo = MockRepository::new();
        let clowder = MockClowderClient::new();
        let (info1, keyset1) = core_tests::generate_random_ecash_keyset();
        let (_, keyset2) = core_tests::generate_random_ecash_keyset();
        wdc.expect_get_active_keyset()
            .times(1)
            .returning(move || Ok(info1.id.into()));
        let service = Service {
            wdc: Arc::new(wdc),
            repo: Arc::new(repo),
            clowder_cl: Arc::new(clowder),
            melt_quote_expiry: time::Duration::seconds(3600),
            mint_quote_expiry: time::Duration::seconds(3600),
            min_mint_threshold: bitcoin::Amount::ZERO,
            mint_reclaim_fee: bitcoin::Amount::ZERO,
            melt_fee_ppk: 10,
            min_feerate_sat_per_vb: 1.0,
            alpha_id: core::generate_random_keypair().public_key(),
            melts_in_flight: Default::default(),
        };
        let blinds1: Vec<_> =
            signatures_test::generate_blinds(keyset1.id.into(), &[Amount::from(8_u64)])
                .into_iter()
                .map(|b| b.0)
                .map(cashu::BlindedMessage::from)
                .collect();
        let blinds2: Vec<_> =
            signatures_test::generate_blinds(keyset2.id.into(), &[Amount::from(8_u64)])
                .into_iter()
                .map(|b| b.0)
                .map(cashu::BlindedMessage::from)
                .collect();
        let mut blinded_messages = Vec::new();
        blinded_messages.extend(blinds1);
        blinded_messages.extend(blinds2);
        let request = wire_mint::OnchainMintQuoteRequest {
            blinded_messages,
            wallet_key: core::generate_random_keypair().public_key(),
            amount: None,
        };
        service
            .create_onchain_mint_quote(request, time::OffsetDateTime::now_utc())
            .await
            .unwrap_err();
    }

    #[tokio::test]
    // test that melt_onchain succeeds when proofs are reserved
    async fn melt_onchain_proofs_reserved() {
        let mut wdc = MockWildcatClient::new();
        let mut repo = MockRepository::new();
        let mut clowder = MockClowderClient::new();
        let mut vault = MockVaultService::new();
        let (kinfo, keyset) = core_tests::generate_random_ecash_keyset();
        let c_proofs = core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(8_u64)]);
        let proofs: Vec<_> = c_proofs
            .iter()
            .cloned()
            .map(|p| ecash::Proof::try_from(p).unwrap())
            .collect();
        let input_ys = proofs.ys().unwrap();
        let qid = Uuid::new_v4();
        let signature = bitcoin::secp256k1::schnorr::Signature::from_slice(&[0; 64]).unwrap();
        let op = onchain::MeltOperation {
            qid,
            available: 8,
            address: String::from("1BwBExCU5qfkt1G7rqX8zDkKhhGe2p9Fdb"),
            target: bitcoin::Amount::from_sat(5),
            expiry: time::OffsetDateTime::now_utc() + time::Duration::seconds(3600),
            fees: 2,
            wallet_key: core::generate_random_keypair().public_key().into(),
            input_ys,
            fp_digest: wire_attestation::fp_digest(
                &wire_attestation::project_to_fingerprints(&c_proofs).unwrap(),
            ),
            commitment: Some(signature),
            status: onchain::MeltStatus::Pending,
        };
        wdc.expect_verify_proofs().times(1).returning(|_| Ok(()));
        wdc.expect_check_spendable().times(1).returning(|ys| {
            let mut states = Vec::with_capacity(ys.len());
            for y in ys {
                states.push(cashu::ProofState {
                    y,
                    state: cashu::State::Reserved,
                    witness: None,
                });
            }
            Ok(states)
        });
        repo.expect_load_meltop()
            .times(1)
            .returning(move |_| Ok(op.clone()));
        clowder
            .expect_verify_onchain_address()
            .times(1)
            .returning(|addr| Ok(addr.assume_checked()));
        wdc.expect_keyset_info()
            .times(1)
            .returning(move |_| Ok(ecash::KeySetInfo::from(kinfo.clone())));
        let cloned_keyset = ecash::KeySet::from(keyset.clone());
        wdc.expect_keyset()
            .times(2)
            .returning(move |_| Ok(cloned_keyset.clone()));
        wdc.expect_sign().times(1).returning(move |blinds| {
            let amounts: Vec<_> = blinds.iter().map(|b| b.amount).collect();
            let signatures = signatures_test::generate_signatures(keyset.id.into(), &amounts);
            Ok(signatures)
        });
        wdc.expect_burn()
            .with(eq(c_proofs.clone()))
            .times(1)
            .returning(|_| Ok(()));
        let expected_inputs = c_proofs.clone();
        clowder
            .expect_melt_onchain()
            .times(1)
            .withf(move |order| {
                order.inputs == expected_inputs
                    && order.target == bitcoin::Amount::from_sat(5)
                    && order.network_fee == bitcoin::Amount::from_sat(1)
            })
            .returning(|_| Ok(bitcoin::Txid::all_zeros()));
        vault.expect_store_proofs().times(1).returning(|_| Ok(()));
        repo.expect_update_meltop_status()
            .times(1)
            .returning(|_, _| Ok(()));
        let service = Service {
            wdc: Arc::new(wdc),
            repo: Arc::new(repo),
            clowder_cl: Arc::new(clowder),
            melt_quote_expiry: time::Duration::seconds(3600),
            mint_quote_expiry: time::Duration::seconds(3600),
            min_mint_threshold: bitcoin::Amount::ZERO,
            mint_reclaim_fee: bitcoin::Amount::ZERO,
            melt_fee_ppk: 10,
            min_feerate_sat_per_vb: 1.0,
            alpha_id: core::generate_random_keypair().public_key(),
            melts_in_flight: Default::default(),
        };
        let request = wire_melt::MeltOnchainRequest {
            quote: qid,
            inputs: proofs,
        };
        service
            .melt_onchain(request, time::OffsetDateTime::now_utc(), &vault)
            .await
            .unwrap();
    }

    fn keyset_info_in(kid: cashu::Id, unit: ecash::CurrencyUnit) -> ecash::KeySetInfo {
        let (info, _) = core_tests::generate_random_ecash_keyset();
        ecash::KeySetInfo {
            id: kid.into(),
            unit,
            ..info.into()
        }
    }

    fn melt_quote_mocks() -> (MockWildcatClient, MockRepository, MockClowderClient) {
        let mut wdc = MockWildcatClient::new();
        let repo = MockRepository::new();
        let mut clowder = MockClowderClient::new();
        clowder
            .expect_authenticate_attestation()
            .returning(|_, _| Ok(()));
        clowder
            .expect_verify_onchain_address()
            .returning(|addr| Ok(addr.assume_checked()));
        wdc.expect_verify_fingerprints().returning(|_| Ok(()));
        wdc.expect_keyset_info()
            .returning(|kid| Ok(keyset_info_in(kid, ecash::DEFAULT_CURRENCY_UNIT)));
        wdc.expect_check_spendable().returning(|ys| {
            Ok(ys
                .into_iter()
                .map(|y| cashu::ProofState {
                    y,
                    state: cashu::State::Unspent,
                    witness: None,
                })
                .collect())
        });
        (wdc, repo, clowder)
    }

    fn melt_service(
        wdc: MockWildcatClient,
        repo: MockRepository,
        clowder: MockClowderClient,
    ) -> Service {
        Service {
            wdc: Arc::new(wdc),
            repo: Arc::new(repo),
            clowder_cl: Arc::new(clowder),
            melt_quote_expiry: time::Duration::seconds(3600),
            mint_quote_expiry: time::Duration::seconds(3600),
            min_mint_threshold: bitcoin::Amount::ZERO,
            mint_reclaim_fee: bitcoin::Amount::ZERO,
            melt_fee_ppk: 10,
            min_feerate_sat_per_vb: 1.0,
            alpha_id: core::generate_random_keypair().public_key(),
            melts_in_flight: Default::default(),
        }
    }

    fn melt_quote_request(
        inputs: &[u64],
        amount: u64,
        network_fee: u64,
    ) -> wire_melt::MeltQuoteOnchainRequest {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let amounts: Vec<_> = inputs.iter().copied().map(Amount::from).collect();
        wire_melt::MeltQuoteOnchainRequest {
            inputs: bcr_common::wire::attestation::AttestedFingerprints {
                inputs: signatures_test::generate_fingerprints(&keyset, &amounts),
                attestation: dummy_attestation(),
            },
            address: bitcoin::Address::from_str("1BwBExCU5qfkt1G7rqX8zDkKhhGe2p9Fdb").unwrap(),
            amount: bitcoin::Amount::from_sat(amount),
            network_fee: bitcoin::Amount::from_sat(network_fee),
            wallet_key: core::generate_random_keypair().public_key(),
        }
    }

    #[tokio::test]
    async fn melt_quote_refuses_ecash_of_another_unit() {
        let (mut wdc, repo, mut clowder) = (
            MockWildcatClient::new(),
            MockRepository::new(),
            MockClowderClient::new(),
        );
        clowder
            .expect_authenticate_attestation()
            .returning(|_, _| Ok(()));
        wdc.expect_verify_fingerprints().returning(|_| Ok(()));
        wdc.expect_keyset_info()
            .times(1)
            .returning(|kid| Ok(keyset_info_in(kid, ecash::CurrencyUnit::usd())));
        let service = melt_service(wdc, repo, clowder);

        let response = service
            .create_onchain_melt_quote(
                melt_quote_request(&[512, 512], 800, 216),
                time::OffsetDateTime::now_utc(),
            )
            .await;

        assert!(matches!(response, Err(Error::InvalidInput(m)) if m.contains("usd")));
    }

    #[test]
    fn melt_fee_rounds_up() {
        let (wdc, repo, clowder) = melt_quote_mocks();
        let service = melt_service(wdc, repo, clowder);
        assert_eq!(
            service.melt_fee(bitcoin::Amount::ZERO).unwrap(),
            bitcoin::Amount::ZERO
        );
        assert_eq!(
            service.melt_fee(bitcoin::Amount::from_sat(100)).unwrap(),
            bitcoin::Amount::from_sat(1)
        );
        assert_eq!(
            service.melt_fee(bitcoin::Amount::from_sat(101)).unwrap(),
            bitcoin::Amount::from_sat(2)
        );
        assert!(matches!(
            service.melt_fee(bitcoin::Amount::MAX),
            Err(Error::InvalidInput(_))
        ));
    }

    #[test]
    fn min_network_fee_rounds_up() {
        assert_eq!(min_network_fee(216, 1.0), bitcoin::Amount::from_sat(216));
        assert_eq!(min_network_fee(216, 1.5), bitcoin::Amount::from_sat(324));
        assert_eq!(min_network_fee(198, 1.013), bitcoin::Amount::from_sat(201));
    }

    #[tokio::test]
    async fn melt_quote_rejects_input_mismatch() {
        let (wdc, repo, clowder) = melt_quote_mocks();
        let service = melt_service(wdc, repo, clowder);
        let request = melt_quote_request(&[512, 512], 800, 200);
        let err = service
            .create_onchain_melt_quote(request, time::OffsetDateTime::now_utc())
            .await
            .unwrap_err();
        let msg = match err {
            Error::InvalidInput(msg) => msg,
            _ => panic!("expected InvalidInput"),
        };
        assert!(msg.contains("1024"), "{msg}");
        assert!(msg.contains("800"), "{msg}");
        assert!(msg.contains("200"), "{msg}");
    }

    #[tokio::test]
    async fn melt_quote_rejects_amount_overflow() {
        let (wdc, repo, clowder) = melt_quote_mocks();
        let service = melt_service(wdc, repo, clowder);
        let request = melt_quote_request(&[512], u64::MAX, u64::MAX);
        let err = service
            .create_onchain_melt_quote(request, time::OffsetDateTime::now_utc())
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)));
    }

    #[tokio::test]
    async fn melt_quote_rejects_dust_amount() {
        let (wdc, repo, clowder) = melt_quote_mocks();
        let service = melt_service(wdc, repo, clowder);
        let request = melt_quote_request(&[128, 16], 100, 43);
        let err = service
            .create_onchain_melt_quote(request, time::OffsetDateTime::now_utc())
            .await
            .unwrap_err();
        let msg = match err {
            Error::InvalidInput(msg) => msg,
            _ => panic!("expected InvalidInput"),
        };
        assert!(msg.contains("dust"), "{msg}");
    }

    #[tokio::test]
    // the floor is the relay minimum, estimator confirmation targets do not raise it
    async fn melt_quote_rejects_network_fee_below_relay_floor() {
        let (wdc, repo, mut clowder) = melt_quote_mocks();
        clowder
            .expect_estimate_onchain_tx()
            .times(1)
            .returning(|_, _| Ok(dummy_estimate(216, 5.0)));
        let service = melt_service(wdc, repo, clowder);
        let request = melt_quote_request(&[512, 256, 128, 64, 32, 16, 8, 4, 2, 1], 800, 215);
        let err = service
            .create_onchain_melt_quote(request, time::OffsetDateTime::now_utc())
            .await
            .unwrap_err();
        let msg = match err {
            Error::InvalidInput(msg) => msg,
            _ => panic!("expected InvalidInput"),
        };
        assert!(msg.contains("215"), "{msg}");
        assert!(msg.contains("216"), "{msg}");
    }

    #[tokio::test]
    async fn melt_quote_cancels_on_reserve_inputs_conflict() {
        let (mut wdc, mut repo, mut clowder) = melt_quote_mocks();
        wdc.expect_reserve_inputs()
            .times(1)
            .returning(|_, _| Err(Error::InvalidInput(String::from("conflict"))));
        clowder
            .expect_estimate_onchain_tx()
            .returning(|_, _| Ok(dummy_estimate(216, 1.0)));
        clowder
            .expect_get_onchain_reserve()
            .returning(|| Ok(bitcoin::Amount::from_sat(100_000)));
        repo.expect_reserve_meltop()
            .returning(|op, _, _| Ok(op.outflow().unwrap()));
        repo.expect_update_meltop_status()
            .with(
                always(),
                function(|s| matches!(s, onchain::MeltStatus::Canceled)),
            )
            .times(1)
            .returning(|_, _| Ok(()));
        let service = melt_service(wdc, repo, clowder);
        let request = melt_quote_request(&[512, 512], 800, 216);
        let err = service
            .create_onchain_melt_quote(request, time::OffsetDateTime::now_utc())
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)));
    }

    #[tokio::test]
    async fn melt_quote_denies_when_reserve_drops_after_admission() {
        let (wdc, mut repo, mut clowder) = melt_quote_mocks();
        clowder
            .expect_estimate_onchain_tx()
            .returning(|_, _| Ok(dummy_estimate(216, 1.0)));
        let mut reserves = [100_000, 1_000].into_iter();
        clowder
            .expect_get_onchain_reserve()
            .times(2)
            .returning(move || Ok(bitcoin::Amount::from_sat(reserves.next().unwrap())));
        repo.expect_reserve_meltop()
            .returning(|op, _, _| Ok(op.outflow().unwrap()));
        repo.expect_store_denied_meltop()
            .times(1)
            .returning(|_| Ok(()));
        repo.expect_update_meltop_status()
            .with(
                always(),
                function(|s| matches!(s, onchain::MeltStatus::Canceled)),
            )
            .times(1)
            .returning(|_, _| Ok(()));
        let service = melt_service(wdc, repo, clowder);
        let request = melt_quote_request(&[512, 512], 800, 216);
        let err = service
            .create_onchain_melt_quote(request, time::OffsetDateTime::now_utc())
            .await
            .unwrap_err();
        assert!(matches!(err, Error::ServiceUnavailable(_)));
    }

    #[tokio::test]
    async fn melt_quote_retries_reservation_conflicts() {
        let (mut wdc, mut repo, mut clowder) = melt_quote_mocks();
        wdc.expect_reserve_inputs().returning(|_, _| Ok(()));
        clowder
            .expect_estimate_onchain_tx()
            .returning(|_, _| Ok(dummy_estimate(216, 1.0)));
        clowder
            .expect_get_onchain_reserve()
            .returning(|| Ok(bitcoin::Amount::from_sat(100_000)));
        clowder.expect_sign_onchain_melt_response().returning(|_| {
            let signature = bitcoin::secp256k1::schnorr::Signature::from_slice(&[0; 64]).unwrap();
            Ok((String::new(), signature))
        });
        let mut conflicts = MELT_RESERVE_ATTEMPTS - 1;
        repo.expect_reserve_meltop()
            .times(MELT_RESERVE_ATTEMPTS)
            .returning(move |op, _, _| {
                if conflicts == 0 {
                    return Ok(op.outflow().unwrap());
                }
                conflicts -= 1;
                Err(Error::TxConflict)
            });
        repo.expect_set_meltop_commitment().returning(|_, _| Ok(()));
        let service = melt_service(wdc, repo, clowder);
        let request = melt_quote_request(&[512, 512], 800, 216);
        service
            .create_onchain_melt_quote(request, time::OffsetDateTime::now_utc())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn melt_quote_fails_closed_when_pending_meltops_unreadable() {
        let (mut wdc, mut repo, mut clowder) = melt_quote_mocks();
        clowder
            .expect_estimate_onchain_tx()
            .returning(|_, _| Ok(dummy_estimate(216, 1.0)));
        clowder
            .expect_get_onchain_reserve()
            .returning(|| Ok(bitcoin::Amount::ZERO));
        repo.expect_reserve_meltop()
            .times(1)
            .returning(|_, _, _| Err(Error::DB(anyhow::anyhow!("unreadable pending meltop"))));
        wdc.expect_reserve_inputs().never();
        clowder.expect_sign_onchain_melt_response().never();
        let service = melt_service(wdc, repo, clowder);
        let request = melt_quote_request(&[512, 512], 800, 216);
        let err = service
            .create_onchain_melt_quote(request, time::OffsetDateTime::now_utc())
            .await
            .unwrap_err();
        assert!(matches!(err, Error::DB(_)));
    }

    #[tokio::test]
    async fn estimate_onchain_melt_reports_fees() {
        let (wdc, repo, mut clowder) = melt_quote_mocks();
        clowder
            .expect_estimate_onchain_tx()
            .times(1)
            .returning(|_, _| Ok(dummy_estimate(216, 1.5)));
        let service = melt_service(wdc, repo, clowder);
        let request = wire_melt::MeltOnchainEstimateRequest {
            amount: bitcoin::Amount::from_sat(101),
            address: None,
        };
        let response = service.estimate_onchain_melt(request).await.unwrap();
        assert_eq!(response.tx_vsize, 216);
        assert_eq!(response.feerates, dummy_estimate(216, 1.5).feerates);
        assert_eq!(response.melt_fee, bitcoin::Amount::from_sat(2));
        assert_eq!(response.melt_fee_ppk, 10);
    }

    fn replay_fixture(
        status: onchain::MeltStatus,
    ) -> (Uuid, Vec<ecash::Proof>, onchain::MeltOperation) {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let c_proofs = core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(8_u64)]);
        let proofs: Vec<_> = c_proofs
            .iter()
            .cloned()
            .map(|p| ecash::Proof::try_from(p).unwrap())
            .collect();
        let qid = Uuid::new_v4();
        let op = onchain::MeltOperation {
            qid,
            available: 8,
            address: String::from("1BwBExCU5qfkt1G7rqX8zDkKhhGe2p9Fdb"),
            target: bitcoin::Amount::from_sat(8),
            expiry: time::OffsetDateTime::now_utc() + time::Duration::seconds(3600),
            fees: 0,
            wallet_key: core::generate_random_keypair().public_key().into(),
            input_ys: proofs.ys().unwrap(),
            fp_digest: wire_attestation::fp_digest(
                &wire_attestation::project_to_fingerprints(&c_proofs).unwrap(),
            ),
            commitment: Some(bitcoin::secp256k1::schnorr::Signature::from_slice(&[0; 64]).unwrap()),
            status,
        };
        (qid, proofs, op)
    }

    #[tokio::test]
    async fn melt_replay_returns_stored_txid() {
        let txid = bitcoin::Txid::from_slice(&[7; 32]).unwrap();
        let (qid, proofs, op) = replay_fixture(onchain::MeltStatus::Paid { tx: txid });
        let mut repo = MockRepository::new();
        repo.expect_load_meltop()
            .times(1)
            .returning(move |_| Ok(op.clone()));
        let mut clowder = MockClowderClient::new();
        clowder.expect_melt_onchain().never();
        let service = melt_service(MockWildcatClient::new(), repo, clowder);
        let request = wire_melt::MeltOnchainRequest {
            quote: qid,
            inputs: proofs,
        };
        let resp = service
            .melt_onchain(
                request,
                time::OffsetDateTime::now_utc(),
                &MockVaultService::new(),
            )
            .await
            .unwrap();
        assert_eq!(resp.txid, txid);
    }

    #[tokio::test]
    async fn melt_replay_never_pays_twice() {
        let (qid, proofs, pending) = replay_fixture(onchain::MeltStatus::Pending);
        let (kinfo, keyset) = core_tests::generate_random_ecash_keyset();
        let txid = bitcoin::Txid::from_slice(&[9; 32]).unwrap();
        let paid = onchain::MeltOperation {
            status: onchain::MeltStatus::Paid { tx: txid },
            ..pending.clone()
        };
        let stored = Arc::new(Mutex::new(pending));
        let mut wdc = MockWildcatClient::new();
        let mut repo = MockRepository::new();
        let mut clowder = MockClowderClient::new();
        let mut vault = MockVaultService::new();
        let loads = stored.clone();
        repo.expect_load_meltop()
            .returning(move |_| Ok(loads.lock().unwrap().clone()));
        let updates = stored.clone();
        repo.expect_update_meltop_status()
            .times(1)
            .returning(move |_, _| {
                *updates.lock().unwrap() = paid.clone();
                Ok(())
            });
        wdc.expect_verify_proofs().returning(|_| Ok(()));
        wdc.expect_check_spendable().returning(|ys| {
            Ok(ys
                .into_iter()
                .map(|y| cashu::ProofState {
                    y,
                    state: cashu::State::Unspent,
                    witness: None,
                })
                .collect())
        });
        wdc.expect_keyset_info()
            .returning(move |_| Ok(kinfo.clone().into()));
        let cloned_keyset = keyset.clone();
        wdc.expect_keyset()
            .returning(move |_| Ok(bcr_wdc_utils::keys::to_keyset(&cloned_keyset.clone(), None)));
        let cloned_keyset = keyset.clone();
        wdc.expect_sign().returning(move |blinds| {
            let amounts: Vec<_> = blinds.iter().map(|b| b.amount).collect();
            Ok(signatures_test::generate_signatures(
                cloned_keyset.id.into(),
                &amounts,
            ))
        });
        wdc.expect_burn().returning(|_| Ok(()));
        vault.expect_store_proofs().returning(|_| Ok(()));
        clowder
            .expect_verify_onchain_address()
            .returning(|addr| Ok(addr.assume_checked()));
        clowder
            .expect_melt_onchain()
            .times(1)
            .returning(move |_| Ok(txid));
        let service = melt_service(wdc, repo, clowder);
        for _ in 0..2 {
            let request = wire_melt::MeltOnchainRequest {
                quote: qid,
                inputs: proofs.clone(),
            };
            let resp = service
                .melt_onchain(request, time::OffsetDateTime::now_utc(), &vault)
                .await
                .unwrap();
            assert_eq!(resp.txid, txid);
        }
    }

    #[tokio::test]
    async fn melt_replay_while_pending_is_transient() {
        let (qid, proofs, _) = replay_fixture(onchain::MeltStatus::Pending);
        let service = melt_service(
            MockWildcatClient::new(),
            MockRepository::new(),
            MockClowderClient::new(),
        );
        let _in_flight = MeltClaim::acquire(&service.melts_in_flight, qid).unwrap();
        let request = wire_melt::MeltOnchainRequest {
            quote: qid,
            inputs: proofs,
        };
        let err = service
            .melt_onchain(
                request,
                time::OffsetDateTime::now_utc(),
                &MockVaultService::new(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Error::ServiceUnavailable(_)));
    }

    #[tokio::test]
    async fn melt_replay_after_inputs_spent_without_txid_is_transient() {
        let (qid, proofs, op) = replay_fixture(onchain::MeltStatus::Pending);
        let mut wdc = MockWildcatClient::new();
        let mut repo = MockRepository::new();
        let mut clowder = MockClowderClient::new();
        repo.expect_load_meltop().returning(move |_| Ok(op.clone()));
        repo.expect_update_meltop_status().never();
        wdc.expect_verify_proofs().returning(|_| Ok(()));
        wdc.expect_check_spendable().returning(|ys| {
            Ok(ys
                .into_iter()
                .map(|y| cashu::ProofState {
                    y,
                    state: cashu::State::Spent,
                    witness: None,
                })
                .collect())
        });
        wdc.expect_sign().never();
        wdc.expect_burn().never();
        clowder.expect_melt_onchain().never();
        let service = melt_service(wdc, repo, clowder);
        let request = wire_melt::MeltOnchainRequest {
            quote: qid,
            inputs: proofs,
        };
        let err = service
            .melt_onchain(
                request,
                time::OffsetDateTime::now_utc(),
                &MockVaultService::new(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Error::ServiceUnavailable(_)));
    }
}
