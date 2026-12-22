// ----- standard library imports
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};
// ----- extra library imports
use bcr_common::{
    cashu,
    client::admin::core::{BRError, RNFError},
    core::{
        keys as core_keys, maturity,
        signature::{
            self, sign_ecash, verify_ecash_fingerprint, verify_ecash_proof, ProofFingerprint,
        },
        swap,
    },
    ecash,
    wire::{attestation as wire_attestation, swap as wire_swap},
};
use bcr_wdc_utils::{keys as keys_utils, signatures as signatures_utils};
use bitcoin::secp256k1 as secp;
use futures::future::JoinAll;
use itertools::izip;
use secp256k1::schnorr;
// ----- local imports
use crate::{
    core::{
        clients::{ClowderClient, TreasuryService},
        factory::KeysFactory,
    },
    error::{Error, Result},
    persistence::{Repository, SignatureOwner, StoredCommitment, StoredSignature},
    TStamp,
};

// ----- end imports

#[derive(Default)]
pub struct ListFilters {
    pub unit: Option<ecash::CurrencyUnit>,
    pub min_expiration: Option<time::Date>,
    pub max_expiration: Option<time::Date>,
}

pub struct Service {
    pub repository: Arc<dyn Repository>,
    pub clowder: Box<dyn ClowderClient>,
    pub keygen: KeysFactory,
    pub min_keyset_fees_ppk: AtomicU64,
    pub max_expiry: time::Duration,
    pub alpha_id: secp::PublicKey,
    pub settle_window_deadline: TStamp,
}

impl Service {
    /// right after startup only beta-signed swaps go through, so pending substitute
    /// exchanges settle before this mint swaps on its own
    pub fn in_settle_window(&self, now: TStamp) -> bool {
        now < self.settle_window_deadline
    }

    pub fn set_minimum_fees_ppk(&self, fees_ppk: u64) -> Result<()> {
        self.min_keyset_fees_ppk.store(fees_ppk, Ordering::Relaxed);
        Ok(())
    }

    pub async fn create(
        &self,
        unit: ecash::CurrencyUnit,
        now: TStamp,
        expiration: Option<u64>,
        fees_ppk: u64,
    ) -> Result<ecash::MintKeySetInfo> {
        let fees_ppk = std::cmp::max(fees_ppk, self.min_keyset_fees_ppk.load(Ordering::Relaxed));
        let entry = self.keygen.generate(unit, now, expiration, fees_ppk);
        let (kinfo, keyset) = bcr_wdc_utils::keys::from_entry(entry.clone());
        self.clowder.new_keyset(ecash::KeySet::from(keyset)).await?;
        self.repository.keys_store(entry).await?;
        Ok(kinfo)
    }

    pub async fn info(&self, kid: cashu::Id) -> Result<ecash::MintKeySetInfo> {
        self.repository
            .keys_info(kid)
            .await?
            .ok_or(Error::ResourceNotFound(RNFError::KeysetId(kid)))
    }

    pub async fn keys(&self, kid: cashu::Id) -> Result<ecash::MintKeySet> {
        self.repository
            .keys_load(kid)
            .await?
            .ok_or(Error::ResourceNotFound(RNFError::KeysetId(kid)))
    }

    pub async fn verify_proofs(&self, proofs: &[cashu::Proof]) -> Result<()> {
        let by_kid = bcr_common::core::signature::proofs_to_map(proofs.iter().cloned());
        for (kid, proofs) in by_kid {
            let keyset = self.keys(kid).await?;
            let c_keyset = cashu::MintKeySet::from(keyset);
            for proof in &proofs {
                verify_ecash_proof(&c_keyset, proof)?;
            }
        }
        Ok(())
    }

    pub async fn verify_fingerprints(&self, fps: &[ProofFingerprint]) -> Result<()> {
        let by_kid: HashMap<cashu::Id, Vec<&ProofFingerprint>> =
            fps.iter().fold(HashMap::new(), |mut kmap, fp| {
                kmap.entry(fp.keyset_id).or_default().push(fp);
                kmap
            });
        for (kid, fps) in by_kid {
            let keyset = self.keys(kid).await?;
            let c_keyset = cashu::MintKeySet::from(keyset);
            for fp in fps {
                verify_ecash_fingerprint(&c_keyset, fp)?;
            }
        }
        Ok(())
    }

    pub async fn list_info(&self, filters: ListFilters) -> Result<Vec<ecash::MintKeySetInfo>> {
        let min_tstamp = filters.min_expiration.map(maturity::credit_expires_at);
        let max_tstamp = filters.max_expiration.map(maturity::credit_expires_at);
        self.repository
            .keys_list_info(filters.unit, min_tstamp, max_tstamp)
            .await
    }

    pub async fn search_signature(
        &self,
        blind: &cashu::BlindedMessage,
    ) -> Result<Option<cashu::BlindSignature>> {
        self.repository.signature_load(blind).await
    }

    pub async fn sign_blinds(
        &self,
        blinds: &[cashu::BlindedMessage],
    ) -> Result<Vec<cashu::BlindSignature>> {
        let signatures = self.generate_signatures(blinds).await?;
        // all or nothing: a failure here leaves no signature behind for restore
        let stored = blinds
            .iter()
            .zip(signatures.iter().cloned())
            .map(|(blind, signature)| StoredSignature {
                y: blind.blinded_secret,
                signature,
            })
            .collect();
        self.repository.signatures_store(stored).await?;
        Ok(signatures)
    }

    async fn held_signature(
        &self,
        blind: &cashu::BlindedMessage,
    ) -> Result<Option<cashu::BlindSignature>> {
        let Some(signature) = self.repository.signature_load(blind).await? else {
            return Ok(None);
        };
        if signature.amount != blind.amount || signature.keyset_id != blind.keyset_id {
            return Err(Error::Conflict(format!(
                "signature already exists: {}",
                blind.blinded_secret
            )));
        }
        Ok(Some(signature))
    }

    pub async fn generate_signatures(
        &self,
        blinds: &[cashu::BlindedMessage],
    ) -> Result<Vec<cashu::BlindSignature>> {
        let Some(first_blind) = blinds.first() else {
            return Ok(Vec::new());
        };
        let mut keyset = self.keys(first_blind.keyset_id).await?;
        let mut signatures = Vec::with_capacity(blinds.len());
        for blind in blinds {
            let current_keyset = if blind.keyset_id == keyset.id.into() {
                &keyset
            } else {
                keyset = self.keys(blind.keyset_id).await?;
                &keyset
            };
            signatures.push(sign_ecash(current_keyset, blind)?);
        }
        Ok(signatures)
    }

    pub async fn store_signatures(
        &self,
        signatures: impl IntoIterator<Item = (cashu::PublicKey, cashu::BlindSignature)>,
    ) -> Result<()> {
        let stored: Vec<_> = signatures
            .into_iter()
            .map(|(y, signature)| StoredSignature { y, signature })
            .collect();
        self.repository.signatures_store(stored).await?;
        Ok(())
    }

    pub async fn check_state(
        &self,
        ys: &[cashu::PublicKey],
        now: TStamp,
    ) -> Result<Vec<cashu::ProofState>> {
        self.repository.commitment_clean_expired(now).await?;
        self.repository.ys_clean_expired(now).await?;
        let joined_spent = ys
            .iter()
            .map(|y| self.repository.proofs_contains(*y))
            .collect::<JoinAll<_>>();
        let states: Vec<_> = joined_spent.await.into_iter().collect::<Result<_>>()?;
        let reserveds = self.repository.ys_contains(ys).await?;
        let mut proof_states = Vec::with_capacity(states.len());
        for (state, reserved, y) in izip!(states.into_iter(), reserveds.into_iter(), ys.iter()) {
            if let Some(state) = state {
                proof_states.push(state);
            } else if reserved
                || self
                    .repository
                    .commitment_contains_inputs(std::slice::from_ref(y))
                    .await?
            {
                proof_states.push(cashu::ProofState {
                    y: *y,
                    state: cashu::State::Reserved,
                    witness: None,
                });
            } else {
                proof_states.push(cashu::ProofState {
                    y: *y,
                    state: cashu::State::Unspent,
                    witness: None,
                });
            }
        }
        Ok(proof_states)
    }

    pub async fn signed_commit_to_swap(
        &self,
        payload: String,
        signature: schnorr::Signature,
        now: TStamp,
    ) -> Result<(String, schnorr::Signature)> {
        let content: wire_swap::SwapCommitmentRequest = signature::deserialize_borsh_msg(&payload)?;
        signature::schnorr_verify_b64(
            &payload,
            &signature,
            &content.wallet_key.x_only_public_key().0,
        )?;
        let owner = self.clowder.verify_pk(&content.wallet_key).await?;
        let signature_owner = SignatureOwner::from(owner);
        if self.in_settle_window(now) && !matches!(signature_owner, SignatureOwner::Beta) {
            return Err(Error::ServiceUnavailable);
        }
        self.commit_to_swap_privileged(content, now, signature_owner)
            .await
    }

    pub async fn commit_to_swap(
        &self,
        request: wire_swap::SwapCommitmentRequest,
        now: TStamp,
    ) -> Result<(String, schnorr::Signature)> {
        if self.in_settle_window(now) {
            return Err(Error::ServiceUnavailable);
        }
        self.commit_to_swap_privileged(request, now, SignatureOwner::Unsigned)
            .await
    }

    pub async fn commit_to_swap_privileged(
        &self,
        request: wire_swap::SwapCommitmentRequest,
        now: TStamp,
        signed: SignatureOwner,
    ) -> Result<(String, schnorr::Signature)> {
        let expiry =
            time::OffsetDateTime::from_unix_timestamp(request.expiry as i64).map_err(|_| {
                Error::InvalidInput(BRError::Generic(String::from("invalid expiry timestamp")))
            })?;
        if expiry < now {
            return Err(Error::InvalidInput(BRError::Generic(String::from(
                "commitment already expired",
            ))));
        }
        let expiry = expiry.min(now + self.max_expiry);
        let core_fps = request
            .inputs
            .inputs
            .iter()
            .map(|fp| ProofFingerprint::from(fp.clone()))
            .collect::<Vec<_>>();
        signatures_utils::basic_fingerprints_checks(&core_fps)?;
        let c_outputs: Vec<_> = request
            .outputs
            .iter()
            .cloned()
            .map(cashu::BlindedMessage::from)
            .collect();
        signatures_utils::basic_blinds_checks(&request.outputs)?;
        self.clowder
            .authenticate_attestation(&self.alpha_id, &request.inputs)
            .await?;
        let kinfos = self.list_info(ListFilters::default()).await?;
        let kinfos = keys_utils::kinfos_list_to_map(kinfos);
        let kinfos = kinfos.into_iter().collect::<HashMap<_, _>>();
        swap::mint::verify_commit(&core_fps, &c_outputs, &kinfos)?;
        let ys: Vec<cashu::PublicKey> = request
            .inputs
            .inputs
            .iter()
            .map(|fp| cashu::PublicKey::from(fp.y))
            .collect();
        if !self
            .check_state(&ys, now)
            .await?
            .iter()
            .all(|state| matches!(state.state, cashu::State::Unspent))
        {
            return Err(Error::InvalidInput(BRError::Generic(String::from(
                "One or more proofs are not unspent",
            ))));
        }
        self.verify_fingerprints(&core_fps).await?;
        let bs: Vec<cashu::PublicKey> = request
            .outputs
            .iter()
            .map(|blind| blind.blinded_secret)
            .collect();
        if self.repository.commitment_contains_outputs(&bs).await? {
            return Err(Error::InvalidInput(BRError::Generic(String::from(
                "blinded messages committed",
            ))));
        }
        let wallet_key = request.wallet_key;
        let fp_digest = request.inputs.attestation.fp_digest;
        self.reserve(ys.clone(), expiry).await?;
        let (content, commitment) = match self.clowder.commit_to_swap(request).await {
            Ok(committed) => committed,
            Err(error) => {
                if let Err(release_error) = self.repository.ys_release(ys, expiry).await {
                    tracing::error!("failed to release reservation: {release_error}");
                }
                return Err(error);
            }
        };
        self.repository
            .commitment_store(
                ys,
                bs,
                expiry,
                wallet_key.into(),
                commitment,
                fp_digest,
                signed,
            )
            .await
            .inspect_err(|error| tracing::error!("failed to store commitment: {error}"))?;
        Ok((content, commitment))
    }

    pub async fn swap(
        &self,
        treasury: &dyn TreasuryService,
        inputs: Vec<ecash::Proof>,
        outputs: Vec<ecash::BlindedMessage>,
        commitment: schnorr::Signature,
        now: TStamp,
    ) -> Result<Vec<cashu::BlindSignature>> {
        signatures_utils::basic_proofs_checks(&inputs)?;
        signatures_utils::basic_blinds_checks(&outputs)?;
        let c_inputs = inputs
            .iter()
            .cloned()
            .map(cashu::Proof::from)
            .collect::<Vec<_>>();
        let c_outputs = outputs
            .iter()
            .cloned()
            .map(cashu::BlindedMessage::from)
            .collect::<Vec<_>>();
        let committed = match self.repository.commitment_load(&commitment).await {
            Ok(committed) => committed,
            Err(Error::ResourceNotFound(_)) => {
                return self
                    .replay_swap(&c_inputs, &c_outputs, commitment, now)
                    .await;
            }
            Err(error) => return Err(error),
        };
        if self.in_settle_window(now) && !matches!(committed.signed, SignatureOwner::Beta) {
            return Err(Error::ServiceUnavailable);
        }
        if committed.expiration < now {
            return Err(Error::InvalidInput(BRError::Generic(String::from(
                "commitment has expired",
            ))));
        }
        let signed = committed.signed;
        check_swap_matches_commitment(&committed, &c_inputs, &c_outputs)?;
        let (kinfos, _) = tokio::try_join!(
            self.list_info(ListFilters::default()),
            self.verify_proofs(&c_inputs)
        )?;
        let fee_policy = match signed {
            SignatureOwner::Alpha | SignatureOwner::Beta => swap::mint::FeePolicy::Ignore,
            SignatureOwner::Unsigned => swap::mint::FeePolicy::Apply,
        };
        let kinfo = keys_utils::kinfos_list_to_map(kinfos.clone());
        let kinfos = kinfo.into_iter().collect::<HashMap<_, _>>();
        swap::mint::verify_swap(&c_inputs, &c_outputs, &kinfos, fee_policy)?;
        let c_signatures = self.generate_signatures(&c_outputs).await?;
        let fee_premints = self.generate_fees_premints(&c_inputs, &c_outputs).await?;
        let fees = self.sign_fees(fee_premints).await?;

        let mut stored_signatures = outputs
            .iter()
            .zip(c_signatures.iter())
            .map(|(blind, signature)| StoredSignature {
                y: blind.blinded_secret,
                signature: signature.clone(),
            })
            .collect::<Vec<_>>();
        stored_signatures.extend(fees.stored_signatures);
        self.repository
            .swap_finalize(
                c_inputs.clone(),
                stored_signatures,
                fees.signatures.clone(),
                commitment,
            )
            .await?;
        let (stored, signalled) = tokio::join!(
            treasury.store_proofs(fees.proofs),
            self.clowder.signal_swap_event(
                c_inputs,
                c_outputs,
                fees.signatures,
                commitment,
                c_signatures.clone(),
            ),
        );
        stored?;
        signalled?;
        Ok(c_signatures)
    }

    async fn replay_swap(
        &self,
        inputs: &[cashu::Proof],
        outputs: &[cashu::BlindedMessage],
        commitment: schnorr::Signature,
        now: TStamp,
    ) -> Result<Vec<cashu::BlindSignature>> {
        let Some(executed) = self.repository.swap_load(&commitment).await? else {
            return Err(Error::ResourceNotFound(RNFError::Generic(
                commitment.to_string(),
            )));
        };
        if self.in_settle_window(now) && !matches!(executed.signed, SignatureOwner::Beta) {
            return Err(Error::ServiceUnavailable);
        }
        check_swap_matches_commitment(&executed, inputs, outputs)?;
        self.verify_proofs(inputs).await?;
        let mut signatures = Vec::with_capacity(outputs.len());
        for blind in outputs {
            let signature = self.held_signature(blind).await?.ok_or_else(|| {
                Error::ResourceNotFound(RNFError::Generic(blind.blinded_secret.to_string()))
            })?;
            signatures.push(signature);
        }
        if let Some(fees) = executed.fees {
            self.clowder
                .signal_swap_event(
                    inputs.to_vec(),
                    outputs.to_vec(),
                    fees,
                    commitment,
                    signatures.clone(),
                )
                .await?;
        }
        Ok(signatures)
    }

    async fn generate_fees_premints(
        &self,
        inputs: &[cashu::Proof],
        outputs: &[cashu::BlindedMessage],
    ) -> Result<Vec<cashu::PreMintSecrets>> {
        let unique_kids: HashSet<_> = inputs.iter().map(|proof| proof.keyset_id).collect();
        let mut premints = Vec::with_capacity(unique_kids.len());
        for kid in unique_kids {
            let inputs_amount = inputs
                .iter()
                .filter(|proof| proof.keyset_id == kid)
                .fold(cashu::Amount::ZERO, |acc, proof| acc + proof.amount);
            let outputs_amount = outputs
                .iter()
                .filter(|blind| blind.keyset_id == kid)
                .fold(cashu::Amount::ZERO, |acc, blind| acc + blind.amount);
            if inputs_amount <= outputs_amount {
                continue;
            }
            let keyset = self.keys(kid).await?;
            let c_keyset = core_keys::to_keyset(&keyset, None);
            let premint = cashu::PreMintSecrets::random(
                kid,
                inputs_amount - outputs_amount,
                &cashu::amount::SplitTarget::None,
                &bcr_wdc_utils::keys::to_fee_and_amounts(&c_keyset),
            )?;
            premints.push(premint);
        }
        Ok(premints)
    }

    async fn sign_fees(&self, premints: Vec<cashu::PreMintSecrets>) -> Result<GeneratedFees> {
        let total_len = premints.iter().map(cashu::PreMintSecrets::len).sum();
        let mut generated = GeneratedFees {
            signatures: Vec::with_capacity(total_len),
            proofs: Vec::with_capacity(total_len),
            stored_signatures: Vec::with_capacity(total_len),
        };
        for premint in premints {
            let keyset = self.keys(premint.keyset_id).await?;
            let blinded_messages = premint.blinded_messages();
            let signatures = self.generate_signatures(&blinded_messages).await?;
            generated
                .stored_signatures
                .extend(blinded_messages.iter().zip(signatures.iter()).map(
                    |(blind, signature)| StoredSignature {
                        y: blind.blinded_secret,
                        signature: signature.clone(),
                    },
                ));
            // keeps the DLEQ proofs, the vault needs them to swap these proofs later on
            let c_keyset = core_keys::to_keyset(&keyset, None);
            let mut proofs = Vec::with_capacity(signatures.len());
            for (signature, secret) in signatures.iter().cloned().zip(premint.secrets) {
                proofs.push(signature::unblind_ecash_signature(
                    &c_keyset, secret, signature,
                )?);
            }
            generated.signatures.extend(signatures);
            generated.proofs.extend(proofs);
        }
        Ok(generated)
    }

    pub async fn burn(&self, proofs: Vec<cashu::Proof>) -> Result<Vec<cashu::PublicKey>> {
        let fps: Vec<ProofFingerprint> = wire_attestation::project_to_fingerprints(&proofs)?
            .into_iter()
            .map(ProofFingerprint::from)
            .collect();
        signatures_utils::basic_fingerprints_checks(&fps)?;
        self.verify_fingerprints(&fps).await?;
        self.repository.proofs_insert(proofs).await?;
        Ok(fps.into_iter().map(|fp| fp.y.into()).collect())
    }

    pub async fn reserve(&self, ys: Vec<cashu::PublicKey>, deadline: TStamp) -> Result<()> {
        self.repository.ys_store(ys, deadline).await
    }
}

struct GeneratedFees {
    signatures: Vec<cashu::BlindSignature>,
    proofs: Vec<cashu::Proof>,
    stored_signatures: Vec<StoredSignature>,
}

fn check_swap_matches_commitment(
    committed: &StoredCommitment,
    inputs: &[cashu::Proof],
    outputs: &[cashu::BlindedMessage],
) -> Result<()> {
    let input_fps = wire_attestation::project_to_fingerprints(inputs)?;
    if wire_attestation::fp_digest(&input_fps) != committed.fp_digest {
        return Err(Error::Attestation(
            wire_attestation::AttestationError::DigestMismatch,
        ));
    }
    let output_bs: Vec<cashu::PublicKey> =
        outputs.iter().map(|blind| blind.blinded_secret).collect();
    if !cross_check_commits_swaps(&committed.outputs, &output_bs) {
        return Err(Error::InvalidInput(BRError::Generic(format!(
            "output/committed_outputs mismatch {:?}/{:?}",
            output_bs, committed.outputs,
        ))));
    }
    Ok(())
}

fn cross_check_commits_swaps<T: PartialEq>(committed: &[T], swap: &[T]) -> bool {
    committed.len() == swap.len()
        && committed
            .iter()
            .all(|committed| swap.iter().any(|item| item == committed))
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use bcr_common::core_tests;
    use bcr_wdc_utils::signatures::test_utils as signatures_test;
    use bitcoin::{
        bip32::DerivationPath,
        hashes::{sha256::Hash as Sha256Hash, Hash},
    };

    use super::*;
    use crate::{
        core::clients::{MockClowderClient, MockTreasuryService},
        persistence::inmemory,
    };

    fn seed() -> [u8; 64] {
        bip39::Mnemonic::from_str(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
        )
        .unwrap()
        .to_seed("")
    }

    async fn prepare_swap(
        repository: &inmemory::Repository,
    ) -> (
        ecash::MintKeySet,
        Vec<cashu::Proof>,
        Vec<cashu::BlindedMessage>,
        schnorr::Signature,
        TStamp,
    ) {
        let (mut kinfo, mut keyset) = core_tests::generate_random_ecash_keyset();
        kinfo.input_fee_ppk = 0;
        keyset.input_fee_ppk = 0;
        let entry = keys_utils::to_entry(kinfo, keyset.clone());
        repository.keys_store(entry).await.unwrap();
        let amounts = [cashu::Amount::from(8u64)];
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &amounts);
        let outputs = signatures_test::generate_blinds(keyset.id.into(), &amounts)
            .into_iter()
            .map(|generated| generated.0)
            .map(cashu::BlindedMessage::from)
            .collect::<Vec<_>>();
        let commitment = schnorr::Signature::from_slice(&[17u8; 64]).unwrap();
        let now = time::OffsetDateTime::now_utc();
        let fp_digest = wire_attestation::fp_digest(
            &wire_attestation::project_to_fingerprints(&proofs).unwrap(),
        );
        repository
            .commitment_store(
                proofs.iter().map(|proof| proof.y().unwrap()).collect(),
                outputs.iter().map(|blind| blind.blinded_secret).collect(),
                now + time::Duration::minutes(1),
                bcr_common::core::generate_random_keypair()
                    .public_key()
                    .into(),
                commitment,
                fp_digest,
                SignatureOwner::Alpha,
            )
            .await
            .unwrap();
        (keyset, proofs, outputs, commitment, now)
    }

    fn service(repository: Arc<inmemory::Repository>, clowder: MockClowderClient) -> Service {
        Service {
            repository,
            clowder: Box::new(clowder),
            keygen: KeysFactory::new(&seed(), DerivationPath::default()),
            min_keyset_fees_ppk: AtomicU64::default(),
            max_expiry: time::Duration::hours(1),
            alpha_id: bcr_common::core::generate_random_keypair().public_key(),
            settle_window_deadline: TStamp::UNIX_EPOCH,
        }
    }

    #[tokio::test]
    async fn swap_atomically_persists_proofs_signatures_and_commitment_deletion() {
        let repository = Arc::new(inmemory::Repository::default());
        let (_, c_proofs, c_outputs, commitment, now) = prepare_swap(&repository).await;
        let mut clowder = MockClowderClient::new();
        clowder
            .expect_signal_swap_event()
            .times(1)
            .returning(|_, _, _, _, _| Ok(()));
        let mut treasury = MockTreasuryService::new();
        treasury
            .expect_store_proofs()
            .times(1)
            .returning(|_| Ok(()));
        let service = service(repository.clone(), clowder);
        let proofs = c_proofs
            .iter()
            .cloned()
            .map(|x| ecash::Proof::try_from(x).unwrap())
            .collect::<Vec<_>>();
        let outputs = c_outputs
            .iter()
            .cloned()
            .map(|x| ecash::BlindedMessage::try_from(x).unwrap())
            .collect::<Vec<_>>();
        let signatures = service
            .swap(&treasury, proofs, outputs, commitment, now)
            .await
            .unwrap();

        assert_eq!(signatures.len(), c_outputs.len());
        assert!(repository
            .proofs_contains(c_proofs[0].y().unwrap())
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            repository.signature_load(&c_outputs[0]).await.unwrap(),
            Some(signatures[0].clone())
        );
        assert!(matches!(
            repository.commitment_load(&commitment).await,
            Err(Error::ResourceNotFound(_))
        ));
    }

    #[tokio::test]
    async fn swap_does_not_store_signatures_when_proof_insertion_fails() {
        let repository = Arc::new(inmemory::Repository::default());
        let (_, c_proofs, c_outputs, commitment, now) = prepare_swap(&repository).await;
        repository.proofs_insert(c_proofs.clone()).await.unwrap();
        let mut clowder = MockClowderClient::new();
        clowder.expect_signal_swap_event().times(0);
        let mut treasury = MockTreasuryService::new();
        treasury.expect_store_proofs().times(0);
        let service = service(repository.clone(), clowder);
        let proofs = c_proofs
            .iter()
            .cloned()
            .map(|x| ecash::Proof::try_from(x).unwrap())
            .collect::<Vec<_>>();
        let outputs = c_outputs
            .iter()
            .cloned()
            .map(|x| ecash::BlindedMessage::try_from(x).unwrap())
            .collect::<Vec<_>>();
        let result = service
            .swap(&treasury, proofs, outputs, commitment, now)
            .await;
        assert!(matches!(result, Err(Error::Conflict(_))));

        assert_eq!(
            repository.signature_load(&c_outputs[0]).await.unwrap(),
            None
        );
        assert!(repository.commitment_load(&commitment).await.is_ok());
    }

    #[tokio::test]
    async fn swap_replay_returns_same_signatures() {
        let repository = Arc::new(inmemory::Repository::default());
        let (_, c_proofs, c_outputs, commitment, now) = prepare_swap(&repository).await;
        let mut clowder = MockClowderClient::new();
        clowder
            .expect_signal_swap_event()
            .times(2)
            .returning(|_, _, _, _, _| Ok(()));
        let mut treasury = MockTreasuryService::new();
        treasury
            .expect_store_proofs()
            .times(1)
            .returning(|_| Ok(()));
        let service = service(repository.clone(), clowder);
        let proofs = c_proofs
            .iter()
            .cloned()
            .map(|p| ecash::Proof::try_from(p).unwrap())
            .collect::<Vec<_>>();
        let outputs = c_outputs
            .iter()
            .cloned()
            .map(|b| ecash::BlindedMessage::try_from(b).unwrap())
            .collect::<Vec<_>>();
        let signatures = service
            .swap(&treasury, proofs.clone(), outputs.clone(), commitment, now)
            .await
            .unwrap();

        let later = now + time::Duration::hours(2);
        let replayed = service
            .swap(&treasury, proofs, outputs, commitment, later)
            .await
            .unwrap();

        assert_eq!(replayed, signatures);
    }

    #[tokio::test]
    async fn swap_replay_signals_clowder_again_after_a_failed_signal() {
        let repository = Arc::new(inmemory::Repository::default());
        let (_, c_proofs, c_outputs, commitment, now) = prepare_swap(&repository).await;
        let mut clowder = MockClowderClient::new();
        let mut seq = mockall::Sequence::new();
        clowder
            .expect_signal_swap_event()
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_, _, _, _, _| Err(Error::ServiceUnavailable));
        clowder
            .expect_signal_swap_event()
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_, _, _, _, _| Ok(()));
        let mut treasury = MockTreasuryService::new();
        treasury
            .expect_store_proofs()
            .times(1)
            .returning(|_| Ok(()));
        let service = service(repository.clone(), clowder);
        let proofs = c_proofs
            .iter()
            .cloned()
            .map(|p| ecash::Proof::try_from(p).unwrap())
            .collect::<Vec<_>>();
        let outputs = c_outputs
            .iter()
            .cloned()
            .map(|b| ecash::BlindedMessage::try_from(b).unwrap())
            .collect::<Vec<_>>();
        let failed = service
            .swap(&treasury, proofs.clone(), outputs.clone(), commitment, now)
            .await;
        assert!(failed.is_err());

        let later = now + time::Duration::hours(2);
        let replayed = service
            .swap(&treasury, proofs, outputs, commitment, later)
            .await;

        assert!(replayed.is_ok());
    }

    #[tokio::test]
    async fn swap_replay_with_other_outputs_is_refused() {
        let repository = Arc::new(inmemory::Repository::default());
        let (keyset, c_proofs, c_outputs, commitment, now) = prepare_swap(&repository).await;
        let mut clowder = MockClowderClient::new();
        clowder
            .expect_signal_swap_event()
            .times(1)
            .returning(|_, _, _, _, _| Ok(()));
        let mut treasury = MockTreasuryService::new();
        treasury
            .expect_store_proofs()
            .times(1)
            .returning(|_| Ok(()));
        let service = service(repository.clone(), clowder);
        let proofs = c_proofs
            .iter()
            .cloned()
            .map(|p| ecash::Proof::try_from(p).unwrap())
            .collect::<Vec<_>>();
        let outputs = c_outputs
            .iter()
            .cloned()
            .map(|b| ecash::BlindedMessage::try_from(b).unwrap())
            .collect::<Vec<_>>();
        service
            .swap(&treasury, proofs.clone(), outputs, commitment, now)
            .await
            .unwrap();
        let other_outputs =
            signatures_test::generate_blinds(keyset.id.into(), &[cashu::Amount::from(8u64)])
                .into_iter()
                .map(|generated| generated.0)
                .collect::<Vec<_>>();

        let result = service
            .swap(&treasury, proofs, other_outputs.clone(), commitment, now)
            .await;
        let c_other_outputs = other_outputs
            .iter()
            .cloned()
            .map(cashu::BlindedMessage::from)
            .collect::<Vec<_>>();
        assert!(matches!(result, Err(Error::InvalidInput(_))));
        assert_eq!(
            repository
                .signature_load(&c_other_outputs[0])
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn swap_signals_clowder_when_treasury_fails_after_persisting() {
        let repository = Arc::new(inmemory::Repository::default());
        let (_, c_proofs, c_outputs, commitment, now) = prepare_swap(&repository).await;
        let mut clowder = MockClowderClient::new();
        clowder
            .expect_signal_swap_event()
            .times(1)
            .returning(|_, _, _, _, _| Ok(()));
        let mut treasury = MockTreasuryService::new();
        treasury
            .expect_store_proofs()
            .times(1)
            .returning(|_| Err(Error::ServiceUnavailable));
        let service = service(repository.clone(), clowder);
        let proofs = c_proofs
            .iter()
            .cloned()
            .map(|p| ecash::Proof::try_from(p).unwrap())
            .collect::<Vec<_>>();
        let outputs = c_outputs
            .iter()
            .cloned()
            .map(|b| ecash::BlindedMessage::try_from(b).unwrap())
            .collect::<Vec<_>>();

        let result = service
            .swap(&treasury, proofs, outputs, commitment, now)
            .await;
        assert!(matches!(result, Err(Error::ServiceUnavailable)));

        assert!(repository
            .proofs_contains(c_proofs[0].y().unwrap())
            .await
            .unwrap()
            .is_some());
    }

    async fn prepare_commit(
        repository: &inmemory::Repository,
    ) -> (
        wire_swap::SwapCommitmentRequest,
        Vec<cashu::PublicKey>,
        TStamp,
    ) {
        let (kinfo, keyset) = core_tests::generate_random_ecash_keyset();
        repository
            .keys_store(keys_utils::to_entry(kinfo, keyset.clone()))
            .await
            .unwrap();
        let amounts = [cashu::Amount::from(8u64)];
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &amounts);
        let ys = proofs.iter().map(|proof| proof.y().unwrap()).collect();
        let fps = proofs
            .into_iter()
            .map(|proof| proof.try_into().unwrap())
            .collect();
        let outputs = signatures_test::generate_blinds(keyset.id.into(), &amounts)
            .into_iter()
            .map(|generated| generated.0.into())
            .collect();
        let now = time::OffsetDateTime::now_utc();
        let request = wire_swap::SwapCommitmentRequest {
            inputs: crate::test_utils::attested_fingerprints(fps),
            outputs,
            expiry: (now + time::Duration::minutes(1)).unix_timestamp() as u64,
            wallet_key: bcr_common::core::generate_random_keypair().public_key(),
        };
        (request, ys, now)
    }

    #[tokio::test]
    async fn commit_to_swap_reserves_inputs_before_clowder_signs() {
        let repository = Arc::new(inmemory::Repository::default());
        let (request, ys, now) = prepare_commit(&repository).await;
        let mut clowder = MockClowderClient::new();
        clowder
            .expect_authenticate_attestation()
            .returning(|_, _| Ok(()));
        let reserved = repository.clone();
        let reserved_ys = ys.clone();
        clowder
            .expect_commit_to_swap()
            .times(1)
            .returning(move |_| {
                let contains = futures::executor::block_on(reserved.ys_contains(&reserved_ys));
                assert_eq!(contains.unwrap(), vec![true]);
                Ok((
                    String::new(),
                    schnorr::Signature::from_slice(&[9u8; 64]).unwrap(),
                ))
            });
        let service = service(repository.clone(), clowder);

        service.commit_to_swap(request.clone(), now).await.unwrap();
        let result = service.commit_to_swap(request, now).await;

        assert!(result.is_err());
        assert!(repository.commitment_contains_inputs(&ys).await.unwrap());
    }

    #[tokio::test]
    async fn commit_to_swap_releases_reservation_when_clowder_fails() {
        let repository = Arc::new(inmemory::Repository::default());
        let (request, ys, now) = prepare_commit(&repository).await;
        let mut clowder = MockClowderClient::new();
        clowder
            .expect_authenticate_attestation()
            .returning(|_, _| Ok(()));
        clowder
            .expect_commit_to_swap()
            .times(1)
            .returning(|_| Err(Error::ServiceUnavailable));
        let service = service(repository.clone(), clowder);

        let result = service.commit_to_swap(request, now).await;

        assert!(matches!(result, Err(Error::ServiceUnavailable)));
        assert_eq!(repository.ys_contains(&ys).await.unwrap(), vec![false]);
    }

    #[tokio::test]
    async fn commit_to_swap_keeps_reservation_when_the_commitment_cannot_be_stored() {
        let repository = Arc::new(inmemory::Repository::default());
        let (first, _, now) = prepare_commit(&repository).await;
        let (second, second_ys, _) = prepare_commit(&repository).await;
        let mut clowder = MockClowderClient::new();
        clowder
            .expect_authenticate_attestation()
            .returning(|_, _| Ok(()));
        clowder.expect_commit_to_swap().times(2).returning(|_| {
            Ok((
                String::new(),
                schnorr::Signature::from_slice(&[9u8; 64]).unwrap(),
            ))
        });
        let service = service(repository.clone(), clowder);

        service.commit_to_swap(first, now).await.unwrap();
        let result = service.commit_to_swap(second, now).await;

        assert!(matches!(result, Err(Error::Conflict(_))));
        assert_eq!(
            repository.ys_contains(&second_ys).await.unwrap(),
            vec![true]
        );
    }

    // Expired exchange eCash is burned as issued: no witness, so only the mint signature is checked.
    #[tokio::test]
    async fn sign_blinds_stores_nothing_when_a_blind_is_already_signed() {
        let repository = Arc::new(inmemory::Repository::default());
        let (kinfo, keyset) = core_tests::generate_random_ecash_keyset();
        let entry = keys_utils::to_entry(kinfo, keyset.clone());
        repository.keys_store(entry).await.unwrap();
        let service = service(repository, MockClowderClient::new());
        let amounts = [cashu::Amount::from(8u64), cashu::Amount::from(16u64)];
        let c_blinds = signatures_test::generate_blinds(keyset.id.into(), &amounts)
            .into_iter()
            .map(|generated| generated.0)
            .map(cashu::BlindedMessage::from)
            .collect::<Vec<_>>();
        service.sign_blinds(&c_blinds[1..]).await.unwrap();

        let result = service.sign_blinds(&c_blinds).await;
        assert!(matches!(result, Err(Error::Conflict(_))));
        assert!(service
            .search_signature(&c_blinds[0])
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn burn_accepts_locked_proofs_without_witness() {
        let repository = Arc::new(inmemory::Repository::default());
        let (kinfo, keyset) = core_tests::generate_random_ecash_keyset();
        repository
            .keys_store(keys_utils::to_entry(kinfo, keyset.clone()))
            .await
            .unwrap();
        let locktime = time::OffsetDateTime::now_utc().unix_timestamp() as u64 + 60;
        let wallet = bcr_common::core::generate_random_keypair()
            .public_key()
            .into();
        let mint = bcr_common::core::generate_random_keypair()
            .public_key()
            .into();
        let conditions = bcr_common::core::htlc::exchange_htlc(
            Sha256Hash::hash(b"lock"),
            locktime,
            wallet,
            mint,
        )
        .unwrap();
        let secret = signature::offline_htlc_secret(conditions).unwrap();
        let amount = cashu::Amount::from(8u64);
        let (blinded, r) = cashu::dhke::blind_message(&secret.to_bytes(), None).unwrap();
        let premint = cashu::PreMint {
            secret,
            blinded_message: cashu::BlindedMessage::new(amount, keyset.id.into(), blinded),
            r,
            amount,
        };
        let signed = sign_ecash(&keyset, &premint.blinded_message).unwrap();
        let proof = signature::unblind_ecash_signature(
            &core_keys::to_keyset(&keyset, None),
            premint,
            signed,
        )
        .unwrap();
        assert!(proof.witness.is_none());
        let service = service(repository.clone(), MockClowderClient::new());

        let ys = service.burn(vec![proof.clone()]).await.unwrap();

        assert_eq!(ys, vec![proof.y().unwrap()]);
        assert!(repository
            .proofs_contains(proof.y().unwrap())
            .await
            .unwrap()
            .is_some());
    }
}
