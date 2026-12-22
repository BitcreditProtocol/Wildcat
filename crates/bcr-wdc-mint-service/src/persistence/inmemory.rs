// ----- standard library imports
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard, RwLock},
};
// ----- extra library imports
use async_trait::async_trait;
use bcr_common::{
    cashu,
    client::admin::core::{BRError, RNFError},
    ecash,
};
use bcr_wdc_utils::keys as keys_utils;
use bitcoin::secp256k1::schnorr;
use uuid::Uuid;
// ----- local imports
use crate::{
    ebill,
    error::{Error, Result},
    onchain, persistence, vault, TStamp,
};

// ----- end imports

type Commitment = (
    Vec<cashu::PublicKey>,
    Vec<cashu::PublicKey>,
    TStamp,
    cashu::PublicKey,
    [u8; 32],
    persistence::SignatureOwner,
);

#[derive(Default, Clone)]
pub struct Repository {
    keys: Arc<RwLock<HashMap<cashu::Id, keys_utils::MintKeysEntry>>>,
    signatures: Arc<RwLock<HashMap<cashu::PublicKey, cashu::BlindSignature>>>,
    proofs: Arc<RwLock<HashMap<cashu::PublicKey, cashu::Proof>>>,
    commitments: Arc<Mutex<HashMap<schnorr::Signature, Commitment>>>,
    swaps: Arc<Mutex<HashMap<schnorr::Signature, persistence::StoredCommitment>>>,
    reserved_ys: Arc<RwLock<HashMap<cashu::PublicKey, TStamp>>>,
}

impl Repository {
    fn commitment_contains_inputs_locked(
        locked: &MutexGuard<HashMap<schnorr::Signature, Commitment>>,
        ys: &[cashu::PublicKey],
    ) -> Result<bool> {
        for (inputs, _, _, _, _, _) in locked.values() {
            for y in ys {
                if inputs.contains(y) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn commitment_contains_outputs_locked(
        locked: &MutexGuard<HashMap<schnorr::Signature, Commitment>>,
        secrets: &[cashu::PublicKey],
    ) -> Result<bool> {
        for (_, outputs, _, _, _, _) in locked.values() {
            for secret in secrets {
                if outputs.contains(secret) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

#[async_trait]
impl persistence::Repository for Repository {
    async fn keys_store(&self, entry: keys_utils::MintKeysEntry) -> Result<()> {
        let mut wlocked = self.keys.write().unwrap();
        wlocked.insert(entry.id.into(), entry);
        Ok(())
    }

    async fn keys_info(&self, kid: cashu::Id) -> Result<Option<ecash::MintKeySetInfo>> {
        let rlocked = self.keys.read().unwrap();
        let a = rlocked.get(&kid).cloned().map(From::from);
        Ok(a)
    }

    async fn keys_load(&self, kid: cashu::Id) -> Result<Option<ecash::MintKeySet>> {
        let rlocked = self.keys.read().unwrap();
        let a = rlocked.get(&kid).cloned().map(From::from);
        Ok(a)
    }

    async fn keys_list_info(
        &self,
        unit: Option<ecash::CurrencyUnit>,
        min_expiration_tstamp: Option<u64>,
        max_expiration_tstamp: Option<u64>,
    ) -> Result<Vec<ecash::MintKeySetInfo>> {
        let rlocked = self.keys.read().unwrap();
        let max_exp = max_expiration_tstamp.unwrap_or(u64::MAX);
        let min_exp = min_expiration_tstamp.unwrap_or(u64::MIN);
        let a = rlocked
            .values()
            .filter_map(|entry| {
                if let Some(unit) = unit.clone() {
                    if entry.unit != unit {
                        return None;
                    }
                }
                let exp = entry.final_expiry.unwrap_or_default();
                if exp < min_exp {
                    return None;
                }
                if exp > max_exp {
                    return None;
                }
                let info = ecash::MintKeySetInfo::from(entry.clone());
                Some(info)
            })
            .collect();
        Ok(a)
    }

    async fn keys_infos_for_expiration_date(
        &self,
        expire: u64,
    ) -> Result<Vec<ecash::MintKeySetInfo>> {
        let rlocked = self.keys.read().unwrap();
        let mut infos: Vec<_> = rlocked
            .values()
            .filter_map(|entry| {
                if entry.final_expiry.unwrap_or_default() >= expire {
                    let info = ecash::MintKeySetInfo::from(entry.clone());
                    Some(info)
                } else {
                    None
                }
            })
            .collect();
        infos.sort_by_key(|info| info.final_expiry.unwrap_or_default());
        Ok(infos)
    }

    async fn signatures_store(&self, signatures: Vec<persistence::StoredSignature>) -> Result<()> {
        let mut locked = self.signatures.write().unwrap();
        for stored in &signatures {
            if locked.contains_key(&stored.y) {
                let msg = format!("signature already exists: {}", stored.y);
                return Err(Error::Conflict(msg));
            }
        }
        for stored in signatures {
            locked.insert(stored.y, stored.signature);
        }
        Ok(())
    }

    async fn signature_load(
        &self,
        blind: &cashu::BlindedMessage,
    ) -> Result<Option<cashu::BlindSignature>> {
        let a = self
            .signatures
            .read()
            .unwrap()
            .get(&blind.blinded_secret)
            .cloned();
        Ok(a)
    }

    async fn swap_finalize(
        &self,
        proofs: Vec<cashu::Proof>,
        signatures: Vec<persistence::StoredSignature>,
        fees: Vec<cashu::BlindSignature>,
        commitment: schnorr::Signature,
    ) -> Result<()> {
        const CONFLICT_MSG: &str = "inputs already spent";
        let mut proof_items = Vec::with_capacity(proofs.len());
        let mut proof_ys = HashSet::with_capacity(proofs.len());
        for proof in proofs {
            let y = proof.y()?;
            if !proof_ys.insert(y) {
                return Err(Error::Conflict(String::from(CONFLICT_MSG)));
            }
            proof_items.push((y, proof));
        }
        let mut signature_ys = HashSet::with_capacity(signatures.len());
        for stored in &signatures {
            if !signature_ys.insert(stored.y) {
                let msg = format!("duplicate signature in input: {}", stored.y);
                return Err(Error::Conflict(msg));
            }
        }
        let mut locked_proofs = self.proofs.write().unwrap();
        let mut locked_signatures = self.signatures.write().unwrap();
        let mut locked_commitments = self.commitments.lock().unwrap();
        let Some((inputs, outputs, expiration, _, fp_digest, signed)) =
            locked_commitments.get(&commitment).cloned()
        else {
            return Err(Error::ResourceNotFound(RNFError::Generic(
                commitment.to_string(),
            )));
        };
        let any_proofs_spent = proof_ys.iter().any(|y| locked_proofs.contains_key(y));
        if any_proofs_spent {
            return Err(Error::Conflict(String::from(CONFLICT_MSG)));
        }
        let any_signatures_exist = signature_ys
            .iter()
            .any(|y| locked_signatures.contains_key(y));
        if any_signatures_exist {
            let msg = String::from("a signature already exists");
            return Err(Error::Conflict(msg));
        }
        locked_proofs.extend(proof_items);
        locked_signatures.extend(
            signatures
                .into_iter()
                .map(|stored| (stored.y, stored.signature)),
        );
        locked_commitments.remove(&commitment);
        self.swaps.lock().unwrap().insert(
            commitment,
            persistence::StoredCommitment {
                inputs,
                outputs,
                expiration,
                fp_digest,
                signed,
                fees: Some(fees),
            },
        );
        Ok(())
    }

    async fn swap_load(
        &self,
        commitment: &schnorr::Signature,
    ) -> Result<Option<persistence::StoredCommitment>> {
        Ok(self.swaps.lock().unwrap().get(commitment).cloned())
    }

    async fn proofs_insert(&self, tokens: Vec<cashu::Proof>) -> Result<()> {
        let mut locked = self.proofs.write().unwrap();
        let mut inserted_ys = HashSet::with_capacity(tokens.len());
        for token in &tokens {
            let y = token.y()?;
            if !inserted_ys.insert(y) {
                return Err(Error::Conflict(String::from("duplicate proofs in input")));
            }
            if locked.contains_key(&y) {
                return Err(Error::Conflict(String::from("proofs already spent")));
            }
        }
        for token in tokens {
            let y = token.y()?;
            locked.insert(y, token);
        }
        Ok(())
    }

    async fn proofs_contains(&self, y: cashu::PublicKey) -> Result<Option<cashu::ProofState>> {
        let locked = self.proofs.read().unwrap();
        if locked.get(&y).is_some() {
            let ret_v = cashu::ProofState {
                y,
                state: cashu::State::Spent,
                witness: None,
            };
            return Ok(Some(ret_v));
        }
        Ok(None)
    }

    async fn commitment_store(
        &self,
        mut inputs: Vec<cashu::PublicKey>,
        mut outputs: Vec<cashu::PublicKey>,
        expiration: TStamp,
        wallet_key: cashu::PublicKey,
        signature: schnorr::Signature,
        fp_digest: [u8; 32],
        signed: persistence::SignatureOwner,
    ) -> Result<()> {
        inputs.sort();
        outputs.sort();
        let mut locked = self.commitments.lock().unwrap();
        if locked.contains_key(&signature) {
            return Err(Error::Conflict(format!(
                "commitment already exists: {signature}"
            )));
        }
        if Self::commitment_contains_inputs_locked(&locked, &inputs)? {
            return Err(Error::Conflict(String::from("inputs already used")));
        }
        if Self::commitment_contains_outputs_locked(&locked, &outputs)? {
            return Err(Error::Conflict(String::from("outputs already used")));
        }
        locked.insert(
            signature,
            (inputs, outputs, expiration, wallet_key, fp_digest, signed),
        );
        Ok(())
    }

    async fn commitment_load(
        &self,
        signature: &schnorr::Signature,
    ) -> Result<persistence::StoredCommitment> {
        let locked = self.commitments.lock().unwrap();
        let comm = locked
            .get(signature)
            .ok_or(Error::ResourceNotFound(RNFError::Generic(
                signature.to_string(),
            )))?
            .clone();
        Ok(persistence::StoredCommitment {
            inputs: comm.0.clone(),
            outputs: comm.1.clone(),
            expiration: comm.2,
            fp_digest: comm.4,
            signed: comm.5,
            fees: None,
        })
    }

    async fn commitment_contains_inputs(&self, ys: &[cashu::PublicKey]) -> Result<bool> {
        let locked = self.commitments.lock().unwrap();
        Self::commitment_contains_inputs_locked(&locked, ys)
    }

    async fn commitment_contains_outputs(&self, secrets: &[cashu::PublicKey]) -> Result<bool> {
        let locked = self.commitments.lock().unwrap();
        Self::commitment_contains_outputs_locked(&locked, secrets)
    }

    async fn commitment_delete(&self, commitment: schnorr::Signature) -> Result<()> {
        let mut locked = self.commitments.lock().unwrap();
        locked.remove(&commitment);
        Ok(())
    }

    async fn commitment_clean_expired(&self, now: TStamp) -> Result<()> {
        let mut locked = self.commitments.lock().unwrap();
        locked.retain(|_, (_, _, expiration, _, _, _)| *expiration >= now);
        Ok(())
    }

    async fn ys_store(&self, inputs: Vec<cashu::PublicKey>, deadline: TStamp) -> Result<()> {
        let duplicate_check = inputs.iter().collect::<HashSet<_>>();
        if duplicate_check.len() != inputs.len() {
            let err_msg = String::from("ys already reserved");
            return Err(Error::Conflict(err_msg));
        }
        let mut locked = self.reserved_ys.write().unwrap();
        for input in &inputs {
            if locked.contains_key(input) {
                let err_msg = String::from("ys already reserved");
                return Err(Error::Conflict(err_msg));
            }
        }
        for input in inputs {
            locked.insert(input, deadline);
        }
        Ok(())
    }

    async fn ys_release(&self, inputs: Vec<cashu::PublicKey>, deadline: TStamp) -> Result<()> {
        let mut locked = self.reserved_ys.write().unwrap();
        for input in &inputs {
            if locked.get(input) == Some(&deadline) {
                locked.remove(input);
            }
        }
        Ok(())
    }

    async fn ys_contains(&self, inputs: &[cashu::PublicKey]) -> Result<Vec<bool>> {
        let locked = self.reserved_ys.read().unwrap();
        let results: Vec<bool> = inputs.iter().map(|y| locked.contains_key(y)).collect();
        Ok(results)
    }

    async fn ys_clean_expired(&self, now: TStamp) -> Result<()> {
        let mut locked = self.reserved_ys.write().unwrap();
        locked.retain(|_, deadline| *deadline >= now);
        Ok(())
    }
}

#[allow(dead_code)]
#[derive(Clone, Default, Debug)]
pub struct VaultMap {
    proofs: Arc<Mutex<HashMap<cashu::PublicKey, cashu::Proof>>>,
}

#[async_trait]
impl vault::Repository for VaultMap {
    async fn store_proofs(&self, proofs: Vec<cashu::Proof>) -> Result<()> {
        let mut locked = self.proofs.lock().unwrap();
        for proof in proofs {
            let y = proof.y()?;
            locked.insert(y, proof);
        }
        Ok(())
    }

    async fn load_proofs(&self, ys: Vec<cashu::PublicKey>) -> Result<Vec<cashu::Proof>> {
        let locked = self.proofs.lock().unwrap();
        Ok(ys
            .into_iter()
            .filter_map(|y| locked.get(&y).cloned())
            .collect())
    }

    async fn list_ys(&self) -> Result<Vec<cashu::PublicKey>> {
        let locked = self.proofs.lock().unwrap();
        Ok(locked.keys().cloned().collect())
    }

    async fn delete_proofs(&self, ys: &[cashu::PublicKey]) -> Result<()> {
        let mut locked = self.proofs.lock().unwrap();
        for y in ys {
            locked.remove(y);
        }
        Ok(())
    }
}

#[allow(dead_code)]
type MintOperationsReferences = (
    HashMap<uuid::Uuid, ebill::MintOperation>,
    HashMap<cashu::Id, Vec<uuid::Uuid>>,
);

#[allow(dead_code)]
#[derive(Default, Debug, Clone)]
pub struct EbillMintOpMap {
    mintops: Arc<RwLock<MintOperationsReferences>>,
}
#[async_trait]
impl ebill::Repository for EbillMintOpMap {
    async fn mint_store(&self, mint_op: ebill::MintOperation) -> Result<()> {
        let mut wlocked = self.mintops.write().unwrap();
        let (cs, cs_kid) = &mut *wlocked;
        if cs.contains_key(&mint_op.uid) {
            return Err(Error::Conflict(format!("mint_op {}", mint_op.uid)));
        }
        if cs.values().any(|op| op.bill_id == mint_op.bill_id) {
            return Err(Error::Conflict(format!(
                "mint_op for bill {}",
                mint_op.bill_id
            )));
        }
        let uid = mint_op.uid;
        let kid = mint_op.kid;
        cs.insert(mint_op.uid, mint_op);
        cs_kid
            .entry(kid)
            .and_modify(|conds| conds.push(uid))
            .or_insert(vec![uid]);
        Ok(())
    }
    async fn mint_load(&self, uid: Uuid) -> Result<ebill::MintOperation> {
        let rlocked = self.mintops.read().unwrap();
        let (cs, _) = &*rlocked;
        let op = cs
            .get(&uid)
            .ok_or(Error::ResourceNotFound(RNFError::Generic(uid.to_string())))?;
        Ok(op.clone())
    }
    async fn mint_lookup_by_bill(
        &self,
        bill_id: bcr_common::core::BillId,
    ) -> Result<Option<ebill::MintOperation>> {
        let rlocked = self.mintops.read().unwrap();
        let (cs, _) = &*rlocked;
        Ok(cs.values().find(|op| op.bill_id == bill_id).cloned())
    }
    async fn mint_list(&self, kid: cashu::Id) -> Result<Vec<ebill::MintOperation>> {
        let rlocked = self.mintops.read().unwrap();
        let (cs, cs_kid) = &*rlocked;
        let empty = Vec::default();
        let uids = cs_kid.get(&kid).unwrap_or(&empty);
        let mut a = Vec::with_capacity(uids.len());
        for uid in uids {
            if let Some(condition) = cs.get(uid) {
                a.push(condition.clone())
            }
        }
        Ok(a)
    }
    async fn mint_update_field(&self, uid: uuid::Uuid, old: u64, new: u64) -> Result<()> {
        let mut wlocked = self.mintops.write().unwrap();
        let (cs, _) = &mut *wlocked;
        let operation = cs.get_mut(&uid).ok_or(Error::Internal(format!(
            "MintOperation internal uuid does not exist {uid}"
        )))?;
        if operation.minted != old {
            return Err(Error::Internal(format!(
                "MintOperation internal minted value changed {} != {}",
                operation.minted, old
            )));
        }
        operation.minted = new;
        Ok(())
    }
}

#[derive(Default, Debug)]
struct OnChainOps {
    mintops: HashMap<Uuid, onchain::MintOperation>,
    meltops: HashMap<Uuid, onchain::MeltOperation>,
    denied: HashMap<Uuid, onchain::DeniedMeltOperation>,
}

impl OnChainOps {
    fn mark_expired(&mut self, now: TStamp) {
        for op in self.mintops.values_mut() {
            if op.expiry < now && !matches!(op.status, onchain::MintStatus::Expired) {
                op.status = onchain::MintStatus::Expired;
            }
        }
        for op in self.meltops.values_mut() {
            if op.expiry < now && !matches!(op.status, onchain::MeltStatus::Expired) {
                op.status = onchain::MeltStatus::Expired;
            }
        }
    }
}

#[derive(Default, Debug, Clone)]
pub struct OnChainMap {
    ops: Arc<Mutex<OnChainOps>>,
}

impl OnChainMap {
    fn lock(&self) -> MutexGuard<'_, OnChainOps> {
        self.ops.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[async_trait]
impl onchain::Repository for OnChainMap {
    async fn store_mintop(&self, op: onchain::MintOperation) -> Result<()> {
        let mut locked = self.lock();
        if locked.mintops.contains_key(&op.qid) {
            return Err(Error::InvalidInput(BRError::Generic(format!(
                "mintop already exists {}",
                op.qid
            ))));
        }
        locked.mintops.insert(op.qid, op);
        Ok(())
    }

    async fn load_mintop(&self, qid: Uuid) -> Result<onchain::MintOperation> {
        self.lock()
            .mintops
            .get(&qid)
            .cloned()
            .ok_or(Error::ResourceNotFound(RNFError::Generic(qid.to_string())))
    }

    async fn update_mintop_status(&self, qid: Uuid, status: onchain::MintStatus) -> Result<()> {
        if matches!(status, onchain::MintStatus::Pending { .. }) {
            return Err(Error::InvalidInput(BRError::Generic(format!(
                "Cannot update mintop {qid} to Pending status"
            ))));
        }
        let mut locked = self.lock();
        let op = locked
            .mintops
            .get_mut(&qid)
            .ok_or(Error::ResourceNotFound(RNFError::Generic(qid.to_string())))?;
        op.status = status;
        Ok(())
    }

    async fn list_pending_mintops(&self, now: TStamp) -> Result<Vec<Uuid>> {
        let mut locked = self.lock();
        locked.mark_expired(now);
        let pendings = locked
            .mintops
            .values()
            .filter(|op| matches!(op.status, onchain::MintStatus::Pending { .. }))
            .map(|op| op.qid)
            .collect();
        Ok(pendings)
    }

    async fn store_meltop(&self, op: onchain::MeltOperation, now: TStamp) -> Result<()> {
        let mut locked = self.lock();
        locked.mark_expired(now);
        if locked.meltops.contains_key(&op.qid) {
            return Err(Error::InvalidInput(BRError::Generic(String::from(
                "meltop: inputs already locked in",
            ))));
        }
        locked.meltops.insert(op.qid, op);
        Ok(())
    }

    async fn load_meltop(&self, qid: Uuid) -> Result<onchain::MeltOperation> {
        self.lock()
            .meltops
            .get(&qid)
            .cloned()
            .ok_or(Error::ResourceNotFound(RNFError::Generic(qid.to_string())))
    }

    async fn update_meltop_status(&self, qid: Uuid, status: onchain::MeltStatus) -> Result<()> {
        if matches!(status, onchain::MeltStatus::Pending) {
            return Err(Error::InvalidInput(BRError::Generic(format!(
                "Cannot update meltop {qid} to Pending status"
            ))));
        }
        let mut locked = self.lock();
        let op = locked
            .meltops
            .get_mut(&qid)
            .ok_or(Error::ResourceNotFound(RNFError::Generic(qid.to_string())))?;
        op.status = status;
        Ok(())
    }

    async fn list_pending_meltops(&self, now: TStamp) -> Result<Vec<Uuid>> {
        let mut locked = self.lock();
        locked.mark_expired(now);
        let pendings = locked
            .meltops
            .values()
            .filter(|op| matches!(op.status, onchain::MeltStatus::Pending))
            .map(|op| op.qid)
            .collect();
        Ok(pendings)
    }

    async fn store_denied_meltop(&self, op: onchain::DeniedMeltOperation) -> Result<()> {
        let mut locked = self.lock();
        if locked.denied.contains_key(&op.qid) {
            return Err(Error::InvalidInput(BRError::Generic(format!(
                "denied meltop already exists {}",
                op.qid
            ))));
        }
        locked.denied.insert(op.qid, op);
        Ok(())
    }

    async fn list_denied_meltops(&self) -> Result<Vec<onchain::DeniedMeltOperation>> {
        Ok(self.lock().denied.values().cloned().collect())
    }

    async fn delete_denied_meltop(&self, qid: Uuid) -> Result<()> {
        self.lock()
            .denied
            .remove(&qid)
            .map(|_| ())
            .ok_or(Error::ResourceNotFound(RNFError::Generic(qid.to_string())))
    }
}
