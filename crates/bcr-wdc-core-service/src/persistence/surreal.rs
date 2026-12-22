// ----- standard library imports
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    str::FromStr,
};
// ----- extra library imports
use anyhow::anyhow;
use async_trait::async_trait;
use bcr_common::{
    cashu::{self, nut01::MintKeyPair},
    client::admin::core::RNFError,
    ecash,
};
use bcr_wdc_utils::{keys as keys_utils, surreal};
use bitcoin::{
    bip32::DerivationPath,
    secp256k1::{self, schnorr},
};
use surrealdb::{
    engine::any::Any, error::Db as SurrealDBError, Error as SurrealError, RecordId,
    Result as SurrealResult, Surreal,
};
// ----- local imports
use crate::{
    error::{Error, Result},
    persistence, TStamp,
};

// ----- end imports

fn cpk_to_record_id(main_table: &str, pk: cashu::PublicKey) -> RecordId {
    RecordId::from_table_key(main_table, pk.to_string())
}

const KEYS_TABLE: &str = "keys";
const SIGNATURES_TABLE: &str = "signatures";
const PROOFS_TABLE: &str = "proofs";
const COMMITMENTS_TABLE: &str = "commitments";
const SWAPS_TABLE: &str = "swaps";
const RESERVED_YS_TABLE: &str = "reserved_ys";
const MIGRATIONS_TABLE: &str = "migrations";

#[derive(Debug, Clone)]
pub struct Repository {
    db: Surreal<Any>,
}

impl Repository {
    pub async fn new(repository: surreal::DBConnConfig) -> SurrealResult<Self> {
        Ok(Self {
            db: connect_surreal(repository).await?,
        })
    }

    #[cfg(test)]
    pub(in crate::persistence) fn from_db(db: Surreal<Any>) -> Self {
        Self { db }
    }

    async fn count_rows(&self, table: &'static str) -> SurrealResult<usize> {
        #[derive(serde::Deserialize)]
        struct Count {
            count: usize,
        }
        let count: Option<Count> = self
            .db
            .query("SELECT count() FROM type::table($table) GROUP ALL")
            .bind(("table", table))
            .await?
            .take(0)?;
        Ok(count.map_or(0, |c| c.count))
    }
}

async fn connect_surreal(cfg: surreal::DBConnConfig) -> SurrealResult<Surreal<Any>> {
    let db_connection = Surreal::<Any>::init();
    db_connection.connect(cfg.connection).await?;
    db_connection.use_ns(cfg.namespace).await?;
    db_connection.use_db(cfg.database).await?;
    Ok(db_connection)
}

#[async_trait]
impl persistence::Repository for Repository {
    async fn keys_store(&self, entry: keys_utils::MintKeysEntry) -> Result<()> {
        self.ensure_writable().await?;
        let rid = RecordId::from_table_key(KEYS_TABLE, entry.id.to_string());
        let dbentry = convert_to_keysdbentry(entry, KEYS_TABLE);
        let _resp: Option<KeysDBEntry> = self
            .db
            .insert(rid)
            .content(dbentry)
            .await
            .map_err(|e| Error::KeysRepository(anyhow!(e)))?;
        Ok(())
    }

    async fn keys_info(&self, kid: cashu::Id) -> Result<Option<ecash::MintKeySetInfo>> {
        let rid = RecordId::from_table_key(KEYS_TABLE, kid.to_string());
        let info: Option<KeysInfoDBEntry> = self
            .db
            .query("SELECT VALUE info FROM $rid")
            .bind(("rid", rid))
            .await
            .map_err(|e| Error::KeysRepository(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::KeysRepository(anyhow!(e)))?;
        let info = info.map(ecash::MintKeySetInfo::from);
        Ok(info)
    }

    async fn keys_load(&self, kid: cashu::Id) -> Result<Option<ecash::MintKeySet>> {
        let rid = RecordId::from_table_key(KEYS_TABLE, kid.to_string());
        let entry: Option<KeysDBEntry> = self
            .db
            .select(rid)
            .await
            .map_err(|e| Error::KeysRepository(anyhow!(e)))?;
        let keyset = entry
            .map(keys_utils::MintKeysEntry::from)
            .map(ecash::MintKeySet::from);
        Ok(keyset)
    }

    async fn keys_list_info(
        &self,
        unit: Option<ecash::CurrencyUnit>,
        min_exp_tstamp: Option<u64>,
        max_exp_tstamp: Option<u64>,
    ) -> Result<Vec<ecash::MintKeySetInfo>> {
        let mut statement = String::from("SELECT VALUE info FROM type::table($table)");
        let mut joiner = "WHERE";
        if unit.is_some() {
            statement.push_str(&format!(" {joiner} info.unit = $unit"));
            joiner = "AND";
        }
        if min_exp_tstamp.is_some() {
            statement.push_str(&format!(" {joiner} info.final_expiry >= $min"));
            joiner = "AND";
        }
        if max_exp_tstamp.is_some() {
            statement.push_str(&format!(" {joiner} info.final_expiry <= $max"));
        }
        let infos: Vec<KeysInfoDBEntry> = self
            .db
            .query(statement)
            .bind(("table", KEYS_TABLE))
            .bind(("unit", unit.map(|u| u.to_string())))
            .bind(("min", min_exp_tstamp))
            .bind(("max", max_exp_tstamp))
            .await
            .map_err(|e| Error::KeysRepository(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::KeysRepository(anyhow!(e)))?;
        let infos = infos.into_iter().map(ecash::MintKeySetInfo::from).collect();
        Ok(infos)
    }

    async fn keys_infos_for_expiration_date(
        &self,
        expire: u64,
    ) -> Result<Vec<ecash::MintKeySetInfo>> {
        let infos: Vec<KeysInfoDBEntry> = self
            .db
            // WARNING: https://github.com/surrealdb/surrealdb/issues/6405
            // .query("SELECT info FROM type::table($table) WHERE info.final_expiry > $tstamp ORDER BY info.final_expiry ASC")
            .query("SELECT VALUE info FROM type::table($table) WHERE info.final_expiry >= $expire")
            .bind(("table", KEYS_TABLE))
            .bind(("expire", expire))
            .await
            .map_err(|e| Error::KeysRepository(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::KeysRepository(anyhow!(e)))?;
        let infos = infos.into_iter().map(ecash::MintKeySetInfo::from).collect();
        Ok(infos)
    }

    async fn signature_store(
        &self,
        y: cashu::PublicKey,
        signature: cashu::BlindSignature,
    ) -> Result<()> {
        self.ensure_writable().await?;
        Repository::signature_store(self, y, signature).await
    }

    async fn signature_load(
        &self,
        blind: &cashu::BlindedMessage,
    ) -> Result<Option<cashu::BlindSignature>> {
        Repository::signature_load(self, blind).await
    }

    async fn swap_finalize(
        &self,
        proofs: Vec<cashu::Proof>,
        signatures: Vec<persistence::StoredSignature>,
        fees: Vec<cashu::BlindSignature>,
        commitment: schnorr::Signature,
    ) -> Result<()> {
        self.ensure_writable().await?;
        const CONFLICT_MSG: &str = "duplicate proofs or signatures";
        let commitment_rid = RecordId::from_table_key(COMMITMENTS_TABLE, commitment.to_string());
        let existing_commitment: Option<CommitmentDBEntry> = self
            .db
            .select(commitment_rid.clone())
            .await
            .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        let Some(mut swap_entry) = existing_commitment else {
            return Err(Error::ResourceNotFound(RNFError::Generic(
                commitment.to_string(),
            )));
        };
        swap_entry.id = RecordId::from_table_key(SWAPS_TABLE, commitment.to_string());
        swap_entry.fees = Some(fees);
        let mut proof_entries = Vec::with_capacity(proofs.len());
        let mut proof_ys = HashSet::with_capacity(proofs.len());
        for proof in proofs {
            let y = proof.y()?;
            if !proof_ys.insert(y) {
                return Err(Error::Conflict(String::from(CONFLICT_MSG)));
            }
            proof_entries.push(convert_to_db(proof, PROOFS_TABLE)?);
        }
        let mut signature_entries = Vec::with_capacity(signatures.len());
        let mut signature_ys = HashSet::with_capacity(signatures.len());
        for stored in signatures {
            if !signature_ys.insert(stored.y) {
                let error_msg = format!("signature already exists: {}", stored.y);
                return Err(Error::Conflict(error_msg));
            }
            let rid = cpk_to_record_id(SIGNATURES_TABLE, stored.y);
            signature_entries.push(convert_to_entry(rid, stored.signature));
        }
        let res = self
            .db
            .query(
                "
                BEGIN;
                    IF !array::is_empty($proofs) { INSERT $proofs };
                    IF !array::is_empty($signatures) { INSERT $signatures };
                    INSERT IGNORE $swap;
                    DELETE $commitment;
                COMMIT;
                ",
            )
            .bind(("proofs", proof_entries))
            .bind(("signatures", signature_entries))
            .bind(("swap", swap_entry))
            .bind(("commitment", commitment_rid))
            .await;
        if let Err(SurrealError::Db(SurrealDBError::RecordExists { .. })) = res {
            return Err(Error::Conflict(String::from(CONFLICT_MSG)));
        }
        if let Err(e) = res {
            return Err(Error::ProofRepository(anyhow!(e)));
        }
        let ress = res.unwrap().check();
        if let Err(SurrealError::Db(SurrealDBError::RecordExists { .. })) = ress {
            return Err(Error::Conflict(String::from(CONFLICT_MSG)));
        }
        if let Err(e) = ress {
            return Err(Error::ProofRepository(anyhow!(e)));
        }
        Ok(())
    }

    async fn swap_load(
        &self,
        commitment: &schnorr::Signature,
    ) -> Result<Option<persistence::StoredCommitment>> {
        let rid = RecordId::from_table_key(SWAPS_TABLE, commitment.to_string());
        let entry: Option<CommitmentDBEntry> = self
            .db
            .select(rid)
            .await
            .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        Ok(entry.map(|entry| persistence::StoredCommitment {
            inputs: entry.inputs,
            outputs: entry.outputs,
            expiration: entry.expiration,
            fp_digest: entry.fp_digest,
            signed: entry.signed.into(),
            fees: entry.fees,
        }))
    }

    async fn proofs_insert(&self, tokens: Vec<cashu::Proof>) -> Result<()> {
        self.ensure_writable().await?;
        let mut entries: Vec<ProofDBEntry> = Vec::with_capacity(tokens.len());
        for tk in tokens {
            let db_entry = convert_to_db(tk, PROOFS_TABLE)?;
            entries.push(db_entry);
        }
        let _: Vec<ProofDBEntry> =
            self.db
                .insert(())
                .content(entries)
                .await
                .map_err(|e| match e {
                    surrealdb::Error::Db(surrealdb::error::Db::RecordExists { .. }) => {
                        Error::Conflict(String::from("proofs already spent"))
                    }
                    _ => Error::ProofRepository(anyhow!(e)),
                })?;
        Ok(())
    }

    async fn proofs_remove(&self, tokens: &[cashu::PublicKey]) -> Result<()> {
        self.ensure_writable().await?;
        for tk in tokens {
            let rid = cpk_to_record_id(PROOFS_TABLE, *tk);
            let _p: Option<cashu::Proof> = self
                .db
                .delete(rid)
                .await
                .map_err(|e| Error::ProofRepository(anyhow!(e)))?;
        }
        Ok(())
    }

    async fn proofs_contains(&self, y: cashu::PublicKey) -> Result<Option<cashu::ProofState>> {
        let rid = cpk_to_record_id(PROOFS_TABLE, y);
        let res: Option<ProofDBEntry> = self
            .db
            .select(rid)
            .await
            .map_err(|e| Error::ProofRepository(anyhow!(e)))?;
        if res.is_some() {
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
        inputs: Vec<cashu::PublicKey>,
        outputs: Vec<cashu::PublicKey>,
        expiration: TStamp,
        wallet_key: cashu::PublicKey,
        commitment: schnorr::Signature,
        fp_digest: [u8; 32],
        signed: persistence::SignatureOwner,
    ) -> Result<()> {
        self.ensure_writable().await?;
        Repository::commitment_store(
            self, inputs, outputs, expiration, wallet_key, commitment, fp_digest, signed,
        )
        .await
    }

    async fn commitment_load(
        &self,
        signature: &schnorr::Signature,
    ) -> Result<persistence::StoredCommitment> {
        Repository::commitment_load(self, signature).await
    }

    async fn commitment_contains_inputs(&self, inputs: &[cashu::PublicKey]) -> Result<bool> {
        Repository::commitment_contains_inputs(self, inputs).await
    }

    async fn commitment_contains_outputs(&self, outputs: &[cashu::PublicKey]) -> Result<bool> {
        Repository::commitment_contains_outputs(self, outputs).await
    }

    async fn commitment_delete(&self, commitment: schnorr::Signature) -> Result<()> {
        self.ensure_writable().await?;
        Repository::commitment_delete(self, commitment).await
    }

    async fn commitment_clean_expired(&self, now: TStamp) -> Result<()> {
        self.ensure_writable().await?;
        Repository::commitment_clean_expired(self, now).await
    }

    async fn ys_store(&self, inputs: Vec<cashu::PublicKey>, deadline: TStamp) -> Result<()> {
        self.ensure_writable().await?;
        Repository::ys_store(self, inputs, deadline).await
    }

    async fn ys_release(&self, inputs: Vec<cashu::PublicKey>, deadline: TStamp) -> Result<()> {
        self.ensure_writable().await?;
        Repository::ys_release(self, inputs, deadline).await
    }

    async fn ys_contains(&self, inputs: &[cashu::PublicKey]) -> Result<Vec<bool>> {
        Repository::ys_contains(self, inputs).await
    }

    async fn ys_clean_expired(&self, now: TStamp) -> Result<()> {
        self.ensure_writable().await?;
        Repository::ys_clean_expired(self, now).await
    }
}

//////////////////////////////////////////////////////////////////////// Keys DB
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct KeysInfoDBEntry {
    kid: cashu::Id,
    unit: cashu::CurrencyUnit,
    active: bool,
    valid_from: u64,
    derivation_path: DerivationPath,
    derivation_path_index: Option<u32>,
    denominations: Vec<u64>,
    input_fee_ppk: u64,
    final_expiry: Option<u64>,
}
impl std::convert::From<KeysInfoDBEntry> for ecash::MintKeySetInfo {
    fn from(info: KeysInfoDBEntry) -> Self {
        Self {
            id: info.kid.into(),
            unit: info.unit.try_into().expect("sat converts without errors"),
            active: info.active,
            valid_from: info.valid_from,
            derivation_path: info.derivation_path,
            derivation_path_index: info.derivation_path_index,
            input_fee_ppk: info.input_fee_ppk,
            final_expiry: info.final_expiry,
            amounts: info.denominations,
        }
    }
}
impl std::convert::From<keys_utils::MintKeysEntry> for KeysInfoDBEntry {
    fn from(entry: keys_utils::MintKeysEntry) -> Self {
        Self {
            kid: entry.id.into(),
            unit: entry.unit.into(),
            active: entry.active,
            valid_from: entry.valid_from,
            derivation_path: entry.derivation_path,
            derivation_path_index: entry.derivation_path_index,
            input_fee_ppk: entry.input_fee_ppk,
            final_expiry: entry.final_expiry,
            denominations: entry.amounts,
        }
    }
}
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct KeysDBEntry {
    id: RecordId,
    info: KeysInfoDBEntry,
    keys: HashMap<String, MintKeyPair>,
}

fn convert_to_keysdbentry(entry: keys_utils::MintKeysEntry, table: &str) -> KeysDBEntry {
    let id = RecordId::from_table_key(table, entry.id.to_string());
    let mut serialized_keys = HashMap::new();
    let mut keys = entry.keys.clone();
    while let Some((amount, keypair)) = keys.pop_last() {
        // surrealDB does not accept map with keys of type anything but Strings
        // so we need to serialize the keys to strings...
        let keypair = MintKeyPair::from_secret_key(cashu::SecretKey::from(keypair));
        serialized_keys.insert(amount.to_string(), keypair);
    }
    KeysDBEntry {
        id,
        info: KeysInfoDBEntry::from(entry),
        keys: serialized_keys,
    }
}
impl std::convert::From<KeysDBEntry> for keys_utils::MintKeysEntry {
    fn from(dbk: KeysDBEntry) -> Self {
        let KeysDBEntry { info, keys, id: _ } = dbk;
        let info = ecash::MintKeySetInfo::from(info);
        let mut keysmap: BTreeMap<u64, secp256k1::SecretKey> = BTreeMap::default();
        for (val, keypair) in keys.into_iter() {
            // ... and parse them back to the original type
            let uval = val.parse::<u64>().expect("Failed to parse amount");
            keysmap.insert(uval, *keypair.secret_key);
        }
        Self {
            id: info.id,
            unit: info.unit,
            active: info.active,
            valid_from: info.valid_from,
            derivation_path: info.derivation_path,
            derivation_path_index: info.derivation_path_index,
            amounts: info.amounts,
            input_fee_ppk: info.input_fee_ppk,
            final_expiry: info.final_expiry,
            keys: keysmap,
        }
    }
}

impl Repository {
    pub async fn dump_keys(&self) -> Result<Vec<keys_utils::MintKeysEntry>> {
        let entries: Vec<KeysDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table)")
            .bind(("table", KEYS_TABLE))
            .await
            .map_err(|e| Error::KeysRepository(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::KeysRepository(anyhow!(e)))?;
        Ok(entries
            .into_iter()
            .map(keys_utils::MintKeysEntry::from)
            .collect())
    }
}

////////////////////////////////////////////////////////////////// Signatures DB
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct SignatureDBEntry {
    pub id: RecordId,
    pub amount: cashu::Amount,
    pub keyset_id: cashu::Id,
    pub c: cashu::PublicKey,
    pub dleq: Option<cashu::BlindSignatureDleq>,
}
fn convert_to_entry(rid: RecordId, sig: cashu::BlindSignature) -> SignatureDBEntry {
    SignatureDBEntry {
        id: rid,
        amount: sig.amount,
        keyset_id: sig.keyset_id,
        c: sig.c,
        dleq: sig.dleq,
    }
}
impl std::convert::From<SignatureDBEntry> for cashu::BlindSignature {
    fn from(entry: SignatureDBEntry) -> Self {
        Self {
            amount: entry.amount,
            keyset_id: entry.keyset_id,
            c: entry.c,
            dleq: entry.dleq,
        }
    }
}

impl Repository {
    pub async fn count_signatures(&self) -> Result<usize> {
        self.count_rows(SIGNATURES_TABLE)
            .await
            .map_err(|e| Error::SignaturesRepository(anyhow!(e)))
    }
    pub async fn dump_signatures(
        &self,
        start: usize,
        limit: usize,
    ) -> Result<Vec<(cashu::PublicKey, cashu::BlindSignature)>> {
        let entries: Vec<SignatureDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table) ORDER BY id LIMIT $limit START $start")
            .bind(("table", SIGNATURES_TABLE))
            .bind(("limit", limit))
            .bind(("start", start))
            .await
            .map_err(|e| Error::SignaturesRepository(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::SignaturesRepository(anyhow!(e)))?;
        let result = entries
            .into_iter()
            .map(|entry| {
                let y = cashu::PublicKey::from_str(&entry.id.key().to_string())
                    .expect("RecordKey is y");
                (y, cashu::BlindSignature::from(entry))
            })
            .collect::<Vec<(cashu::PublicKey, cashu::BlindSignature)>>();
        Ok(result)
    }
    async fn signature_store(
        &self,
        y: cashu::PublicKey,
        signature: cashu::BlindSignature,
    ) -> Result<()> {
        let rid = cpk_to_record_id(SIGNATURES_TABLE, y);
        let entry = convert_to_entry(rid.clone(), signature);
        let r: SurrealResult<Option<SignatureDBEntry>> = self.db.insert(rid).content(entry).await;
        match r {
            Err(SurrealError::Db(SurrealDBError::RecordExists { .. })) => {
                Err(Error::Conflict(format!("signature already exists: {y}")))
            }
            Err(e) => Err(Error::SignaturesRepository(anyhow!(e))),
            Ok(..) => Ok(()),
        }
    }
    async fn signature_load(
        &self,
        blind: &cashu::BlindedMessage,
    ) -> Result<Option<cashu::BlindSignature>> {
        let rid = cpk_to_record_id(SIGNATURES_TABLE, blind.blinded_secret);
        let entry: Option<SignatureDBEntry> = self
            .db
            .select(rid)
            .await
            .map_err(|e| Error::SignaturesRepository(anyhow!(e)))?;
        Ok(entry.map(cashu::BlindSignature::from))
    }
}

////////////////////////////////////////////////////////////////////// Proofs DB
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ProofDBEntry {
    pub id: RecordId,
    pub kid: cashu::Id,
    pub secret: cashu::secret::Secret,
    pub c: cashu::PublicKey,
    pub witness: Option<cashu::Witness>,
}
fn convert_to_db(proof: cashu::Proof, table: &str) -> Result<ProofDBEntry> {
    let rid = cpk_to_record_id(table, proof.y()?);
    let dbentry = ProofDBEntry {
        id: rid,
        kid: proof.keyset_id,
        secret: proof.secret,
        c: proof.c,
        witness: proof.witness,
    };
    Ok(dbentry)
}

impl Repository {
    pub async fn count_proofs(&self) -> Result<usize> {
        self.count_rows(PROOFS_TABLE)
            .await
            .map_err(|e| Error::ProofRepository(anyhow!(e)))
    }
    pub async fn dump_proofs(&self, start: usize, limit: usize) -> Result<Vec<ProofDBEntry>> {
        let entries: Vec<ProofDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table) ORDER BY id LIMIT $limit START $start")
            .bind(("table", PROOFS_TABLE))
            .bind(("limit", limit))
            .bind(("start", start))
            .await
            .map_err(|e| Error::ProofRepository(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::ProofRepository(anyhow!(e)))?;
        Ok(entries)
    }
}

////////////////////////////////////////////////////////////////////// Commitments DB
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum SignatureOwner {
    Unsigned,
    Alpha,
    Beta,
}
impl std::convert::From<persistence::SignatureOwner> for SignatureOwner {
    fn from(owner: persistence::SignatureOwner) -> Self {
        match owner {
            persistence::SignatureOwner::Unsigned => SignatureOwner::Unsigned,
            persistence::SignatureOwner::Alpha => SignatureOwner::Alpha,
            persistence::SignatureOwner::Beta => SignatureOwner::Beta,
        }
    }
}
impl std::convert::From<SignatureOwner> for persistence::SignatureOwner {
    fn from(owner: SignatureOwner) -> Self {
        match owner {
            SignatureOwner::Unsigned => persistence::SignatureOwner::Unsigned,
            SignatureOwner::Alpha => persistence::SignatureOwner::Alpha,
            SignatureOwner::Beta => persistence::SignatureOwner::Beta,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct CommitmentDBEntry {
    id: RecordId,
    inputs: Vec<cashu::PublicKey>,
    outputs: Vec<cashu::PublicKey>,
    #[serde(with = "time::serde::rfc3339")]
    expiration: TStamp,
    wallet_key: cashu::PublicKey,
    fp_digest: [u8; 32],
    signed: SignatureOwner,
    #[serde(default)]
    fees: Option<Vec<cashu::BlindSignature>>,
}

/// A whole `commitments` row, as needed to re-insert it into another repository.
///
/// `CommitmentDBEntry` is private and keeps the commitment signature in the record
/// key, while `persistence::StoredCommitment` drops `wallet_key`. Migration needs
/// both, hence this type.
#[derive(Debug, Clone)]
pub struct DumpedCommitment {
    pub signature: schnorr::Signature,
    pub inputs: Vec<cashu::PublicKey>,
    pub outputs: Vec<cashu::PublicKey>,
    pub expiration: TStamp,
    pub wallet_key: cashu::PublicKey,
    pub fp_digest: [u8; 32],
    pub signed: persistence::SignatureOwner,
}

impl Repository {
    pub async fn count_commitments(&self) -> Result<usize> {
        self.count_rows(COMMITMENTS_TABLE)
            .await
            .map_err(|e| Error::CommitmentRepository(anyhow!(e)))
    }
    pub async fn dump_commitments(
        &self,
        start: usize,
        limit: usize,
    ) -> Result<Vec<DumpedCommitment>> {
        let entries: Vec<CommitmentDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table) ORDER BY id LIMIT $limit START $start")
            .bind(("table", COMMITMENTS_TABLE))
            .bind(("limit", limit))
            .bind(("start", start))
            .await
            .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        entries
            .into_iter()
            .map(|entry| {
                let signature = schnorr::Signature::from_str(&entry.id.key().to_string())
                    .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
                Ok(DumpedCommitment {
                    signature,
                    inputs: entry.inputs,
                    outputs: entry.outputs,
                    expiration: entry.expiration,
                    wallet_key: entry.wallet_key,
                    fp_digest: entry.fp_digest,
                    signed: entry.signed.into(),
                })
            })
            .collect()
    }

    async fn commitment_clean_expired(&self, now: TStamp) -> Result<()> {
        self.db
            .query("DELETE FROM type::table($table) WHERE expiration < $now")
            .bind(("table", COMMITMENTS_TABLE))
            .bind(("now", bcr_wdc_utils::surreal::tstamp_param(now)))
            .await
            .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        Ok(())
    }

    async fn commitment_contains_inputs(&self, ys: &[cashu::PublicKey]) -> Result<bool> {
        let commitment: Option<CommitmentDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table) WHERE array::is_empty(array::intersect(inputs, $ys)) = false LIMIT 1")
            .bind(("table", COMMITMENTS_TABLE))
            .bind(("ys", ys.to_vec()))
            .await
            .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        Ok(commitment.is_some())
    }

    async fn commitment_contains_outputs(&self, secrets: &[cashu::PublicKey]) -> Result<bool> {
        let commitment: Option<CommitmentDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table) WHERE array::is_empty(array::intersect(outputs, $secrets)) = false LIMIT 1")
            .bind(("table", COMMITMENTS_TABLE))
            .bind(("secrets", secrets.to_vec()))
            .await
            .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        Ok(commitment.is_some())
    }

    async fn commitment_store(
        &self,
        inputs: Vec<cashu::PublicKey>,
        outputs: Vec<cashu::PublicKey>,
        expiration: TStamp,
        wallet_key: cashu::PublicKey,
        signature: schnorr::Signature,
        fp_digest: [u8; 32],
        signed: persistence::SignatureOwner,
    ) -> Result<()> {
        let rid = RecordId::from_table_key(COMMITMENTS_TABLE, signature.to_string());
        let existing: Option<CommitmentDBEntry> = self
            .db
            .select(rid.clone())
            .await
            .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        if existing.is_some() {
            return Err(Error::Conflict(format!(
                "commitment already exists: {signature}"
            )));
        }
        let newentry = CommitmentDBEntry {
            id: rid,
            inputs,
            outputs,
            expiration,
            wallet_key,
            fp_digest,
            signed: signed.into(),
            fees: None,
        };
        let mut query = self
            .db
            .query(
                "
    BEGIN;
        LET $no_inputs = array::is_empty(
            SELECT inputs
            FROM type::table($table)
            WHERE !array::is_empty(array::intersect(inputs, $inputs))
        );
        LET $no_outputs = array::is_empty(
            SELECT outputs
            FROM type::table($table)
            WHERE !array::is_empty(array::intersect(outputs, $outputs))
        );
        IF $no_inputs && $no_outputs {
            INSERT $content
        };
        SELECT * FROM $newrid;
    COMMIT
            ",
            )
            .bind(("table", COMMITMENTS_TABLE))
            .bind(("inputs", newentry.inputs.clone()))
            .bind(("outputs", newentry.outputs.clone()))
            .bind(("newrid", newentry.id.clone()))
            .bind(("content", newentry))
            .await
            .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        let inserted: Option<CommitmentDBEntry> = query
            .take(query.num_statements() - 1)
            .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        if inserted.is_none() {
            Err(Error::Conflict(String::from(
                "commitment with same inputs or outputs already exists",
            )))
        } else {
            Ok(())
        }
    }

    async fn commitment_load(
        &self,
        signature: &schnorr::Signature,
    ) -> Result<persistence::StoredCommitment> {
        let rid = RecordId::from_table_key(COMMITMENTS_TABLE, signature.to_string());
        let commitment_entry: CommitmentDBEntry = self
            .db
            .select(rid.clone())
            .await
            .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?
            .ok_or(Error::ResourceNotFound(RNFError::Generic(rid.to_string())))?;
        Ok(persistence::StoredCommitment {
            inputs: commitment_entry.inputs,
            outputs: commitment_entry.outputs,
            expiration: commitment_entry.expiration,
            fp_digest: commitment_entry.fp_digest,
            signed: commitment_entry.signed.into(),
            fees: None,
        })
    }

    async fn commitment_delete(&self, commitment: schnorr::Signature) -> Result<()> {
        let rid = RecordId::from_table_key(COMMITMENTS_TABLE, commitment.to_string());
        let _: Option<CommitmentDBEntry> = self
            .db
            .delete(rid)
            .await
            .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        Ok(())
    }
}

////////////////////////////////////////////////////////////////////////// Reserved Ys DB
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct ReservedYsDBEntry {
    id: RecordId,
    #[serde(with = "time::serde::rfc3339")]
    deadline: TStamp,
}

impl Repository {
    pub async fn count_reserved_ys(&self) -> Result<usize> {
        self.count_rows(RESERVED_YS_TABLE)
            .await
            .map_err(|e| Error::ReservedYsRepository(anyhow!(e)))
    }
    pub async fn dump_reserved_ys(
        &self,
        start: usize,
        limit: usize,
    ) -> Result<Vec<(cashu::PublicKey, TStamp)>> {
        let entries: Vec<ReservedYsDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table) ORDER BY id LIMIT $limit START $start")
            .bind(("table", RESERVED_YS_TABLE))
            .bind(("limit", limit))
            .bind(("start", start))
            .await
            .map_err(|e| Error::ReservedYsRepository(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::ReservedYsRepository(anyhow!(e)))?;
        entries
            .into_iter()
            .map(|entry| {
                let y = cashu::PublicKey::from_str(&entry.id.key().to_string())
                    .map_err(|e| Error::ReservedYsRepository(anyhow!(e)))?;
                Ok((y, entry.deadline))
            })
            .collect()
    }

    async fn ys_store(&self, inputs: Vec<cashu::PublicKey>, deadline: TStamp) -> Result<()> {
        let mut entries = Vec::with_capacity(inputs.len());
        for y in inputs {
            let rid = cpk_to_record_id(RESERVED_YS_TABLE, y);
            let entry = ReservedYsDBEntry { id: rid, deadline };
            entries.push(entry);
        }
        let _: Vec<ReservedYsDBEntry> = self
            .db
            .insert(RESERVED_YS_TABLE)
            .content(entries)
            .await
            .map_err(|e| match e {
                surrealdb::Error::Db(surrealdb::error::Db::RecordExists { .. }) => {
                    Error::Conflict(String::from("ys already reserved"))
                }
                _ => Error::ReservedYsRepository(anyhow!(e)),
            })?;
        Ok(())
    }

    async fn ys_release(&self, inputs: Vec<cashu::PublicKey>, deadline: TStamp) -> Result<()> {
        let rids: Vec<RecordId> = inputs
            .iter()
            .map(|y| cpk_to_record_id(RESERVED_YS_TABLE, *y))
            .collect();
        self.db
            .query("DELETE FROM type::table($table) WHERE id IN $rids AND deadline = $deadline")
            .bind(("table", RESERVED_YS_TABLE))
            .bind(("rids", rids))
            .bind(("deadline", bcr_wdc_utils::surreal::tstamp_param(deadline)))
            .await
            .map_err(|e| Error::ReservedYsRepository(anyhow!(e)))?;
        Ok(())
    }

    async fn ys_contains(&self, inputs: &[cashu::PublicKey]) -> Result<Vec<bool>> {
        let rids: Vec<RecordId> = inputs
            .iter()
            .map(|y| cpk_to_record_id(RESERVED_YS_TABLE, *y))
            .collect();
        let reserved: Vec<RecordId> = self
            .db
            .query("SELECT VALUE id FROM type::table($table) WHERE id IN $rids")
            .bind(("table", RESERVED_YS_TABLE))
            .bind(("rids", rids.clone()))
            .await
            .map_err(|e| Error::ReservedYsRepository(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::ReservedYsRepository(anyhow!(e)))?;
        let reserved_set: HashSet<RecordId> = reserved.into_iter().collect();
        let mut result = Vec::with_capacity(inputs.len());
        for rid in rids {
            result.push(reserved_set.contains(&rid));
        }
        Ok(result)
    }

    async fn ys_clean_expired(&self, now: TStamp) -> Result<()> {
        self.db
            .query("DELETE FROM type::table($table) WHERE deadline < $now")
            .bind(("table", RESERVED_YS_TABLE))
            .bind(("now", bcr_wdc_utils::surreal::tstamp_param(now)))
            .await
            .map_err(|e| Error::ReservedYsRepository(anyhow!(e)))?;
        Ok(())
    }
}

////////////////////////////////////////////////////////////////////////// Migrations DB
/// The whole core DB is migrated to PostgreSQL at once: a single record marks it.
const MIGRATION_KEY: &str = "core";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct MigrationDBEntry {
    id: RecordId,
    #[serde(with = "time::serde::rfc3339")]
    migrated_at: TStamp,
}

impl Repository {
    pub async fn is_migrated(&self) -> Result<bool> {
        let rid = RecordId::from_table_key(MIGRATIONS_TABLE, MIGRATION_KEY);
        let entry: Option<MigrationDBEntry> = self
            .db
            .select(rid)
            .await
            .map_err(|e| Error::Internal(format!("migrations repository: {e}")))?;
        Ok(entry.is_some())
    }

    pub async fn mark_migrated(&self) -> Result<()> {
        let rid = RecordId::from_table_key(MIGRATIONS_TABLE, MIGRATION_KEY);
        let entry = MigrationDBEntry {
            id: rid.clone(),
            migrated_at: time::OffsetDateTime::now_utc(),
        };
        let _: Option<MigrationDBEntry> = self
            .db
            .upsert(rid)
            .content(entry)
            .await
            .map_err(|e| Error::Internal(format!("migrations repository: {e}")))?;
        Ok(())
    }

    /// Refuses writes once the DB is migrated to PostgreSQL, so a service
    /// still pointing at SurrealDB cannot diverge from the migrated data.
    async fn ensure_writable(&self) -> Result<()> {
        if self.is_migrated().await? {
            tracing::error!("write refused: core DB already migrated to PostgreSQL");
            return Err(Error::ServiceUnavailable);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // inherent methods shadow the trait ones, which hold the write guard
    use crate::persistence::Repository as Repo;

    async fn init_db() -> Repository {
        let sdb = Surreal::<Any>::init();
        sdb.connect("mem://").await.unwrap();
        sdb.use_ns("test").await.unwrap();
        sdb.use_db("test").await.unwrap();
        Repository::from_db(sdb)
    }

    #[tokio::test]
    async fn mark_migrated_sets_marker() {
        let db = init_db().await;
        assert!(!db.is_migrated().await.unwrap());
        db.mark_migrated().await.unwrap();
        assert!(db.is_migrated().await.unwrap());
        // marking again is harmless
        db.mark_migrated().await.unwrap();
        assert!(db.is_migrated().await.unwrap());
    }

    #[tokio::test]
    async fn dump_signatures_in_batches() {
        let db = init_db().await;
        assert_eq!(db.count_signatures().await.unwrap(), 0);
        let (_, keyset) = bcr_common::core_tests::generate_random_ecash_keyset();
        let mut expected = HashSet::new();
        for _ in 0..7 {
            let kp = bcr_common::core::generate_random_keypair();
            let y = cashu::PublicKey::from(kp.public_key());
            let signature = cashu::BlindSignature {
                amount: cashu::Amount::from(1),
                keyset_id: keyset.id.into(),
                c: y,
                dleq: None,
            };
            Repo::signature_store(&db, y, signature).await.unwrap();
            expected.insert(y);
        }
        assert_eq!(db.count_signatures().await.unwrap(), 7);
        let mut dumped = HashSet::new();
        let mut sizes = Vec::new();
        let mut start = 0;
        loop {
            let batch = db.dump_signatures(start, 3).await.unwrap();
            sizes.push(batch.len());
            start += batch.len();
            dumped.extend(batch.into_iter().map(|(y, _)| y));
            if sizes.last() < Some(&3) {
                break;
            }
        }
        assert_eq!(sizes, vec![3, 3, 1]);
        assert_eq!(dumped, expected);
    }

    #[tokio::test]
    async fn writes_refused_once_migrated() {
        let db = init_db().await;
        let y = cashu::PublicKey::from(bcr_common::core::generate_random_keypair().public_key());
        let deadline = time::OffsetDateTime::now_utc() + time::Duration::hours(1);
        Repo::ys_store(&db, vec![y], deadline).await.unwrap();
        db.mark_migrated().await.unwrap();
        let y2 = cashu::PublicKey::from(bcr_common::core::generate_random_keypair().public_key());
        let res = Repo::ys_store(&db, vec![y2], deadline).await;
        assert!(matches!(res, Err(Error::ServiceUnavailable)));
        let res = Repo::ys_clean_expired(&db, deadline).await;
        assert!(matches!(res, Err(Error::ServiceUnavailable)));
        // reads still work
        assert_eq!(
            Repo::ys_contains(&db, &[y, y2]).await.unwrap(),
            vec![true, false]
        );
    }
}
