// ----- standard library imports
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Deref,
    str::FromStr,
};
// ----- extra library imports
use anyhow::anyhow;
use async_trait::async_trait;
use bcr_common::{
    cashu,
    client::admin::core::{BRError, RNFError},
    core::BillId,
    ecash,
};
use bcr_wdc_utils::keys as keys_utils;
use bitcoin::{
    bip32::DerivationPath,
    secp256k1::{self as secp, schnorr},
};
use sqlx::types::Json;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row};
use strum::IntoDiscriminant;
use uuid::Uuid;
// ----- local imports
use crate::{
    ebill,
    error::{Error, Result},
    onchain, persistence, vault, TStamp,
};

// ----- end imports

// ///////////////////////////////////////////////////////////////////////// Versioned blob for keysets

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "version", content = "data")]
enum KeysetBlob {
    V1(KeysetBlobV1),
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct KeysetBlobV1 {
    valid_from: u64,
    derivation_path: DerivationPath,
    derivation_path_index: Option<u32>,
    amounts: Vec<u64>,
    input_fee_ppk: u64,
    // amount (as String, to be a JSON object key) -> secret key; the public key is derived on load
    keys: HashMap<String, secp::SecretKey>,
}

#[derive(sqlx::FromRow)]
struct KeysetRow {
    kid: String,
    unit: String,
    active: bool,
    final_expiry: Option<i64>,
    blob: Json<KeysetBlob>,
}

fn keyset_to_row(entry: keys_utils::MintKeysEntry) -> Result<KeysetRow> {
    let final_expiry = entry
        .final_expiry
        .map(i64::try_from)
        .transpose()
        .map_err(|e| Error::KeysRepository(anyhow!(e)))?;
    let jsonable_keys = entry
        .keys
        .iter()
        .map(|(k, v)| (k.to_string(), *v))
        .collect::<HashMap<String, secp::SecretKey>>();
    let blob = KeysetBlob::V1(KeysetBlobV1 {
        valid_from: entry.valid_from,
        derivation_path: entry.derivation_path,
        derivation_path_index: entry.derivation_path_index,
        amounts: entry.amounts,
        input_fee_ppk: entry.input_fee_ppk,
        keys: jsonable_keys,
    });
    Ok(KeysetRow {
        kid: entry.id.to_string(),
        unit: entry.unit.to_string(),
        active: entry.active,
        final_expiry,
        blob: Json(blob),
    })
}

fn keyset_from_row(row: KeysetRow) -> Result<keys_utils::MintKeysEntry> {
    let kid = ecash::Id::from_str(&row.kid).map_err(|e| Error::KeysRepository(anyhow!(e)))?;
    let unit =
        ecash::CurrencyUnit::from_str(&row.unit).map_err(|e| Error::KeysRepository(anyhow!(e)))?;
    let final_expiry = row
        .final_expiry
        .map(u64::try_from)
        .transpose()
        .map_err(|e| Error::KeysRepository(anyhow!(e)))?;
    let KeysetBlob::V1(blob) = row.blob.0;
    let keys = blob
        .keys
        .into_iter()
        .map(|(k, v)| {
            let key = u64::from_str(&k).map_err(|e| Error::KeysRepository(anyhow!(e)))?;
            Ok((key, v))
        })
        .collect::<Result<BTreeMap<u64, secp::SecretKey>>>()?;
    let entry = keys_utils::MintKeysEntry {
        id: kid,
        unit,
        active: row.active,
        valid_from: blob.valid_from,
        derivation_path: blob.derivation_path,
        derivation_path_index: blob.derivation_path_index,
        amounts: blob.amounts,
        input_fee_ppk: blob.input_fee_ppk,
        final_expiry,
        keys,
    };
    Ok(entry)
}

// ///////////////////////////////////////////////////////////////////////// Versioned blob for signatures

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "version", content = "data")]
enum SignatureBlob {
    V1(ecash::BlindSignature),
}

// ///////////////////////////////////////////////////////////////////////// Versioned blob for proofs

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "version", content = "data")]
enum ProofBlob {
    V0 {
        kid: ecash::Id,
        witness: Option<cashu::Witness>,
        c: secp::PublicKey,
        secret: String,
    },
    V1(ecash::Proof),
}

// ///////////////////////////////////////////////////////////////////////// Versioned blob for commitments

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "version", content = "data")]
enum CommitmentBlob {
    V1(CommitmentBlobV1),
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct CommitmentBlobV1 {
    wallet_key: secp::PublicKey,
    fp_digest: [u8; 32],
    signed: persistence::SignatureOwner,
}

// ///////////////////////////////////////////////////////////////////////// Versioned blob for swaps

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "version", content = "data")]
enum SwapBlob {
    V1(SwapBlobV1),
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct SwapBlobV1 {
    commitment: CommitmentBlob,
    #[serde(with = "time::serde::rfc3339")]
    expiration: TStamp,
    inputs: Vec<String>,
    outputs: Vec<String>,
    #[serde(default)]
    fees: Option<Vec<cashu::BlindSignature>>,
}

#[derive(sqlx::FromRow)]
struct CommitmentRow {
    signature: String,
    expiration: TStamp,
    blob: Json<CommitmentBlob>,
}

fn commitment_to_row(
    expiration: TStamp,
    wallet_key: cashu::PublicKey,
    signature: schnorr::Signature,
    fp_digest: [u8; 32],
    signed: persistence::SignatureOwner,
) -> CommitmentRow {
    CommitmentRow {
        signature: signature.to_string(),
        expiration,
        blob: Json(CommitmentBlob::V1(CommitmentBlobV1 {
            wallet_key: *wallet_key,
            fp_digest,
            signed,
        })),
    }
}

fn commitment_from_row(
    row: CommitmentRow,
    inputs: Vec<cashu::PublicKey>,
    outputs: Vec<cashu::PublicKey>,
) -> Result<persistence::StoredCommitment> {
    let CommitmentBlob::V1(blob) = row.blob.0;
    Ok(persistence::StoredCommitment {
        inputs,
        outputs,
        expiration: row.expiration,
        fp_digest: blob.fp_digest,
        signed: blob.signed,
        fees: None,
    })
}

fn parse_commitment_public_keys(keys: Vec<String>) -> Result<Vec<cashu::PublicKey>> {
    keys.into_iter()
        .map(|key| {
            secp::PublicKey::from_str(&key)
                .map(cashu::PublicKey::from)
                .map_err(|e| Error::CommitmentRepository(anyhow!(e)))
        })
        .collect()
}

///////////////////////////////////////////////////////////////////////// Repository
#[derive(Debug, Clone)]
pub struct Repository {
    pool: PgPool,
}

/// loads a commitment row together with its input and output ys
async fn commitment_parts(
    conn: &mut PgConnection,
    signature: &str,
) -> Result<Option<(CommitmentRow, Vec<String>, Vec<String>)>> {
    let row = sqlx::query_as!(
        CommitmentRow,
        r#"
        SELECT signature, expiration, blob as "blob: Json<CommitmentBlob>"
        FROM core_commitments
        WHERE signature = $1
        "#,
        signature
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
    let Some(row) = row else {
        return Ok(None);
    };
    let input_keys = sqlx::query_scalar!(
        r#"
        SELECT y
        FROM core_proofs
        WHERE signature = $1
        "#,
        signature
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
    let output_keys = sqlx::query_scalar!(
        r#"
        SELECT y
        FROM core_commitment_outputs
        WHERE signature = $1
        "#,
        signature
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
    Ok(Some((row, input_keys, output_keys)))
}

impl Repository {
    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Wraps the unversioned swap blobs written by core-service into `SwapBlob::V1`.
    /// Returns the number of migrated swaps.
    pub async fn migrate_legacy_swaps(&self) -> Result<usize> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        let rows = sqlx::query!(
            r#"
            SELECT signature, blob as "blob: Json<SwapBlobV1>"
            FROM core_swaps
            WHERE NOT (blob ? 'version')
            "#
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        let migrated = rows.len();
        for row in rows {
            let blob = serde_json::to_value(SwapBlob::V1(row.blob.0))
                .map_err(|e| Error::CommitmentRepository(anyhow!("swap {}: {e}", row.signature)))?;
            sqlx::query!(
                "UPDATE core_swaps SET blob = $2 WHERE signature = $1",
                row.signature,
                blob
            )
            .execute(&mut *tx)
            .await
            .map_err(|e| Error::CommitmentRepository(anyhow!("swap {}: {e}", row.signature)))?;
        }
        tx.commit()
            .await
            .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        Ok(migrated)
    }
}

#[async_trait]
impl persistence::Repository for Repository {
    async fn keys_store(&self, entry: keys_utils::MintKeysEntry) -> Result<()> {
        let row = keyset_to_row(entry)?;
        let kid = row.kid.clone();
        let json_blob =
            serde_json::to_value(&row.blob).map_err(|e| Error::KeysRepository(anyhow!(e)))?;
        let result = sqlx::query!(
            r#"
            INSERT INTO core_keys (kid, unit, active, final_expiry, blob)
            VALUES ($1, $2, $3, $4, $5)
            ON CONFLICT (kid) DO NOTHING
            RETURNING kid
            "#,
            row.kid,
            row.unit,
            row.active,
            row.final_expiry,
            json_blob,
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| Error::KeysRepository(anyhow!(e)))?;
        if result.is_none() {
            return Err(Error::Conflict(format!("keyset already exists: {kid}")));
        }
        Ok(())
    }

    async fn keys_info(&self, kid: cashu::Id) -> Result<Option<ecash::MintKeySetInfo>> {
        let row = sqlx::query_as!(
            KeysetRow,
            r#"
            SELECT kid, unit, active, final_expiry, blob as "blob: Json<KeysetBlob>"
            FROM core_keys
            WHERE kid = $1
            "#,
            kid.to_string()
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| Error::KeysRepository(anyhow!(e)))?;
        let info = row.map(keyset_from_row).transpose()?.map(From::from);
        Ok(info)
    }

    async fn keys_load(&self, kid: cashu::Id) -> Result<Option<ecash::MintKeySet>> {
        let row = sqlx::query_as!(
            KeysetRow,
            r#"
            SELECT kid, unit, active, final_expiry, blob as "blob: Json<KeysetBlob>"
            FROM core_keys
            WHERE kid = $1
            "#,
            kid.to_string()
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| Error::KeysRepository(anyhow!(e)))?;
        let set = row.map(keyset_from_row).transpose()?.map(From::from);
        Ok(set)
    }

    async fn keys_list_info(
        &self,
        unit: Option<ecash::CurrencyUnit>,
        min_expiration_tstamp: Option<u64>,
        max_expiration_tstamp: Option<u64>,
    ) -> Result<Vec<ecash::MintKeySetInfo>> {
        let min_expiration_tstamp = min_expiration_tstamp
            .map(i64::try_from)
            .transpose()
            .map_err(|e| Error::KeysRepository(anyhow!(e)))?;
        let max_expiration_tstamp = max_expiration_tstamp
            .map(i64::try_from)
            .transpose()
            .map_err(|e| Error::KeysRepository(anyhow!(e)))?;
        let mut qb: QueryBuilder<'_, Postgres> =
            QueryBuilder::new("SELECT kid, unit, active, final_expiry, blob FROM core_keys");
        let any_filter =
            unit.is_some() || min_expiration_tstamp.is_some() || max_expiration_tstamp.is_some();
        if any_filter {
            qb.push(" WHERE ");
            let mut separated = qb.separated(" AND ");
            if let Some(unit) = unit {
                separated
                    .push("unit = ")
                    .push_bind_unseparated(unit.to_string());
            }
            if let Some(min_expiration_tstamp) = min_expiration_tstamp {
                separated
                    .push("final_expiry >= ")
                    .push_bind_unseparated(min_expiration_tstamp);
            }
            if let Some(max_expiration_tstamp) = max_expiration_tstamp {
                separated
                    .push("final_expiry <= ")
                    .push_bind_unseparated(max_expiration_tstamp);
            }
        }
        let rows = qb
            .build_query_as::<KeysetRow>()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| Error::KeysRepository(anyhow!(e)))?;
        let infos = rows
            .into_iter()
            .map(keyset_from_row)
            .collect::<Result<Vec<keys_utils::MintKeysEntry>>>()?
            .into_iter()
            .map(ecash::MintKeySetInfo::from)
            .collect();
        Ok(infos)
    }

    async fn keys_infos_for_expiration_date(
        &self,
        expire: u64,
    ) -> Result<Vec<ecash::MintKeySetInfo>> {
        let expire = i64::try_from(expire).map_err(|e| Error::KeysRepository(anyhow!(e)))?;
        let rows = sqlx::query_as!(
            KeysetRow,
            r#"
            SELECT kid, unit, active, final_expiry, blob as "blob: Json<KeysetBlob>"
            FROM core_keys
            WHERE final_expiry >= $1
            ORDER BY final_expiry ASC
            "#,
            expire
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| Error::KeysRepository(anyhow!(e)))?;
        let infos = rows
            .into_iter()
            .map(keyset_from_row)
            .collect::<Result<Vec<keys_utils::MintKeysEntry>>>()?
            .into_iter()
            .map(ecash::MintKeySetInfo::from)
            .collect();
        Ok(infos)
    }
    async fn signatures_store(&self, signatures: Vec<persistence::StoredSignature>) -> Result<()> {
        let mut signature_ys = Vec::with_capacity(signatures.len());
        let mut signature_blobs = Vec::with_capacity(signatures.len());
        for stored in signatures {
            let y = stored.y.to_string();
            let blob = serde_json::to_value(SignatureBlob::V1(stored.signature.into()))
                .map_err(|e| Error::SignaturesRepository(anyhow!(e)))?;
            signature_ys.push(y);
            signature_blobs.push(blob);
        }
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| Error::SignaturesRepository(anyhow!(e)))?;
        if !signature_ys.is_empty() {
            let result = sqlx::query!(
                r#"
                INSERT INTO core_signatures (y, blob)
                SELECT * FROM UNNEST($1::text[], $2::jsonb[])
                ON CONFLICT (y) DO NOTHING
                "#,
                &signature_ys,
                &signature_blobs
            )
            .execute(&mut *tx)
            .await
            .map_err(|e| Error::SignaturesRepository(anyhow!(e)))?;
            if result.rows_affected() != signature_ys.len() as u64 {
                tx.rollback()
                    .await
                    .map_err(|e| Error::SignaturesRepository(anyhow!(e)))?;
                return Err(Error::Conflict(String::from(
                    "one or more signatures already exist",
                )));
            }
        }
        tx.commit()
            .await
            .map_err(|e| Error::SignaturesRepository(anyhow!(e)))?;
        Ok(())
    }

    async fn signature_load(
        &self,
        blind: &cashu::BlindedMessage,
    ) -> Result<Option<cashu::BlindSignature>> {
        let result = sqlx::query!(
            r#"
            SELECT blob as "blob: Json<SignatureBlob>"
            FROM core_signatures
            WHERE y = $1
            "#,
            blind.blinded_secret.to_string()
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| Error::SignaturesRepository(anyhow!(e)))?;
        let Some(row) = result else {
            return Ok(None);
        };
        match row.blob.0 {
            SignatureBlob::V1(signature) => Ok(Some(signature.into())),
        }
    }

    async fn swap_finalize(
        &self,
        c_proofs: Vec<cashu::Proof>,
        signatures: Vec<persistence::StoredSignature>,
        fees: Vec<cashu::BlindSignature>,
        commitment: schnorr::Signature,
    ) -> Result<()> {
        let mut proof_ys = Vec::with_capacity(c_proofs.len());
        let mut proof_blobs = Vec::with_capacity(c_proofs.len());
        for c_proof in c_proofs {
            let y = c_proof
                .y()
                .map_err(|e| Error::ProofRepository(anyhow!(e)))?
                .to_string();
            let proof =
                ecash::Proof::try_from(c_proof).map_err(|e| Error::ProofRepository(anyhow!(e)))?;
            let blob = serde_json::to_value(ProofBlob::V1(proof))
                .map_err(|e| Error::ProofRepository(anyhow!(e)))?;
            proof_ys.push(y);
            proof_blobs.push(blob);
        }
        let mut signature_ys = Vec::with_capacity(signatures.len());
        let mut signature_blobs = Vec::with_capacity(signatures.len());
        for stored in signatures {
            let y = stored.y.to_string();
            let blob = serde_json::to_value(SignatureBlob::V1(stored.signature.into()))
                .map_err(|e| Error::SignaturesRepository(anyhow!(e)))?;
            signature_ys.push(y);
            signature_blobs.push(blob);
        }
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| Error::ProofRepository(anyhow!(e)))?;
        // must run before the inputs are overwritten and the commitment is deleted
        let signature = commitment.to_string();
        let Some((row, inputs, outputs)) = commitment_parts(&mut tx, &signature).await? else {
            tx.rollback()
                .await
                .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
            return Err(Error::ResourceNotFound(RNFError::Generic(signature)));
        };
        let swap_blob = serde_json::to_value(SwapBlob::V1(SwapBlobV1 {
            commitment: row.blob.0,
            expiration: row.expiration,
            inputs,
            outputs,
            fees: Some(fees),
        }))
        .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        sqlx::query!(
            r#"
            INSERT INTO core_swaps (signature, blob)
            VALUES ($1, $2)
            ON CONFLICT (signature) DO NOTHING
            "#,
            signature,
            swap_blob
        )
        .execute(&mut *tx)
        .await
        .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        if !proof_ys.is_empty() {
            let result = sqlx::query!(
                r#"
                INSERT INTO core_proofs (y, blob)
                SELECT * FROM UNNEST($1::text[], $2::jsonb[])
                ON CONFLICT (y)
                DO UPDATE
                SET signature = NULL, deadline = NULL, blob = EXCLUDED.blob
                WHERE core_proofs.blob IS NULL
                "#,
                &proof_ys,
                &proof_blobs
            )
            .execute(&mut *tx)
            .await
            .map_err(|e| Error::ProofRepository(anyhow!(e)))?;
            if result.rows_affected() != proof_ys.len() as u64 {
                tx.rollback()
                    .await
                    .map_err(|e| Error::ProofRepository(anyhow!(e)))?;
                return Err(Error::Conflict(String::from("proofs already spent")));
            }
        }
        if !signature_ys.is_empty() {
            let result = sqlx::query!(
                r#"
                INSERT INTO core_signatures (y, blob)
                SELECT * FROM UNNEST($1::text[], $2::jsonb[])
                ON CONFLICT (y) DO NOTHING
                "#,
                &signature_ys,
                &signature_blobs
            )
            .execute(&mut *tx)
            .await
            .map_err(|e| Error::SignaturesRepository(anyhow!(e)))?;
            if result.rows_affected() != signature_ys.len() as u64 {
                tx.rollback()
                    .await
                    .map_err(|e| Error::SignaturesRepository(anyhow!(e)))?;
                return Err(Error::Conflict(String::from(
                    "one or more signatures already exist",
                )));
            }
        }
        let deleted = sqlx::query!(
            "DELETE FROM core_commitments WHERE signature = $1",
            commitment.to_string()
        )
        .execute(&mut *tx)
        .await
        .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        if deleted.rows_affected() != 1 {
            tx.rollback()
                .await
                .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
            return Err(Error::ResourceNotFound(RNFError::Generic(
                commitment.to_string(),
            )));
        }
        tx.commit()
            .await
            .map_err(|e| Error::ProofRepository(anyhow!(e)))?;
        Ok(())
    }

    async fn swap_load(
        &self,
        commitment: &schnorr::Signature,
    ) -> Result<Option<persistence::StoredCommitment>> {
        let blob = sqlx::query_scalar!(
            r#"SELECT blob as "blob: Json<SwapBlob>" FROM core_swaps WHERE signature = $1"#,
            commitment.to_string()
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        blob.map(|Json(SwapBlob::V1(blob))| {
            let CommitmentBlob::V1(commitment) = blob.commitment;
            Ok(persistence::StoredCommitment {
                inputs: parse_commitment_public_keys(blob.inputs)?,
                outputs: parse_commitment_public_keys(blob.outputs)?,
                expiration: blob.expiration,
                fp_digest: commitment.fp_digest,
                signed: commitment.signed,
                fees: blob.fees,
            })
        })
        .transpose()
    }

    async fn proofs_insert(&self, c_proofs: Vec<cashu::Proof>) -> Result<()> {
        const ERROR_MSG: &str = "proofs already spent";
        if c_proofs.is_empty() {
            return Ok(());
        }
        let mut y_strs = Vec::with_capacity(c_proofs.len());
        let mut blob_values = Vec::with_capacity(c_proofs.len());
        let mut unique_ys = HashSet::with_capacity(c_proofs.len());
        for c_proof in c_proofs {
            let y = c_proof
                .y()
                .map_err(|e| Error::ProofRepository(anyhow!(e)))?
                .to_string();
            let proof =
                ecash::Proof::try_from(c_proof).map_err(|e| Error::ProofRepository(anyhow!(e)))?;
            let blob = ProofBlob::V1(proof);
            let blob_value =
                serde_json::to_value(&blob).map_err(|e| Error::ProofRepository(anyhow!(e)))?;
            y_strs.push(y.clone());
            blob_values.push(blob_value);
            if !unique_ys.insert(y) {
                return Err(Error::Conflict(String::from(ERROR_MSG)));
            }
        }
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| Error::ProofRepository(anyhow!(e)))?;
        let result = sqlx::query!(
            r#"
            INSERT INTO core_proofs (y, blob)
            SELECT * FROM UNNEST($1::text[], $2::jsonb[])
            ON CONFLICT (y)
            DO UPDATE
            SET signature = NULL, deadline = NULL, blob = EXCLUDED.blob
            WHERE core_proofs.blob IS NULL
            "#,
            &y_strs,
            &blob_values,
        )
        .execute(&mut *tx)
        .await;
        let result = result.map_err(|e| Error::ProofRepository(anyhow!(e)))?;
        if result.rows_affected() != y_strs.len() as u64 {
            tx.rollback()
                .await
                .map_err(|e| Error::ProofRepository(anyhow!(e)))?;
            return Err(Error::Conflict(String::from(ERROR_MSG)));
        }
        tx.commit()
            .await
            .map_err(|e| Error::ProofRepository(anyhow!(e)))?;
        Ok(())
    }

    async fn proofs_contains(&self, y: cashu::PublicKey) -> Result<Option<cashu::ProofState>> {
        let result = sqlx::query!(
            r#"
            SELECT blob as "blob!: Json<ProofBlob>"
            FROM core_proofs
            WHERE y = $1 AND blob IS NOT NULL
            "#,
            y.to_string()
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| Error::ProofRepository(anyhow!(e)))?;
        let Some(row) = result else {
            return Ok(None);
        };
        match row.blob.0 {
            ProofBlob::V0 { witness, .. } => {
                let state = cashu::ProofState {
                    y,
                    state: cashu::State::Spent,
                    witness,
                };
                Ok(Some(state))
            }
            ProofBlob::V1(proof) => {
                let state = cashu::ProofState {
                    y,
                    state: cashu::State::Spent,
                    witness: proof.witness.map(cashu::Witness::from),
                };
                Ok(Some(state))
            }
        }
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
        let row = commitment_to_row(expiration, wallet_key, signature, fp_digest, signed);
        let signature = row.signature.clone();
        let input_keys: Vec<String> = inputs.iter().map(ToString::to_string).collect();
        let output_keys: Vec<String> = outputs.iter().map(ToString::to_string).collect();
        let blob_value =
            serde_json::to_value(&row.blob).map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        let inserted = sqlx::query_scalar!(
            r#"
            INSERT INTO core_commitments (signature, expiration, blob)
            VALUES ($1, $2::timestamptz, $3)
            ON CONFLICT (signature) DO NOTHING
            RETURNING signature
            "#,
            &row.signature,
            &row.expiration,
            blob_value
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        if inserted.is_none() {
            tx.rollback()
                .await
                .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
            return Err(Error::Conflict(format!(
                "commitment already exists: {signature}"
            )));
        }
        if !input_keys.is_empty() {
            let signatures = vec![row.signature.clone(); input_keys.len()];
            let result = sqlx::query!(
                r#"
                INSERT INTO core_proofs (y, signature)
                SELECT * FROM UNNEST($1::text[], $2::text[])
                ON CONFLICT (y) DO UPDATE
                SET signature = EXCLUDED.signature, deadline = NULL
                WHERE core_proofs.signature IS NULL AND core_proofs.blob IS NULL
                    AND core_proofs.deadline = $3::timestamptz
                "#,
                &input_keys,
                &signatures,
                row.expiration
            )
            .execute(&mut *tx)
            .await
            .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
            if result.rows_affected() != input_keys.len() as u64 {
                tx.rollback()
                    .await
                    .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
                return Err(Error::Conflict(String::from("inputs already used")));
            }
        }
        if !output_keys.is_empty() {
            let signatures = vec![row.signature.clone(); output_keys.len()];
            let result = sqlx::query!(
                r#"
                INSERT INTO core_commitment_outputs (y, signature)
                SELECT * FROM UNNEST($1::text[], $2::text[])
                ON CONFLICT (y) DO NOTHING
                "#,
                &output_keys,
                &signatures
            )
            .execute(&mut *tx)
            .await
            .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
            if result.rows_affected() != output_keys.len() as u64 {
                tx.rollback()
                    .await
                    .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
                return Err(Error::Conflict(String::from("outputs already used")));
            }
        }
        tx.commit()
            .await
            .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        Ok(())
    }

    async fn commitment_load(
        &self,
        signature: &schnorr::Signature,
    ) -> Result<persistence::StoredCommitment> {
        let signature = signature.to_string();
        let mut conn = self
            .pool
            .acquire()
            .await
            .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        let (row, input_keys, output_keys) = commitment_parts(&mut conn, &signature)
            .await?
            .ok_or_else(|| Error::ResourceNotFound(RNFError::Generic(signature.clone())))?;
        commitment_from_row(
            row,
            parse_commitment_public_keys(input_keys)?,
            parse_commitment_public_keys(output_keys)?,
        )
    }

    async fn commitment_contains_inputs(&self, inputs: &[cashu::PublicKey]) -> Result<bool> {
        if inputs.is_empty() {
            return Ok(false);
        }
        let input_keys: Vec<String> = inputs.iter().map(ToString::to_string).collect();
        let contains = sqlx::query_scalar!(
            r#"
            SELECT EXISTS (
                SELECT 1
                FROM core_proofs
                WHERE y = ANY($1::text[]) AND signature IS NOT NULL
            )
            "#,
            &input_keys
        )
        .fetch_one(&self.pool)
        .await
        .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        Ok(contains.unwrap_or_default())
    }

    async fn commitment_contains_outputs(&self, outputs: &[cashu::PublicKey]) -> Result<bool> {
        if outputs.is_empty() {
            return Ok(false);
        }
        let output_keys: Vec<String> = outputs.iter().map(ToString::to_string).collect();
        let contains = sqlx::query_scalar!(
            r#"
            SELECT EXISTS (
                SELECT 1
                FROM core_commitment_outputs
                WHERE y = ANY($1::text[])
            )
            "#,
            &output_keys
        )
        .fetch_one(&self.pool)
        .await
        .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        Ok(contains.unwrap_or_default())
    }

    async fn commitment_delete(&self, commitment: schnorr::Signature) -> Result<()> {
        sqlx::query!(
            r#"
            DELETE FROM core_commitments
            WHERE signature = $1
            "#,
            commitment.to_string()
        )
        .execute(&self.pool)
        .await
        .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        Ok(())
    }

    async fn commitment_clean_expired(&self, now: TStamp) -> Result<()> {
        sqlx::query!(
            r#"
            DELETE FROM core_commitments
            WHERE expiration < $1::timestamptz
            "#,
            now
        )
        .execute(&self.pool)
        .await
        .map_err(|e| Error::CommitmentRepository(anyhow!(e)))?;
        Ok(())
    }
    async fn ys_store(&self, inputs: Vec<cashu::PublicKey>, deadline: TStamp) -> Result<()> {
        if inputs.is_empty() {
            return Ok(());
        }
        let y_strs: Vec<String> = inputs.iter().map(ToString::to_string).collect();
        let deadlines = vec![deadline; y_strs.len()];
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| Error::ReservedYsRepository(anyhow!(e)))?;
        let result = sqlx::query!(
            r#"
            INSERT INTO core_proofs (y, deadline)
            SELECT * FROM UNNEST($1::text[], $2::timestamptz[])
            ON CONFLICT (y) DO NOTHING
            "#,
            &y_strs,
            &deadlines
        )
        .execute(&mut *tx)
        .await
        .map_err(|e| Error::ReservedYsRepository(anyhow!(e)))?;
        if result.rows_affected() != y_strs.len() as u64 {
            tx.rollback()
                .await
                .map_err(|e| Error::ReservedYsRepository(anyhow!(e)))?;
            return Err(Error::Conflict(String::from("conflicting ys")));
        }
        tx.commit()
            .await
            .map_err(|e| Error::ReservedYsRepository(anyhow!(e)))?;
        Ok(())
    }

    async fn ys_release(&self, inputs: Vec<cashu::PublicKey>, deadline: TStamp) -> Result<()> {
        if inputs.is_empty() {
            return Ok(());
        }
        let y_strs: Vec<String> = inputs.iter().map(ToString::to_string).collect();
        sqlx::query!(
            r#"
            DELETE FROM core_proofs
            WHERE y = ANY($1::text[]) AND deadline = $2::timestamptz
                AND signature IS NULL AND blob IS NULL
            "#,
            &y_strs,
            deadline
        )
        .execute(&self.pool)
        .await
        .map_err(|e| Error::ReservedYsRepository(anyhow!(e)))?;
        Ok(())
    }

    async fn ys_contains(&self, inputs: &[cashu::PublicKey]) -> Result<Vec<bool>> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        let y_strs: Vec<String> = inputs.iter().map(ToString::to_string).collect();
        let reserved: Vec<String> = sqlx::query_scalar!(
            r#"
            SELECT y
            FROM core_proofs
            WHERE y = ANY($1::text[]) AND deadline IS NOT NULL
            "#,
            &y_strs
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| Error::ReservedYsRepository(anyhow!(e)))?;
        let reserved_set: HashSet<String> = reserved.into_iter().collect();
        Ok(y_strs
            .into_iter()
            .map(|y| reserved_set.contains(&y))
            .collect())
    }

    async fn ys_clean_expired(&self, now: TStamp) -> Result<()> {
        sqlx::query!(
            r#"
            DELETE FROM core_proofs
            WHERE deadline IS NOT NULL AND deadline < $1::timestamptz
            "#,
            now
        )
        .execute(&self.pool)
        .await
        .map_err(|e| Error::ReservedYsRepository(anyhow!(e)))?;
        Ok(())
    }
}

// ///////////////////////////////////////////////////////////////////////// Versioned vault proof blob

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "version", content = "data")]
enum VaultProofBlob {
    V1(ecash::Proof),
}
// ///////////////////////////////////////////////////////////////////////// DBVault

#[derive(Debug, Clone)]
pub struct DBVault {
    pool: PgPool,
}

impl DBVault {
    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl vault::Repository for DBVault {
    async fn store_proofs(&self, c_proofs: Vec<cashu::Proof>) -> Result<()> {
        let mut y_strs = Vec::with_capacity(c_proofs.len());
        let mut blob_values = Vec::with_capacity(c_proofs.len());
        for c_proof in c_proofs {
            let y = c_proof.y().map_err(|e| Error::DB(anyhow!(e)))?;
            let proof = ecash::Proof::try_from(c_proof).map_err(|e| Error::DB(anyhow!(e)))?;
            let blob = VaultProofBlob::V1(proof);
            let blob_value = serde_json::to_value(&blob).map_err(|e| Error::DB(anyhow!(e)))?;
            y_strs.push(y.to_string());
            blob_values.push(blob_value);
        }
        sqlx::query!(
            r#"
            INSERT INTO treasury_vault_proofs (y, blob)
            SELECT * FROM UNNEST($1::text[], $2::jsonb[])
            ON CONFLICT (y) DO UPDATE SET blob = EXCLUDED.blob
            "#,
            &y_strs,
            &blob_values
        )
        .execute(&self.pool)
        .await
        .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(())
    }

    async fn load_proofs(&self, ys: Vec<cashu::PublicKey>) -> Result<Vec<cashu::Proof>> {
        let y_strs: Vec<String> = ys.into_iter().map(|y| y.to_string()).collect();
        let results = sqlx::query(
            r#"
            SELECT blob FROM treasury_vault_proofs WHERE y = ANY($1::text[])
            "#,
        )
        .bind(&y_strs)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| Error::DB(anyhow!(e)))?;
        let blobs: Vec<Json<VaultProofBlob>> = results
            .into_iter()
            .map(|row| {
                let blob: Json<VaultProofBlob> =
                    row.try_get("blob").map_err(|e| Error::DB(anyhow!(e)))?;
                Ok(blob)
            })
            .collect::<Result<_>>()?;
        let proofs = blobs
            .into_iter()
            .map(|blob| match blob.0 {
                VaultProofBlob::V1(proof) => cashu::Proof::from(proof),
            })
            .collect();
        Ok(proofs)
    }

    async fn list_ys(&self) -> Result<Vec<cashu::PublicKey>> {
        let results = sqlx::query!(
            r#"
            SELECT y FROM treasury_vault_proofs
            "#
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| Error::DB(anyhow!(e)))?;
        let mut ys = Vec::with_capacity(results.len());
        for row in results {
            let y = cashu::PublicKey::from_str(&row.y).map_err(|e| Error::DB(anyhow!(e)))?;
            ys.push(y);
        }
        Ok(ys)
    }

    async fn delete_proofs(&self, ys: &[cashu::PublicKey]) -> Result<()> {
        let y_strs: Vec<String> = ys.iter().map(|y| y.to_string()).collect();
        sqlx::query(
            r#"
            DELETE FROM treasury_vault_proofs WHERE y = ANY($1::text[])
            "#,
        )
        .bind(&y_strs)
        .execute(&self.pool)
        .await
        .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(())
    }
}

// ///////////////////////////////////////////////////////////////////////// Ebill versioned blob

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "version", content = "data")]
enum EbillMintOperationBlob {
    V1(EbillMintOpBlobV1),
    V2(EbillMintOpBlobV2),
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct EbillMintOpBlobV1 {
    target: u64,
    pub_key: secp256k1::PublicKey,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct EbillMintOpBlobV2 {
    target: u64,
    pub_key: secp256k1::PublicKey,
    fee: u64,
}

fn to_ebill_mintop(
    uid: Uuid,
    kid: &str,
    minted: i64,
    bill_id: &str,
    blob: EbillMintOperationBlob,
) -> Result<ebill::MintOperation> {
    let kid = cashu::Id::from_str(kid).map_err(|e| Error::DB(anyhow!(e)))?;
    let bill_id = BillId::from_str(bill_id).map_err(|e| Error::DB(anyhow!(e)))?;
    let op = match blob {
        EbillMintOperationBlob::V1(blob) => ebill::MintOperation {
            uid,
            kid,
            minted: minted as u64,
            bill_id,
            target: blob.target,
            pub_key: cashu::PublicKey::from(blob.pub_key),
            fee: 0,
        },
        EbillMintOperationBlob::V2(blob) => ebill::MintOperation {
            uid,
            kid,
            minted: minted as u64,
            bill_id,
            target: blob.target,
            pub_key: cashu::PublicKey::from(blob.pub_key),
            fee: blob.fee,
        },
    };
    Ok(op)
}

// ///////////////////////////////////////////////////////////////////////// DBEbill

#[derive(Debug, Clone)]
pub struct DBEbill {
    pool: PgPool,
}

impl DBEbill {
    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl ebill::Repository for DBEbill {
    async fn mint_store(&self, mint_op: ebill::MintOperation) -> Result<()> {
        let uid = mint_op.uid;
        let blob = EbillMintOperationBlob::V1(EbillMintOpBlobV1 {
            target: mint_op.target,
            pub_key: *mint_op.pub_key.deref(),
        });
        let blob_value = serde_json::to_value(&blob).map_err(|e| Error::DB(anyhow!(e)))?;
        let result = sqlx::query!(
            r#"
            INSERT INTO treasury_ebill_mint_ops (uid, kid, minted, bill_id, blob)
            VALUES ($1, $2, $3, $4, $5)
            ON CONFLICT (uid) DO NOTHING
            RETURNING uid
            "#,
            uid,
            mint_op.kid.to_string(),
            mint_op.minted as i64,
            mint_op.bill_id.to_string(),
            blob_value
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| match e.as_database_error() {
            Some(db) if db.is_unique_violation() => Error::Conflict(format!("mintop {uid}")),
            _ => Error::DB(anyhow!(e)),
        })?;
        if result.is_none() {
            return Err(Error::Conflict(format!("mintop {uid}")));
        }
        Ok(())
    }

    async fn mint_load(&self, uid: Uuid) -> Result<ebill::MintOperation> {
        let result = sqlx::query!(
            r#"
            SELECT uid, kid, minted, bill_id, blob as "blob: Json<EbillMintOperationBlob>"
            FROM treasury_ebill_mint_ops
            WHERE uid = $1
            "#,
            uid
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| Error::DB(anyhow!(e)))?;
        let Some(row) = result else {
            return Err(Error::ResourceNotFound(RNFError::Generic(uid.to_string())));
        };
        to_ebill_mintop(row.uid, &row.kid, row.minted, &row.bill_id, row.blob.0)
    }

    async fn mint_lookup_by_bill(&self, bill_id: BillId) -> Result<Option<ebill::MintOperation>> {
        let result = sqlx::query!(
            r#"
            SELECT uid, kid, minted, bill_id, blob as "blob: Json<EbillMintOperationBlob>"
            FROM treasury_ebill_mint_ops
            WHERE bill_id = $1
            "#,
            bill_id.to_string()
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| Error::DB(anyhow!(e)))?;
        let Some(row) = result else {
            return Ok(None);
        };
        let op = to_ebill_mintop(row.uid, &row.kid, row.minted, &row.bill_id, row.blob.0)?;
        Ok(Some(op))
    }

    async fn mint_list(&self, kid: cashu::Id) -> Result<Vec<ebill::MintOperation>> {
        let results = sqlx::query!(
            r#"
            SELECT uid, kid, minted, bill_id, blob as "blob: Json<EbillMintOperationBlob>"
            FROM treasury_ebill_mint_ops
            WHERE kid = $1
            "#,
            kid.to_string()
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| Error::DB(anyhow!(e)))?;
        let mut ops = Vec::with_capacity(results.len());
        for row in results {
            let op = to_ebill_mintop(row.uid, &row.kid, row.minted, &row.bill_id, row.blob.0)?;
            ops.push(op);
        }
        Ok(ops)
    }

    async fn mint_update_field(&self, uid: Uuid, old_minted: u64, new_minted: u64) -> Result<()> {
        let result = sqlx::query!(
            r#"
            UPDATE treasury_ebill_mint_ops
            SET minted = $3
            WHERE uid = $1 AND minted = $2
            RETURNING uid
            "#,
            uid,
            old_minted as i64,
            new_minted as i64,
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| Error::DB(anyhow!(e)))?;
        if result.is_none() {
            return Err(Error::InvalidInput(BRError::Generic(format!(
                "mintop {uid} and {old} amount not found",
                old = old_minted
            ))));
        }
        Ok(())
    }
}

// ///////////////////////////////////////////////////////////////////////// Versioned onchain blobs

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "version", content = "data")]
enum OnChainMintOpBlob {
    V1(OnChainMintOpBlobV1),
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct OnChainMintOpBlobV1 {
    blinds: Option<Vec<ecash::BlindedMessage>>,
    signatures: Option<Vec<ecash::BlindSignature>>,
    recipient: bitcoin::Address<bitcoin::address::NetworkUnchecked>,
    kid: ecash::Id,
    target: bitcoin::Amount,
}

fn onchain_mintop_to_row(
    op: onchain::MintOperation,
) -> Result<(
    Uuid,
    onchain::MintStatusDiscriminants,
    TStamp,
    serde_json::Value,
)> {
    let mut blob_v1 = OnChainMintOpBlobV1 {
        blinds: None,
        signatures: None,
        recipient: op.recipient,
        kid: ecash::Id::from(op.kid),
        target: op.target,
    };
    let status = op.status.discriminant();
    match op.status {
        onchain::MintStatus::Pending { blinds } => {
            let blinds = blinds
                .into_iter()
                .map(ecash::BlindedMessage::try_from)
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| Error::DB(anyhow!(e)))?;
            blob_v1.blinds = Some(blinds);
        }
        onchain::MintStatus::Paid { signatures } => {
            blob_v1.signatures = Some(signatures.into_iter().map(Into::into).collect());
        }
        _ => {}
    };
    let blob = OnChainMintOpBlob::V1(blob_v1);
    let blob_value = serde_json::to_value(&blob).map_err(|e| Error::DB(anyhow!(e)))?;
    Ok((op.qid, status, op.expiry, blob_value))
}

fn onchain_mintop_from_row(
    qid: Uuid,
    op_status: onchain::MintStatusDiscriminants,
    expiry: TStamp,
    blob: OnChainMintOpBlob,
) -> Result<onchain::MintOperation> {
    let (recipient, kid, target, blinds, signatures) = match blob {
        OnChainMintOpBlob::V1(blob) => (
            blob.recipient,
            blob.kid,
            blob.target,
            blob.blinds,
            blob.signatures,
        ),
    };
    let status = match op_status {
        onchain::MintStatusDiscriminants::Pending => {
            let blinds = blinds
                .ok_or_else(|| Error::DB(anyhow!("Missing blinds in Pending mintop blob")))?;
            onchain::MintStatus::Pending {
                blinds: blinds.into_iter().map(Into::into).collect(),
            }
        }
        onchain::MintStatusDiscriminants::Paid => {
            let signatures = signatures
                .ok_or_else(|| Error::DB(anyhow!("Missing signatures in Paid mintop blob")))?;
            onchain::MintStatus::Paid {
                signatures: signatures.into_iter().map(Into::into).collect(),
            }
        }
        onchain::MintStatusDiscriminants::Expired => onchain::MintStatus::Expired,
    };
    let op = onchain::MintOperation {
        qid,
        expiry,
        status,
        recipient,
        kid: cashu::Id::from(kid),
        target,
    };
    Ok(op)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "version", content = "data")]
enum OnChainMeltOpBlob {
    V1(OnChainMeltOpBlobV1),
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct OnChainMeltOpBlobV1 {
    pub address: String,
    pub target: bitcoin::Amount,
    pub available: u64,
    pub fees: u64,
    // network fees = available - target - fees
    pub wallet_key: secp256k1::PublicKey,
    pub fp_digest: [u8; 32],
    pub commitment: secp256k1::schnorr::Signature,
    pub tx: Option<bitcoin::Txid>,
}

fn onchain_meltop_to_row(
    op: onchain::MeltOperation,
) -> Result<(
    Uuid,
    onchain::MeltStatusDiscriminants,
    TStamp,
    Vec<String>,
    serde_json::Value,
)> {
    let mut blob_v1 = OnChainMeltOpBlobV1 {
        address: op.address,
        available: op.available,
        target: op.target,
        commitment: op.commitment,
        fees: op.fees,
        wallet_key: *op.wallet_key.deref(),
        fp_digest: op.fp_digest,
        tx: None,
    };
    let status = op.status.discriminant();
    if let onchain::MeltStatus::Paid { tx } = op.status {
        blob_v1.tx = Some(tx);
    }
    let ys = op.input_ys.iter().map(|y| y.to_string()).collect();
    let blob = OnChainMeltOpBlob::V1(blob_v1);
    let blob_value = serde_json::to_value(&blob).map_err(|e| Error::DB(anyhow!(e)))?;
    Ok((op.qid, status, op.expiry, ys, blob_value))
}

fn onchain_meltop_from_row(
    qid: Uuid,
    op_status: onchain::MeltStatusDiscriminants,
    expiry: TStamp,
    ys: Vec<String>,
    blob: OnChainMeltOpBlob,
) -> Result<onchain::MeltOperation> {
    let input_ys: Vec<cashu::PublicKey> = ys
        .into_iter()
        .map(|y_str| cashu::PublicKey::from_str(&y_str).map_err(|e| Error::DB(anyhow!(e))))
        .collect::<Result<_>>()?;
    let (address, target, available, fees, wallet_key, fp_digest, commitment, tx) = match blob {
        OnChainMeltOpBlob::V1(blob) => (
            blob.address,
            blob.target,
            blob.available,
            blob.fees,
            blob.wallet_key,
            blob.fp_digest,
            blob.commitment,
            blob.tx,
        ),
    };
    let status = match op_status {
        onchain::MeltStatusDiscriminants::Pending => onchain::MeltStatus::Pending,
        onchain::MeltStatusDiscriminants::Paid => {
            if tx.is_none() {
                return Err(Error::DB(anyhow!("Missing tx in Paid meltop blob")));
            }
            onchain::MeltStatus::Paid { tx: tx.unwrap() }
        }
        onchain::MeltStatusDiscriminants::Expired => onchain::MeltStatus::Expired,
        onchain::MeltStatusDiscriminants::Canceled => onchain::MeltStatus::Canceled,
    };
    let op = onchain::MeltOperation {
        qid,
        address,
        target,
        available,
        fees,
        wallet_key: cashu::PublicKey::from(wallet_key),
        commitment,
        fp_digest,
        expiry,
        input_ys,
        status,
    };
    Ok(op)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "version", content = "data")]
enum OnChainDeniedMeltOpBlob {
    V1(OnChainDeniedMeltOpBlobV1),
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct OnChainDeniedMeltOpBlobV1 {
    pub inputs: bitcoin::Amount,
    #[serde(with = "time::serde::rfc3339")]
    pub created: TStamp,
}

// ///////////////////////////////////////////////////////////////////////// DBOnChain

#[derive(Debug, Clone)]
pub struct DBOnChain {
    pool: PgPool,
}

impl DBOnChain {
    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    async fn mintops_mark_expired(&self, now: TStamp) -> Result<()> {
        sqlx::query!(
            r#"
            UPDATE treasury_onchain_mint_ops
            SET status = $2
            WHERE status != $2 AND expiry < $1
            "#,
            now,
            onchain::MintStatusDiscriminants::Expired.to_string(),
        )
        .execute(&self.pool)
        .await
        .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(())
    }

    async fn meltops_mark_expired(&self, now: TStamp) -> Result<()> {
        sqlx::query!(
            r#"
            UPDATE treasury_onchain_melt_ops
            SET status = $2
            WHERE status != $2 AND expiry < $1
            "#,
            now,
            onchain::MeltStatusDiscriminants::Expired.to_string(),
        )
        .execute(&self.pool)
        .await
        .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(())
    }
}

#[async_trait]
impl onchain::Repository for DBOnChain {
    async fn store_mintop(&self, op: onchain::MintOperation) -> Result<()> {
        let (qid, status, expiry, blob) = onchain_mintop_to_row(op)?;
        let result = sqlx::query!(
            r#"
            INSERT INTO treasury_onchain_mint_ops (qid, expiry, status, blob)
            VALUES ($1, $2, $3, $4)
            ON CONFLICT (qid) DO NOTHING
            RETURNING qid
            "#,
            qid,
            expiry,
            status.to_string(),
            blob
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| Error::DB(anyhow!(e)))?;
        if result.is_none() {
            return Err(Error::InvalidInput(BRError::Generic(format!(
                "mintop already exists {}",
                qid
            ))));
        }
        Ok(())
    }

    async fn load_mintop(&self, qid: Uuid) -> Result<onchain::MintOperation> {
        let result = sqlx::query!(
            r#"
            SELECT qid, expiry, status, blob as "blob: Json<OnChainMintOpBlob>"
            FROM treasury_onchain_mint_ops
            WHERE qid = $1
            "#,
            qid
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| Error::DB(anyhow!(e)))?;
        let Some(row) = result else {
            return Err(Error::ResourceNotFound(RNFError::Generic(qid.to_string())));
        };
        let status = onchain::MintStatusDiscriminants::from_str(&row.status)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        let op = onchain_mintop_from_row(row.qid, status, row.expiry, row.blob.0)?;
        Ok(op)
    }

    async fn list_pending_mintops(&self, now: TStamp) -> Result<Vec<Uuid>> {
        self.mintops_mark_expired(now).await?;
        let results = sqlx::query!(
            r#"
            SELECT qid FROM treasury_onchain_mint_ops WHERE status = $1
            "#,
            onchain::MintStatusDiscriminants::Pending.to_string(),
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(results.into_iter().map(|r| r.qid).collect())
    }

    async fn update_mintop_status(&self, qid: Uuid, op_status: onchain::MintStatus) -> Result<()> {
        let rows_affected = match op_status {
            onchain::MintStatus::Pending { .. } => {
                return Err(Error::InvalidInput(BRError::Generic(format!(
                    "Cannot update mintop {qid} to Pending status"
                ))));
            }
            onchain::MintStatus::Paid { signatures } => {
                let signatures: Vec<ecash::BlindSignature> =
                    signatures.into_iter().map(Into::into).collect();
                let sigs_val =
                    serde_json::to_value(&signatures).map_err(|e| Error::DB(anyhow!(e)))?;
                sqlx::query!(
                    r#"
                    UPDATE treasury_onchain_mint_ops
                    SET status = $3,
                        blob = jsonb_set(blob, '{data,signatures}', to_jsonb($2::jsonb), true)
                    WHERE qid = $1 AND blob->>'version' = 'V1'
                    "#,
                    qid,
                    sigs_val,
                    onchain::MintStatusDiscriminants::Paid.to_string(),
                )
                .execute(&self.pool)
                .await
                .map_err(|e| Error::DB(anyhow!(e)))?
                .rows_affected()
            }
            onchain::MintStatus::Expired => sqlx::query!(
                r#"
                    UPDATE treasury_onchain_mint_ops
                    SET status = $2
                    WHERE qid = $1 AND blob->>'version' = 'V1'
                    "#,
                qid,
                onchain::MintStatusDiscriminants::Expired.to_string(),
            )
            .execute(&self.pool)
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .rows_affected(),
        };
        if rows_affected == 0 {
            return Err(Error::ResourceNotFound(RNFError::Generic(qid.to_string())));
        }
        Ok(())
    }

    async fn store_meltop(&self, op: onchain::MeltOperation, now: TStamp) -> Result<()> {
        self.meltops_mark_expired(now).await?;
        let (qid, status, expiry, ys, blob) = onchain_meltop_to_row(op)?;
        let result = sqlx::query!(
            r#"
            INSERT INTO treasury_onchain_melt_ops (qid, expiry, status, input_ys, blob)
            VALUES( $1, $2, $3, $4, $5)
            RETURNING qid
            "#,
            qid,
            expiry,
            status.to_string(),
            &ys,
            &blob
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| Error::DB(anyhow!(e)))?;
        if result.is_none() {
            return Err(Error::InvalidInput(BRError::Generic(String::from(
                "meltop: inputs already locked in",
            ))));
        }
        Ok(())
    }

    async fn load_meltop(&self, qid: Uuid) -> Result<onchain::MeltOperation> {
        let result = sqlx::query!(
            r#"
            SELECT qid, expiry, status, input_ys, blob as "blob: Json<OnChainMeltOpBlob>"
            FROM treasury_onchain_melt_ops
            WHERE qid = $1
            "#,
            qid
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| Error::DB(anyhow!(e)))?;
        let Some(row) = result else {
            return Err(Error::ResourceNotFound(RNFError::Generic(qid.to_string())));
        };
        let status = onchain::MeltStatusDiscriminants::from_str(&row.status)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        let op = onchain_meltop_from_row(row.qid, status, row.expiry, row.input_ys, row.blob.0)?;
        Ok(op)
    }

    async fn update_meltop_status(&self, qid: Uuid, status: onchain::MeltStatus) -> Result<()> {
        let rows_affected = match status {
            onchain::MeltStatus::Pending => {
                return Err(Error::InvalidInput(BRError::Generic(format!(
                    "Cannot update meltop {qid} to Pending status"
                ))));
            }
            onchain::MeltStatus::Paid { tx } => sqlx::query!(
                r#"
                UPDATE treasury_onchain_melt_ops
                SET status = $3,
                    blob = jsonb_set(blob, '{data,tx}', to_jsonb($2::text), true)
                WHERE qid = $1 AND blob->>'version' = 'V1'
                "#,
                qid,
                tx.to_string(),
                onchain::MeltStatusDiscriminants::Paid.to_string()
            )
            .execute(&self.pool)
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .rows_affected(),
            onchain::MeltStatus::Expired => sqlx::query!(
                r#"
                UPDATE treasury_onchain_melt_ops
                SET status = $2
                WHERE qid = $1 AND blob->>'version' = 'V1'
                "#,
                qid,
                onchain::MeltStatusDiscriminants::Expired.to_string(),
            )
            .execute(&self.pool)
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .rows_affected(),
            onchain::MeltStatus::Canceled => sqlx::query!(
                r#"
                UPDATE treasury_onchain_melt_ops
                SET status = $2
                WHERE qid = $1 AND blob->>'version' = 'V1'
                "#,
                qid,
                onchain::MeltStatusDiscriminants::Canceled.to_string()
            )
            .execute(&self.pool)
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .rows_affected(),
        };
        if rows_affected == 0 {
            return Err(Error::ResourceNotFound(RNFError::Generic(qid.to_string())));
        }
        Ok(())
    }

    async fn list_pending_meltops(&self, now: TStamp) -> Result<Vec<Uuid>> {
        self.meltops_mark_expired(now).await?;
        let results = sqlx::query!(
            r#"
            SELECT qid FROM treasury_onchain_melt_ops WHERE status = $1
            "#,
            onchain::MeltStatusDiscriminants::Pending.to_string(),
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(results.into_iter().map(|r| r.qid).collect())
    }

    async fn store_denied_meltop(&self, op: onchain::DeniedMeltOperation) -> Result<()> {
        let blob = OnChainDeniedMeltOpBlob::V1(OnChainDeniedMeltOpBlobV1 {
            inputs: op.inputs,
            created: op.created,
        });
        let blob_value = serde_json::to_value(&blob).map_err(|e| Error::DB(anyhow!(e)))?;
        let result = sqlx::query!(
            r#"
            INSERT INTO treasury_onchain_denied_melt_ops (qid, blob)
            VALUES ($1, $2)
            ON CONFLICT (qid) DO NOTHING
            RETURNING qid
            "#,
            op.qid,
            blob_value
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| Error::DB(anyhow!(e)))?;
        if result.is_none() {
            return Err(Error::InvalidInput(BRError::Generic(format!(
                "denied meltop already exists {}",
                op.qid
            ))));
        }
        Ok(())
    }

    async fn list_denied_meltops(&self) -> Result<Vec<onchain::DeniedMeltOperation>> {
        let results = sqlx::query!(
            r#"
            SELECT qid, blob as "blob: Json<OnChainDeniedMeltOpBlob>"
            FROM treasury_onchain_denied_melt_ops
            "#
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| Error::DB(anyhow!(e)))?;
        let mut ops = Vec::with_capacity(results.len());
        for row in results {
            let OnChainDeniedMeltOpBlob::V1(blob) = row.blob.0;
            ops.push(onchain::DeniedMeltOperation {
                qid: row.qid,
                inputs: blob.inputs,
                created: blob.created,
            });
        }
        Ok(ops)
    }

    async fn delete_denied_meltop(&self, qid: Uuid) -> Result<()> {
        let result = sqlx::query!(
            r#"
            DELETE FROM treasury_onchain_denied_melt_ops WHERE qid = $1
            "#,
            qid
        )
        .execute(&self.pool)
        .await
        .map_err(|e| Error::DB(anyhow!(e)))?;
        if result.rows_affected() == 0 {
            return Err(Error::ResourceNotFound(RNFError::Generic(qid.to_string())));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcr_common::core_tests;

    #[test]
    fn vault_proof_blob_serializes_like_cashu() {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let amounts = vec![cashu::Amount::from(8u64)];
        let proof = core_tests::generate_random_ecash_proofs(&keyset, &amounts)
            .pop()
            .unwrap();
        let cashu_json = serde_json::to_value(&proof).unwrap();
        let stored =
            serde_json::to_value(VaultProofBlob::V1(proof.clone().try_into().unwrap())).unwrap();
        assert_eq!(stored["data"], cashu_json);
        let VaultProofBlob::V1(back) = serde_json::from_value(stored).unwrap();
        assert_eq!(cashu::Proof::from(back), proof);
    }

    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn ebill_mintop_v1_blob_loads_without_fee(pool: PgPool) {
        let (kinfo, _) = core_tests::generate_random_ecash_keyset();
        let pub_key = bcr_common::core::generate_random_keypair().public_key();
        let uid = Uuid::new_v4();
        let bill_id = core_tests::random_bill_id();
        let blob = EbillMintOperationBlob::V1(EbillMintOpBlobV1 {
            target: 64,
            pub_key,
        });
        sqlx::query(
            "INSERT INTO treasury_ebill_mint_ops (uid, kid, minted, bill_id, blob) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(uid)
        .bind(kinfo.id.to_string())
        .bind(8_i64)
        .bind(bill_id.to_string())
        .bind(serde_json::to_value(&blob).unwrap())
        .execute(&pool)
        .await
        .unwrap();
        let db = DBEbill::from_pool(pool);
        let op = ebill::Repository::mint_load(&db, uid).await.unwrap();
        assert_eq!(op.target, 64);
        assert_eq!(op.minted, 8);
        assert_eq!(op.pub_key, cashu::PublicKey::from(pub_key));
        assert_eq!(op.fee, 0);
    }

    fn random_proof() -> cashu::Proof {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let amounts = vec![cashu::Amount::from(8u64)];
        core_tests::generate_random_ecash_proofs(&keyset, &amounts)
            .pop()
            .unwrap()
    }

    #[test]
    fn mintop_blob_serializes_like_cashu() {
        let proof = random_proof();
        let blind = cashu::BlindedMessage::new(proof.amount, proof.keyset_id, proof.c);
        let signature = cashu::BlindSignature {
            amount: proof.amount,
            keyset_id: proof.keyset_id,
            c: proof.c,
            dleq: None,
        };
        let recipient =
            bitcoin::Address::from_str("bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq").unwrap();
        let expiry = TStamp::from_unix_timestamp(1_700_000_000).unwrap();
        let ops = [
            (
                onchain::MintStatus::Pending {
                    blinds: vec![blind.clone()],
                },
                "blinds",
                serde_json::to_value(vec![blind]).unwrap(),
            ),
            (
                onchain::MintStatus::Paid {
                    signatures: vec![signature.clone()],
                },
                "signatures",
                serde_json::to_value(vec![signature]).unwrap(),
            ),
        ];
        for (status, field, cashu_json) in ops {
            let op = onchain::MintOperation {
                qid: Uuid::new_v4(),
                expiry,
                status,
                recipient: recipient.clone(),
                kid: proof.keyset_id,
                target: bitcoin::Amount::from_sat(8),
            };
            let (qid, discriminant, expiry, blob) = onchain_mintop_to_row(op.clone()).unwrap();
            assert_eq!(blob["data"][field], cashu_json);
            let blob: OnChainMintOpBlob = serde_json::from_value(blob).unwrap();
            let back = onchain_mintop_from_row(qid, discriminant, expiry, blob).unwrap();
            assert_eq!(
                serde_json::to_value(back.status).unwrap(),
                serde_json::to_value(op.status).unwrap()
            );
        }
    }
}
