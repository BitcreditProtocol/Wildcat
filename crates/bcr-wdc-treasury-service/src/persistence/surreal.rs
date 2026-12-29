// ----- standard library imports
use std::{ops::Deref, str::FromStr};
// ----- extra library imports
use anyhow::anyhow;
use async_trait::async_trait;
use bcr_common::{cashu, client::admin::treasury::SUError, core, wire::keys as wire_keys};
use bcr_wdc_utils::surreal;
use bitcoin::hashes::{sha256::Hash as Sha256Hash, Hash as _};
use surrealdb::{
    engine::any::Any, error::Api as SurrealApiError, error::Db as SurrealDBError,
    Error as SurrealError, RecordId, Result as SurrealResult, Surreal,
};
use uuid::Uuid;
// ----- local imports
use crate::{
    ebill,
    error::{Error, Result},
    foreign, onchain, vault, TStamp,
};

// ----- end imports

////////////////////////////////////////////////////////////////// SurrealDB-safe wrappers

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct BlindedMessageDBEntry {
    amount: cashu::Amount,
    keyset_id: cashu::Id,
    blinded_secret: cashu::PublicKey,
    witness: Option<cashu::Witness>,
}
impl From<cashu::BlindedMessage> for BlindedMessageDBEntry {
    fn from(m: cashu::BlindedMessage) -> Self {
        Self {
            amount: m.amount,
            keyset_id: m.keyset_id,
            blinded_secret: m.blinded_secret,
            witness: m.witness,
        }
    }
}
impl From<BlindedMessageDBEntry> for cashu::BlindedMessage {
    fn from(m: BlindedMessageDBEntry) -> Self {
        Self {
            amount: m.amount,
            keyset_id: m.keyset_id,
            blinded_secret: m.blinded_secret,
            witness: m.witness,
        }
    }
}

/// Deserializes a `cashu::SecretKey` stored either as a hex string or, for records
/// written before secret keys were stored as hex, as raw bytes.
///
/// `cashu::SecretKey` writes bytes to SurrealDB (not human readable), but serde reads
/// internally tagged enums through a human-readable buffer, which expects a hex string.
fn deserialize_secret_hex<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct SecretHexVisitor;
    impl<'de> serde::de::Visitor<'de> for SecretHexVisitor {
        type Value = String;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a secret key as hex string or byte array")
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<String, E> {
            let sk = cashu::SecretKey::from_hex(v).map_err(E::custom)?;
            Ok(sk.to_secret_hex())
        }

        fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> std::result::Result<String, E> {
            let sk = cashu::SecretKey::from_slice(v).map_err(E::custom)?;
            Ok(sk.to_secret_hex())
        }

        fn visit_seq<A>(self, mut seq: A) -> std::result::Result<String, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut bytes = Vec::with_capacity(32);
            while let Some(b) = seq.next_element::<u8>()? {
                bytes.push(b);
            }
            self.visit_bytes(&bytes)
        }
    }
    deserializer.deserialize_any(SecretHexVisitor)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct BlindSignatureDleqDBEntry {
    #[serde(deserialize_with = "deserialize_secret_hex")]
    e: String,
    #[serde(deserialize_with = "deserialize_secret_hex")]
    s: String,
}
impl From<cashu::BlindSignatureDleq> for BlindSignatureDleqDBEntry {
    fn from(d: cashu::BlindSignatureDleq) -> Self {
        Self {
            e: d.e.to_secret_hex(),
            s: d.s.to_secret_hex(),
        }
    }
}
impl From<BlindSignatureDleqDBEntry> for cashu::BlindSignatureDleq {
    fn from(d: BlindSignatureDleqDBEntry) -> Self {
        Self {
            e: cashu::SecretKey::from_hex(&d.e).expect("dleq.e <--> String"),
            s: cashu::SecretKey::from_hex(&d.s).expect("dleq.s <--> String"),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct BlindSignatureDBEntry {
    amount: cashu::Amount,
    keyset_id: cashu::Id,
    c: cashu::PublicKey,
    dleq: Option<BlindSignatureDleqDBEntry>,
}
impl From<cashu::BlindSignature> for BlindSignatureDBEntry {
    fn from(s: cashu::BlindSignature) -> Self {
        Self {
            amount: s.amount,
            keyset_id: s.keyset_id,
            c: s.c,
            dleq: s.dleq.map(Into::into),
        }
    }
}
impl From<BlindSignatureDBEntry> for cashu::BlindSignature {
    fn from(s: BlindSignatureDBEntry) -> Self {
        Self {
            amount: s.amount,
            keyset_id: s.keyset_id,
            c: s.c,
            dleq: s.dleq.map(Into::into),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "status")]
enum MintStatusDBEntry {
    Pending {
        blinds: Vec<BlindedMessageDBEntry>,
    },
    Paid {
        signatures: Vec<BlindSignatureDBEntry>,
    },
    Expired,
}
impl From<onchain::MintStatus> for MintStatusDBEntry {
    fn from(s: onchain::MintStatus) -> Self {
        match s {
            onchain::MintStatus::Pending { blinds } => MintStatusDBEntry::Pending {
                blinds: blinds.into_iter().map(Into::into).collect(),
            },
            onchain::MintStatus::Paid { signatures } => MintStatusDBEntry::Paid {
                signatures: signatures.into_iter().map(Into::into).collect(),
            },
            onchain::MintStatus::Expired => MintStatusDBEntry::Expired,
        }
    }
}
impl From<MintStatusDBEntry> for onchain::MintStatus {
    fn from(s: MintStatusDBEntry) -> Self {
        match s {
            MintStatusDBEntry::Pending { blinds } => onchain::MintStatus::Pending {
                blinds: blinds.into_iter().map(Into::into).collect(),
            },
            MintStatusDBEntry::Paid { signatures } => onchain::MintStatus::Paid {
                signatures: signatures.into_iter().map(Into::into).collect(),
            },
            MintStatusDBEntry::Expired => onchain::MintStatus::Expired,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct MintReclaimDBEntry {
    outputs: Vec<cashu::BlindedMessage>,
    signature: String,
    issued: bitcoin::Amount,
    credited: bitcoin::Amount,
}
impl From<onchain::MintReclaim> for MintReclaimDBEntry {
    fn from(reclaim: onchain::MintReclaim) -> Self {
        Self {
            outputs: reclaim.outputs,
            signature: reclaim.signature.to_string(),
            issued: reclaim.issued,
            credited: reclaim.credited,
        }
    }
}
impl From<MintReclaimDBEntry> for onchain::MintReclaim {
    fn from(entry: MintReclaimDBEntry) -> Self {
        Self {
            outputs: entry.outputs,
            signature: secp256k1::schnorr::Signature::from_str(&entry.signature)
                .expect("signature <--> String"),
            issued: entry.issued,
            credited: entry.credited,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct OnChainMintOperationDBEntry {
    qid: Uuid,
    kid: cashu::Id,
    recipient: bitcoin::Address<bitcoin::address::NetworkUnchecked>,
    target: bitcoin::Amount,
    #[serde(with = "time::serde::rfc3339")]
    expiry: crate::TStamp,
    #[serde(default)]
    wallet_key: Option<String>,
    #[serde(default)]
    reclaim: Option<MintReclaimDBEntry>,
    #[serde(default)]
    reserve: Option<onchain::ReserveMint>,
    status: MintStatusDBEntry,
}
impl From<onchain::MintOperation> for OnChainMintOperationDBEntry {
    fn from(op: onchain::MintOperation) -> Self {
        Self {
            qid: op.qid,
            kid: op.kid,
            recipient: op.recipient,
            target: op.target,
            expiry: op.expiry,
            wallet_key: op.wallet_key.map(|key| key.to_string()),
            reclaim: op.reclaim.map(Into::into),
            reserve: op.reserve,
            status: op.status.into(),
        }
    }
}
impl From<OnChainMintOperationDBEntry> for onchain::MintOperation {
    fn from(op: OnChainMintOperationDBEntry) -> Self {
        Self {
            qid: op.qid,
            kid: op.kid,
            recipient: op.recipient,
            target: op.target,
            expiry: op.expiry,
            wallet_key: op
                .wallet_key
                .map(|key| secp256k1::PublicKey::from_str(&key).expect("wallet_key <--> String")),
            reclaim: op.reclaim.map(Into::into),
            reserve: op.reserve,
            status: op.status.into(),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct OnChainDeniedMeltOpDbEntry {
    id: RecordId,
    inputs: bitcoin::Amount,
    #[serde(with = "time::serde::rfc3339")]
    created: TStamp,
}
impl From<onchain::DeniedMeltOperation> for OnChainDeniedMeltOpDbEntry {
    fn from(op: onchain::DeniedMeltOperation) -> Self {
        Self {
            id: RecordId::from_table_key(DBOnChain::DENIED_TABLE, op.qid),
            inputs: op.inputs,
            created: op.created,
        }
    }
}
impl From<OnChainDeniedMeltOpDbEntry> for onchain::DeniedMeltOperation {
    fn from(db: OnChainDeniedMeltOpDbEntry) -> Self {
        let qid = Uuid::try_from(db.id.key().clone()).expect("key is a uuid");
        Self {
            qid,
            inputs: db.inputs,
            created: db.created,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "status")]
enum MeltStatusDBEntry {
    Pending,
    Paid { tx: String },
    Expired,
    Canceled,
}
impl From<onchain::MeltStatus> for MeltStatusDBEntry {
    fn from(s: onchain::MeltStatus) -> Self {
        match s {
            onchain::MeltStatus::Pending => MeltStatusDBEntry::Pending,
            onchain::MeltStatus::Paid { tx } => MeltStatusDBEntry::Paid { tx: tx.to_string() },
            onchain::MeltStatus::Expired => MeltStatusDBEntry::Expired,
            onchain::MeltStatus::Canceled => MeltStatusDBEntry::Canceled,
        }
    }
}
impl From<MeltStatusDBEntry> for onchain::MeltStatus {
    fn from(s: MeltStatusDBEntry) -> Self {
        match s {
            MeltStatusDBEntry::Pending => onchain::MeltStatus::Pending,
            MeltStatusDBEntry::Paid { tx } => onchain::MeltStatus::Paid {
                tx: bitcoin::Txid::from_str(&tx).expect("tx <--> String"),
            },
            MeltStatusDBEntry::Expired => onchain::MeltStatus::Expired,
            MeltStatusDBEntry::Canceled => onchain::MeltStatus::Canceled,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct OnChainMeltOpDbEntry {
    id: RecordId,
    address: String,
    available: u64,
    target: bitcoin::Amount,
    fees: u64,
    #[serde(default)]
    credit_fee: u64,
    #[serde(with = "time::serde::rfc3339")]
    expiry: TStamp,
    commitment: Option<String>,
    #[serde(default)]
    exchange: Option<onchain::CreditExchange>,
    input_ys: Vec<String>,
    fp_digest: [u8; 32],
    status: MeltStatusDBEntry,
    wallet_key: String,
}
impl From<OnChainMeltOpDbEntry> for onchain::MeltOperation {
    fn from(entry: OnChainMeltOpDbEntry) -> Self {
        Self {
            qid: Uuid::try_from(entry.id.key().clone()).expect("key is a uuid"),
            address: entry.address,
            available: entry.available,
            target: entry.target,
            fees: entry.fees,
            credit_fee: entry.credit_fee,
            exchange: entry.exchange,
            expiry: entry.expiry,
            status: entry.status.into(),
            commitment: entry.commitment.map(|c| {
                secp256k1::schnorr::Signature::from_str(&c).expect("commitment <--> String")
            }),
            wallet_key: cashu::PublicKey::from_str(&entry.wallet_key)
                .expect("wallet_key <--> String"),
            input_ys: entry
                .input_ys
                .into_iter()
                .map(|s| cashu::PublicKey::from_str(&s).expect("input_ys <--> String"))
                .collect(),
            fp_digest: entry.fp_digest,
        }
    }
}
fn convert_to_onchainmeltop(op: onchain::MeltOperation, table: &str) -> OnChainMeltOpDbEntry {
    let id = RecordId::from_table_key(table, op.qid);
    OnChainMeltOpDbEntry {
        id,
        address: op.address,
        available: op.available,
        target: op.target,
        fees: op.fees,
        credit_fee: op.credit_fee,
        exchange: op.exchange,
        expiry: op.expiry,
        commitment: op.commitment.map(|c| c.to_string()),
        input_ys: op.input_ys.into_iter().map(|y| y.to_string()).collect(),
        fp_digest: op.fp_digest,
        status: op.status.into(),
        wallet_key: op.wallet_key.to_string(),
    }
}

///////////////////////////////////////////////////////////////////////////////// OnChain DB
#[derive(Debug, Clone)]
pub struct DBOnChain {
    db: Surreal<Any>,
}

impl DBOnChain {
    const MELTS_TABLE: &'static str = "onchain_melts";
    const MINTS_TABLE: &'static str = "onchain_mints";
    const DENIED_TABLE: &'static str = "onchain_denied";
    const MIGRATION_KEY: &'static str = "onchain";
    const MELTS_GUARD_TABLE: &'static str = "onchain_melts_guard";

    pub async fn new(config: surreal::DBConnConfig) -> SurrealResult<Self> {
        let db_connection = Surreal::<Any>::init();
        db_connection.connect(config.connection).await?;
        db_connection.use_ns(config.namespace).await?;
        db_connection.use_db(config.database).await?;
        Ok(Self { db: db_connection })
    }

    async fn meltops_mark_expired(&self, now: TStamp) -> SurrealResult<()> {
        self.db
            .query(
                "
            UPDATE type::table($table)
            SET status = $expired
            WHERE status != $expired AND expiry < $now
            ",
            )
            .bind(("table", Self::MELTS_TABLE))
            .bind(("expired", MeltStatusDBEntry::Expired))
            .bind(("now", bcr_wdc_utils::surreal::tstamp_param(now)))
            .await?;
        Ok(())
    }

    pub async fn dump_mintops(&self) -> Result<Vec<onchain::MintOperation>> {
        let entries: Vec<OnChainMintOperationDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table)")
            .bind(("table", Self::MINTS_TABLE))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        let ops = entries
            .into_iter()
            .map(onchain::MintOperation::from)
            .collect();
        Ok(ops)
    }

    pub async fn dump_meltops(&self) -> Result<Vec<onchain::MeltOperation>> {
        let entries: Vec<OnChainMeltOpDbEntry> = self
            .db
            .query("SELECT * FROM type::table($table)")
            .bind(("table", Self::MELTS_TABLE))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        let ops = entries
            .into_iter()
            .map(onchain::MeltOperation::from)
            .collect();
        Ok(ops)
    }

    pub async fn dump_denied_meltops(&self) -> Result<Vec<onchain::DeniedMeltOperation>> {
        let entries: Vec<OnChainDeniedMeltOpDbEntry> = self
            .db
            .query("SELECT * FROM type::table($table)")
            .bind(("table", Self::DENIED_TABLE))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        let ops = entries
            .into_iter()
            .map(onchain::DeniedMeltOperation::from)
            .collect();
        Ok(ops)
    }

    pub async fn is_migrated(&self) -> Result<bool> {
        is_marked_migrated(&self.db, Self::MIGRATION_KEY).await
    }
    pub async fn mark_migrated(&self) -> Result<()> {
        mark_migrated(&self.db, Self::MIGRATION_KEY).await
    }
}

#[async_trait]
impl onchain::Repository for DBOnChain {
    async fn store_mintop(&self, op: onchain::MintOperation) -> Result<()> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        let rid = RecordId::from_table_key(Self::MINTS_TABLE, op.qid);
        let db_op = OnChainMintOperationDBEntry::from(op);
        let _: Option<OnChainMintOperationDBEntry> = self
            .db
            .insert(rid)
            .content(db_op)
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(())
    }

    async fn load_mintop(&self, qid: Uuid) -> Result<onchain::MintOperation> {
        let rid = RecordId::from_table_key(Self::MINTS_TABLE, qid);
        let result: Option<OnChainMintOperationDBEntry> = self
            .db
            .select(rid)
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?;
        result
            .map(Into::into)
            .ok_or_else(|| Error::ResourceNotFound(qid.to_string()))
    }

    async fn load_reserve_mintop(
        &self,
        reserve_id: Uuid,
    ) -> Result<Option<onchain::MintOperation>> {
        let entry: Option<OnChainMintOperationDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table) WHERE reserve.reserve_id = $reserve_id")
            .bind(("table", Self::MINTS_TABLE))
            .bind(("reserve_id", reserve_id))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(entry.map(Into::into))
    }

    async fn list_pending_mintops(&self) -> Result<Vec<Uuid>> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        let entry: Vec<Uuid> = self
            .db
            .query("SELECT qid FROM type::table($table) WHERE status.status == $status")
            .bind(("table", Self::MINTS_TABLE))
            .bind(("status", onchain::MintStatusDiscriminants::Pending))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take("qid")
            .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(entry)
    }

    async fn start_mint_reclaim(&self, qid: Uuid, reclaim: onchain::MintReclaim) -> Result<()> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        let entry: Option<OnChainMintOperationDBEntry> = self
            .db
            .query("UPDATE $rid SET reclaim = $reclaim WHERE !reclaim")
            .bind(("rid", RecordId::from_table_key(Self::MINTS_TABLE, qid)))
            .bind(("reclaim", MintReclaimDBEntry::from(reclaim)))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        if entry.is_none() {
            return Err(Error::InvalidInput(format!(
                "mintop {qid} cannot start a reclaim"
            )));
        }
        Ok(())
    }

    async fn finish_mint_reclaim(&self, qid: Uuid) -> Result<()> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        self.db
            .query("UPDATE $rid SET reclaim = NONE")
            .bind(("rid", RecordId::from_table_key(Self::MINTS_TABLE, qid)))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .check()
            .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(())
    }

    async fn list_unfinished_mint_reclaims(&self) -> Result<Vec<Uuid>> {
        self.db
            .query("SELECT qid FROM type::table($table) WHERE reclaim")
            .bind(("table", Self::MINTS_TABLE))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take("qid")
            .map_err(|e| Error::DB(anyhow!(e)))
    }

    async fn update_mintop_status(&self, qid: Uuid, status: onchain::MintStatus) -> Result<()> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        let rid = RecordId::from_table_key(Self::MINTS_TABLE, qid);
        let db_status = MintStatusDBEntry::from(status);
        let entry: Option<OnChainMintOperationDBEntry> = self
            .db
            .query("UPDATE $rid SET status = $status")
            .bind(("rid", rid))
            .bind(("status", db_status))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        if entry.is_none() {
            return Err(Error::ResourceNotFound(qid.to_string()));
        }
        Ok(())
    }

    async fn store_meltop(&self, op: onchain::MeltOperation, now: TStamp) -> Result<()> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        self.meltops_mark_expired(now)
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?;
        let entry = convert_to_onchainmeltop(op, Self::MELTS_TABLE);
        let mut query = self
            .db
            .query(
                "
            BEGIN;
            LET $noys = array::is_empty(
                SELECT input_ys
                FROM type::table($table)
                WHERE
                    status.status = $status
                    AND
                    !array::is_empty(array::intersect(input_ys, $input_ys))

            );
            if $noys {
                INSERT $content
            };
            SELECT * FROM $newrid;
            COMMIT
            ",
            )
            .bind(("table", Self::MELTS_TABLE))
            .bind(("status", onchain::MeltStatusDiscriminants::Pending))
            .bind(("input_ys", entry.input_ys.clone()))
            .bind(("newrid", entry.id.clone()))
            .bind(("content", entry))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?;
        let inserted: Option<OnChainMeltOpDbEntry> = query
            .take(query.num_statements() - 1)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        if inserted.is_none() {
            Err(Error::InvalidInput(String::from(
                "meltop: inputs already locked in",
            )))
        } else {
            Ok(())
        }
    }

    async fn reserve_meltop(
        &self,
        op: onchain::MeltOperation,
        now: TStamp,
        reserve: bitcoin::Amount,
    ) -> Result<bitcoin::Amount> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        self.meltops_mark_expired(now)
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?;
        let outflow = op
            .outflow()
            .ok_or_else(|| Error::InvalidInput(String::from("meltop: fees exceed inputs")))?;
        let entry = convert_to_onchainmeltop(op, Self::MELTS_TABLE);
        let mut query = self
            .db
            .query(
                "
            BEGIN;
            UPSERT $guard SET seq = (seq ?? 0) + 1;
            LET $committed = $outflow + math::sum(
                SELECT VALUE available - fees
                FROM type::table($table)
                WHERE status.status = $status
            );
            LET $locked = !array::is_empty(
                SELECT VALUE id
                FROM type::table($table)
                WHERE
                    status.status = $status
                    AND
                    !array::is_empty(array::intersect(input_ys, $input_ys))
            );
            IF !$locked AND $committed <= $reserve {
                INSERT $content
            };
            $locked;
            $committed;
            COMMIT
            ",
            )
            .bind((
                "guard",
                RecordId::from_table_key(Self::MELTS_GUARD_TABLE, "reserve"),
            ))
            .bind(("table", Self::MELTS_TABLE))
            .bind(("status", onchain::MeltStatusDiscriminants::Pending))
            .bind(("input_ys", entry.input_ys.clone()))
            .bind(("outflow", outflow.to_sat()))
            .bind(("reserve", reserve.to_sat()))
            .bind(("content", entry))
            .await
            .map_err(surreal_tx_error)?;
        let num_statements = query.num_statements();
        let locked: Option<bool> = query.take(num_statements - 2).map_err(surreal_tx_error)?;
        let committed: Option<u64> = query.take(num_statements - 1).map_err(surreal_tx_error)?;
        if locked.unwrap_or(true) {
            return Err(Error::InvalidInput(String::from(
                "meltop: inputs already locked in",
            )));
        }
        committed
            .map(bitcoin::Amount::from_sat)
            .ok_or_else(|| Error::DB(anyhow!("missing committed meltops outflow")))
    }

    async fn set_meltop_commitment(
        &self,
        qid: Uuid,
        commitment: secp256k1::schnorr::Signature,
        exchange: Option<onchain::CreditExchange>,
    ) -> Result<()> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        let rid = RecordId::from_table_key(Self::MELTS_TABLE, qid);
        let entry: Option<OnChainMeltOpDbEntry> = self
            .db
            .query("UPDATE $rid SET commitment = $commitment, exchange = $exchange WHERE status.status = $status")
            .bind(("rid", rid))
            .bind(("commitment", commitment.to_string()))
            .bind(("exchange", exchange))
            .bind(("status", onchain::MeltStatusDiscriminants::Pending))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        if entry.is_none() {
            return Err(Error::ResourceNotFound(qid.to_string()));
        }
        Ok(())
    }

    async fn load_meltop(&self, qid: Uuid) -> Result<onchain::MeltOperation> {
        let rid = RecordId::from_table_key(Self::MELTS_TABLE, qid);
        let result: OnChainMeltOpDbEntry = self
            .db
            .select(rid)
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .ok_or_else(|| Error::ResourceNotFound(qid.to_string()))?;
        Ok(result.into())
    }

    async fn update_meltop_status(&self, qid: Uuid, status: onchain::MeltStatus) -> Result<()> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        let rid = RecordId::from_table_key(Self::MELTS_TABLE, qid);
        let entry: Option<OnChainMeltOpDbEntry> = self
            .db
            .query("UPDATE $rid SET status = $status")
            .bind(("rid", rid))
            .bind(("status", MeltStatusDBEntry::from(status)))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        if entry.is_none() {
            return Err(Error::ResourceNotFound(qid.to_string()));
        }
        Ok(())
    }

    async fn list_pending_meltops(&self, now: TStamp) -> Result<Vec<Uuid>> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        self.meltops_mark_expired(now)
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?;
        let entries: Vec<RecordId> = self
            .db
            .query("SELECT id FROM type::table($table) WHERE status.status = $status")
            .bind(("table", Self::MELTS_TABLE))
            .bind(("status", onchain::MeltStatusDiscriminants::Pending))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take("id")
            .map_err(|e| Error::DB(anyhow!(e)))?;
        let ids = entries
            .into_iter()
            .map(|id| Uuid::try_from(id.key().clone()).expect("key is a uuid"))
            .collect();
        Ok(ids)
    }

    async fn store_denied_meltop(&self, op: onchain::DeniedMeltOperation) -> Result<()> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        let entry = OnChainDeniedMeltOpDbEntry::from(op);
        let _: Option<OnChainDeniedMeltOpDbEntry> = self
            .db
            .insert(entry.id.clone())
            .content(entry)
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(())
    }

    async fn list_denied_meltops(&self) -> Result<Vec<onchain::DeniedMeltOperation>> {
        let entries: Vec<OnChainDeniedMeltOpDbEntry> = self
            .db
            .query("SELECT * FROM type::table($table)")
            .bind(("table", Self::DENIED_TABLE))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        let meltops = entries.into_iter().map(Into::into).collect();
        Ok(meltops)
    }

    async fn delete_denied_meltop(&self, qid: Uuid) -> Result<()> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        let rid = RecordId::from_table_key(Self::DENIED_TABLE, qid);
        let _: Option<OnChainDeniedMeltOpDbEntry> = self
            .db
            .delete(rid)
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(())
    }
}

///////////////////////////////////////////////////////////////////////////////// Ebill DB
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EbillMintOpDBEntry {
    id: RecordId,
    kid: cashu::Id,
    pub_key: cashu::PublicKey,
    target: u64,
    minted: u64,
    bill_id: core::BillId,
    #[serde(default)]
    fee: u64,
}

fn convert_to_ebillmintopdbentry(entry: ebill::MintOperation, table: &str) -> EbillMintOpDBEntry {
    let ebill::MintOperation {
        uid,
        kid,
        pub_key,
        target,
        minted,
        bill_id,
        fee,
    } = entry;
    let id = RecordId::from_table_key(table, uid);
    EbillMintOpDBEntry {
        id,
        kid,
        pub_key,
        target,
        minted,
        bill_id,
        fee,
    }
}

impl std::convert::From<EbillMintOpDBEntry> for ebill::MintOperation {
    fn from(entry: EbillMintOpDBEntry) -> Self {
        let key = entry.id.key();
        let uid = Uuid::try_from(key.clone()).expect("key is a uuid");
        Self {
            uid,
            kid: entry.kid,
            pub_key: entry.pub_key,
            target: entry.target,
            minted: entry.minted,
            bill_id: entry.bill_id,
            fee: entry.fee,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DBEbill {
    pub(super) db: Surreal<surrealdb::engine::any::Any>,
}

impl DBEbill {
    const MINT_OPS: &'static str = "mint_ops";
    const MIGRATION_KEY: &'static str = "ebill";

    pub async fn new(cfg: surreal::DBConnConfig) -> SurrealResult<Self> {
        let db_connection = Surreal::<Any>::init();
        db_connection.connect(cfg.connection).await?;
        db_connection.use_ns(cfg.namespace).await?;
        db_connection.use_db(cfg.database).await?;
        Ok(Self { db: db_connection })
    }

    pub async fn dump(&self) -> Result<Vec<ebill::MintOperation>> {
        let ops: Vec<EbillMintOpDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table)")
            .bind(("table", Self::MINT_OPS))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        let ops = ops.into_iter().map(ebill::MintOperation::from).collect();
        Ok(ops)
    }

    pub async fn is_migrated(&self) -> Result<bool> {
        is_marked_migrated(&self.db, Self::MIGRATION_KEY).await
    }
    pub async fn mark_migrated(&self) -> Result<()> {
        mark_migrated(&self.db, Self::MIGRATION_KEY).await
    }
}

#[async_trait]
impl ebill::Repository for DBEbill {
    async fn mint_store(&self, mint_op: ebill::MintOperation) -> Result<()> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        let uid = mint_op.uid;
        // no unique index on bill_id here, one mint operation per bill is checked up front
        if ebill::Repository::mint_lookup_by_bill(self, mint_op.bill_id.clone())
            .await?
            .is_some()
        {
            return Err(Error::AlreadyExists(format!(
                "mintop for bill {}",
                mint_op.bill_id
            )));
        }
        let entry = convert_to_ebillmintopdbentry(mint_op, Self::MINT_OPS);
        let res: SurrealResult<Option<EbillMintOpDBEntry>> =
            self.db.insert(&entry.id).content(entry).await;
        match res {
            Ok(..) => Ok(()),
            Err(SurrealError::Db(SurrealDBError::RecordExists { .. })) => {
                Err(Error::AlreadyExists(format!("mintop {uid}")))
            }
            Err(e) => Err(Error::DB(anyhow!(e))),
        }
    }

    async fn mint_load(&self, uid: Uuid) -> Result<ebill::MintOperation> {
        let rid = RecordId::from_table_key(Self::MINT_OPS, uid);
        let res: SurrealResult<Option<EbillMintOpDBEntry>> = self.db.select(rid).await;
        match res {
            Ok(Some(entry)) => Ok(ebill::MintOperation::from(entry)),
            Ok(None) => Err(Error::ResourceNotFound(uid.to_string())),
            Err(e) => Err(Error::DB(anyhow!(e))),
        }
    }

    async fn mint_lookup_by_bill(
        &self,
        bill_id: core::BillId,
    ) -> Result<Option<ebill::MintOperation>> {
        let ops: Vec<EbillMintOpDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table) WHERE bill_id == $bill_id LIMIT 1")
            .bind(("table", Self::MINT_OPS))
            .bind(("bill_id", bill_id))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(ops.into_iter().next().map(ebill::MintOperation::from))
    }

    async fn mint_list(&self, kid: cashu::Id) -> Result<Vec<ebill::MintOperation>> {
        let ops: Vec<EbillMintOpDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table) WHERE kid == $kid")
            .bind(("table", Self::MINT_OPS))
            .bind(("kid", kid))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;

        let ops = ops.into_iter().map(ebill::MintOperation::from).collect();
        Ok(ops)
    }
    async fn mint_update_field(&self, uid: Uuid, old: u64, new: u64) -> Result<()> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        let rid = RecordId::from_table_key(Self::MINT_OPS, uid);
        let before: Option<EbillMintOpDBEntry> = self
            .db
            .query("UPDATE $rid SET minted = $new WHERE minted == $old RETURN BEFORE")
            .bind(("rid", rid))
            .bind(("new", new))
            .bind(("old", old))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        let Some(before) = before else {
            return Err(Error::InvalidInput(format!(
                "mintop {uid} and {old} amount not found"
            )));
        };
        debug_assert_eq!(before.minted, old, "Minted amount did not match for {uid}");
        if before.minted != old {
            tracing::error!(
                "mintop {uid}: amount did not match expected {old}, got {}",
                before.minted,
            );
        }
        Ok(())
    }
}

//////////////////////////////////////////////////////////////////////////////// Foreign DB
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct ForeignProofDBEntry {
    id: RecordId,
    proof: cashu::Proof,
    // storing as String, otherwise array::group() merges them into one entry
    mint_id: String,
}

async fn foreign_mint_ids(
    db: &Surreal<Any>,
    table: &'static str,
) -> Result<Vec<secp256k1::PublicKey>> {
    #[derive(Debug, Default, Clone, serde::Deserialize)]
    struct MintIdEntries {
        mint_id: Vec<String>,
    }
    let entries: Option<MintIdEntries> = db
        .query("SELECT array::group(mint_id) AS mint_id FROM type::table($table) GROUP ALL")
        .bind(("table", table))
        .await
        .map_err(|e| Error::DB(anyhow!(e)))?
        .take(0)
        .map_err(|e| Error::DB(anyhow!(e)))?;
    let mint_ids: Vec<secp256k1::PublicKey> = entries
        .unwrap_or_default()
        .mint_id
        .into_iter()
        .map(|m| secp256k1::PublicKey::from_str(&m).expect("mint_id <--> String"))
        .collect();
    Ok(mint_ids)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct ForeignOnlineHtlcProofDBEntry {
    id: RecordId,
    proof: cashu::Proof,
    mint_id: secp256k1::PublicKey,
    hash: Sha256Hash,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct ForeignIssuedProofDBEntry {
    id: RecordId,
    proof: cashu::Proof,
    hash: Sha256Hash,
    locktime: i64,
}

#[derive(Debug, Clone)]
pub struct DBForeignOnline {
    db: Surreal<Any>,
}

impl DBForeignOnline {
    const FOREIGNS_TABLE: &'static str = "online-foreigns";
    const HTLCS_TABLE: &'static str = "online-htlcs";
    const ISSUED_TABLE: &'static str = "online-issued";
    const MIGRATION_KEY: &'static str = "foreign_online";

    pub async fn new(config: surreal::DBConnConfig) -> SurrealResult<Self> {
        let db_connection = Surreal::<Any>::init();
        db_connection.connect(config.connection).await?;
        db_connection.use_ns(config.namespace).await?;
        db_connection.use_db(config.database).await?;
        Ok(Self { db: db_connection })
    }

    /// All settled foreign proofs, with the mint they come from.
    pub async fn dump_proofs(&self) -> Result<Vec<(secp256k1::PublicKey, cashu::Proof)>> {
        let entries: Vec<ForeignProofDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table)")
            .bind(("table", Self::FOREIGNS_TABLE))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        entries
            .into_iter()
            .map(|entry| {
                let mint_id = secp256k1::PublicKey::from_str(&entry.mint_id)
                    .map_err(|e| Error::DB(anyhow!(e)))?;
                Ok((mint_id, entry.proof))
            })
            .collect()
    }

    /// All HTLC-locked foreign proofs, with their mint and hash lock.
    pub async fn dump_htlcs(
        &self,
    ) -> Result<Vec<(secp256k1::PublicKey, Sha256Hash, cashu::Proof)>> {
        let entries: Vec<ForeignOnlineHtlcProofDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table)")
            .bind(("table", Self::HTLCS_TABLE))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        let htlcs = entries
            .into_iter()
            .map(|entry| (entry.mint_id, entry.hash, entry.proof))
            .collect();
        Ok(htlcs)
    }

    /// All issued exchange proofs, with their hash lock and locktime.
    pub async fn dump_issued(&self) -> Result<Vec<(Sha256Hash, TStamp, cashu::Proof)>> {
        let entries: Vec<ForeignIssuedProofDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table)")
            .bind(("table", Self::ISSUED_TABLE))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        entries
            .into_iter()
            .map(|entry| {
                let locktime = TStamp::from_unix_timestamp(entry.locktime)
                    .map_err(|e| Error::DB(anyhow!(e)))?;
                Ok((entry.hash, locktime, entry.proof))
            })
            .collect()
    }

    pub async fn is_migrated(&self) -> Result<bool> {
        is_marked_migrated(&self.db, Self::MIGRATION_KEY).await
    }
    pub async fn mark_migrated(&self) -> Result<()> {
        mark_migrated(&self.db, Self::MIGRATION_KEY).await
    }
}
#[async_trait]
impl foreign::OnlineRepository for DBForeignOnline {
    async fn store(&self, mint_id: secp256k1::PublicKey, proofs: Vec<cashu::Proof>) -> Result<()> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        let mut entries: Vec<ForeignProofDBEntry> = Vec::with_capacity(proofs.len());
        for proof in proofs.into_iter() {
            let rid = RecordId::from_table_key(Self::FOREIGNS_TABLE, proof.y()?.to_string());
            entries.push(ForeignProofDBEntry {
                id: rid,
                proof,
                mint_id: mint_id.to_string(),
            });
        }
        let _: Vec<ForeignProofDBEntry> = self
            .db
            .insert(Self::FOREIGNS_TABLE)
            .content(entries)
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(())
    }

    async fn list(&self, mint_id: secp256k1::PublicKey) -> Result<Vec<cashu::Proof>> {
        let entries: Vec<ForeignProofDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table) WHERE mint_id == $mint_id")
            .bind(("table", Self::FOREIGNS_TABLE))
            .bind(("mint_id", mint_id.to_string()))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        let proofs = entries.into_iter().map(|entry| entry.proof).collect();
        Ok(proofs)
    }

    async fn list_foreign_pks(&self) -> Result<Vec<secp256k1::PublicKey>> {
        foreign_mint_ids(&self.db, Self::FOREIGNS_TABLE).await
    }

    async fn store_htlc(
        &self,
        mint_id: secp256k1::PublicKey,
        hash: Sha256Hash,
        proofs: Vec<cashu::Proof>,
    ) -> Result<()> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        let mut entries: Vec<ForeignOnlineHtlcProofDBEntry> = Vec::with_capacity(proofs.len());
        for proof in proofs {
            let id = RecordId::from_table_key(Self::HTLCS_TABLE, proof.y()?.to_string());
            let entry = ForeignOnlineHtlcProofDBEntry {
                hash,
                id,
                proof,
                mint_id,
            };
            entries.push(entry);
        }
        let _: Vec<ForeignOnlineHtlcProofDBEntry> = self
            .db
            .insert(Self::HTLCS_TABLE)
            .content(entries)
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(())
    }

    async fn search_htlc(
        &self,
        hash: &Sha256Hash,
    ) -> Result<Vec<(secp256k1::PublicKey, cashu::Proof)>> {
        let htlcs: Vec<ForeignOnlineHtlcProofDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table) WHERE hash = $hash")
            .bind(("table", Self::HTLCS_TABLE))
            .bind(("hash", *hash))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        let ret_val = htlcs
            .into_iter()
            .map(|ForeignOnlineHtlcProofDBEntry { proof, mint_id, .. }| (mint_id, proof))
            .collect();
        Ok(ret_val)
    }

    async fn remove_htlcs(&self, ys: &[cashu::PublicKey]) -> Result<()> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        for y in ys {
            let rid = RecordId::from_table_key(Self::HTLCS_TABLE, y.to_string());
            let _: Option<ForeignOnlineHtlcProofDBEntry> = self
                .db
                .delete(rid)
                .await
                .map_err(|e| Error::DB(anyhow!(e)))?;
        }
        Ok(())
    }

    async fn store_issued(
        &self,
        hash: Sha256Hash,
        locktime: TStamp,
        proofs: Vec<cashu::Proof>,
    ) -> Result<()> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        let mut entries: Vec<ForeignIssuedProofDBEntry> = Vec::with_capacity(proofs.len());
        for proof in proofs {
            let id = RecordId::from_table_key(Self::ISSUED_TABLE, proof.y()?.to_string());
            entries.push(ForeignIssuedProofDBEntry {
                id,
                proof,
                hash,
                locktime: locktime.unix_timestamp(),
            });
        }
        self.db
            .query("INSERT IGNORE $entries")
            .bind(("entries", entries))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .check()
            .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(())
    }

    async fn list_expired_issued(&self, now: TStamp) -> Result<Vec<cashu::Proof>> {
        let entries: Vec<ForeignIssuedProofDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table) WHERE locktime < $now")
            .bind(("table", Self::ISSUED_TABLE))
            .bind(("now", now.unix_timestamp()))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(entries.into_iter().map(|entry| entry.proof).collect())
    }

    async fn remove_issued(&self, ys: &[cashu::PublicKey]) -> Result<()> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        for y in ys {
            let rid = RecordId::from_table_key(Self::ISSUED_TABLE, y.to_string());
            let _: Option<ForeignIssuedProofDBEntry> = self
                .db
                .delete(rid)
                .await
                .map_err(|e| Error::DB(anyhow!(e)))?;
        }
        Ok(())
    }

    async fn remove_issued_by_hash(&self, hash: &Sha256Hash) -> Result<()> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        let _: Vec<ForeignIssuedProofDBEntry> = self
            .db
            .query("DELETE FROM type::table($table) WHERE hash = $hash")
            .bind(("table", Self::ISSUED_TABLE))
            .bind(("hash", *hash))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(())
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct ForeignFingerprintDBEntry {
    id: RecordId,
    amount: u64,
    keyset_id: cashu::Id,
    y: cashu::PublicKey,
    c: cashu::PublicKey,
    dleq: Option<cashu::ProofDleq>,
    mint_id: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct OfflineExchangeDBEntry {
    id: RecordId,
    exchange_digest: [u8; 32],
    alpha_id: String,
    evidence_digest: [u8; 32],
    expires_at: i64,
    proofs: Vec<cashu::Proof>,
}

impl From<OfflineExchangeDBEntry> for foreign::OfflineExchange {
    fn from(e: OfflineExchangeDBEntry) -> Self {
        Self {
            exchange_digest: e.exchange_digest,
            alpha_id: secp256k1::PublicKey::from_str(&e.alpha_id).expect("alpha_id <--> String"),
            evidence_digest: e.evidence_digest,
            expires_at: TStamp::from_unix_timestamp(e.expires_at).expect("expires_at <--> i64"),
            proofs: e.proofs,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DBForeignOffline {
    db: Surreal<Any>,
}

impl DBForeignOffline {
    const FPS_TABLE: &'static str = "offline-fps";
    const PROOFS_TABLE: &'static str = "offline-proofs";
    const REDEMPTIONS_TABLE: &'static str = "offline-redemptions";
    const EXCHANGES_TABLE: &'static str = "offline-exchanges";
    const MIGRATION_KEY: &'static str = "foreign_offline";

    fn exchange_rids(ys: &[cashu::PublicKey]) -> Vec<RecordId> {
        ys.iter()
            .map(|y| RecordId::from_table_key(Self::EXCHANGES_TABLE, y.to_string()))
            .collect()
    }

    pub async fn new(config: surreal::DBConnConfig) -> SurrealResult<Self> {
        let db_connection = Surreal::<Any>::init();
        db_connection.connect(config.connection).await?;
        db_connection.use_ns(config.namespace).await?;
        db_connection.use_db(config.database).await?;
        Ok(Self { db: db_connection })
    }

    /// All fingerprints not yet redeemed, with their hash and the mint they come from.
    pub async fn dump_fps(
        &self,
    ) -> Result<
        Vec<(
            Sha256Hash,
            secp256k1::PublicKey,
            wire_keys::ProofFingerprint,
        )>,
    > {
        #[derive(Debug, serde::Deserialize)]
        struct DumpedFingerprint {
            key: String,
            amount: u64,
            keyset_id: cashu::Id,
            y: cashu::PublicKey,
            c: cashu::PublicKey,
            dleq: Option<cashu::ProofDleq>,
            mint_id: String,
        }
        let entries: Vec<DumpedFingerprint> = self
            .db
            .query(
                "SELECT record::id(id) AS key, amount, keyset_id, y, c, dleq, mint_id
                FROM type::table($table)",
            )
            .bind(("table", Self::FPS_TABLE))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        entries
            .into_iter()
            .map(|entry| {
                let hash = Sha256Hash::from_str(&entry.key).map_err(|e| Error::DB(anyhow!(e)))?;
                let mint_id = secp256k1::PublicKey::from_str(&entry.mint_id)
                    .map_err(|e| Error::DB(anyhow!(e)))?;
                let fp = wire_keys::ProofFingerprint {
                    amount: entry.amount,
                    keyset_id: entry.keyset_id.into(),
                    y: *entry.y.deref(),
                    c: *entry.c.deref(),
                    dleq: entry.dleq,
                };
                Ok((hash, mint_id, fp))
            })
            .collect()
    }

    /// All unsettled foreign proofs, with the mint they come from.
    pub async fn dump_proofs(&self) -> Result<Vec<(secp256k1::PublicKey, cashu::Proof)>> {
        let entries: Vec<ForeignProofDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table)")
            .bind(("table", Self::PROOFS_TABLE))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        entries
            .into_iter()
            .map(|entry| {
                let mint_id = secp256k1::PublicKey::from_str(&entry.mint_id)
                    .map_err(|e| Error::DB(anyhow!(e)))?;
                Ok((mint_id, entry.proof))
            })
            .collect()
    }

    /// All claimed redemption digests.
    pub async fn dump_redemptions(&self) -> Result<Vec<[u8; 32]>> {
        let keys: Vec<String> = self
            .db
            .query("SELECT VALUE record::id(id) FROM type::table($table)")
            .bind(("table", Self::REDEMPTIONS_TABLE))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        keys.into_iter()
            .map(|key| {
                let hash = Sha256Hash::from_str(&key).map_err(|e| Error::DB(anyhow!(e)))?;
                Ok(hash.to_byte_array())
            })
            .collect()
    }

    /// All reserved exchanges, each with the ys it holds.
    /// SurrealDB keeps one copy of the exchange per y: they are grouped by digest.
    pub async fn dump_exchanges(
        &self,
    ) -> Result<Vec<(foreign::OfflineExchange, Vec<cashu::PublicKey>)>> {
        #[derive(Debug, serde::Deserialize)]
        struct DumpedExchange {
            key: String,
            exchange_digest: [u8; 32],
            alpha_id: String,
            evidence_digest: [u8; 32],
            expires_at: i64,
            proofs: Vec<cashu::Proof>,
        }
        let entries: Vec<DumpedExchange> = self
            .db
            .query(
                "SELECT record::id(id) AS key, exchange_digest, alpha_id, evidence_digest,
                    expires_at, proofs
                FROM type::table($table)",
            )
            .bind(("table", Self::EXCHANGES_TABLE))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        let mut exchanges: Vec<(foreign::OfflineExchange, Vec<cashu::PublicKey>)> = Vec::new();
        let mut by_digest: std::collections::HashMap<[u8; 32], usize> =
            std::collections::HashMap::new();
        for entry in entries {
            let y = cashu::PublicKey::from_str(&entry.key).map_err(|e| Error::DB(anyhow!(e)))?;
            if let Some(idx) = by_digest.get(&entry.exchange_digest) {
                exchanges[*idx].1.push(y);
                continue;
            }
            by_digest.insert(entry.exchange_digest, exchanges.len());
            let alpha_id = secp256k1::PublicKey::from_str(&entry.alpha_id)
                .map_err(|e| Error::DB(anyhow!(e)))?;
            let expires_at =
                TStamp::from_unix_timestamp(entry.expires_at).map_err(|e| Error::DB(anyhow!(e)))?;
            let exchange = foreign::OfflineExchange {
                exchange_digest: entry.exchange_digest,
                alpha_id,
                evidence_digest: entry.evidence_digest,
                expires_at,
                proofs: entry.proofs,
            };
            exchanges.push((exchange, vec![y]));
        }
        Ok(exchanges)
    }

    pub async fn is_migrated(&self) -> Result<bool> {
        is_marked_migrated(&self.db, Self::MIGRATION_KEY).await
    }
    pub async fn mark_migrated(&self) -> Result<()> {
        mark_migrated(&self.db, Self::MIGRATION_KEY).await
    }
}

#[async_trait]
impl foreign::OfflineRepository for DBForeignOffline {
    async fn search_fp(
        &self,
        hash: &Sha256Hash,
    ) -> Result<Option<(secp256k1::PublicKey, wire_keys::ProofFingerprint)>> {
        let rid = RecordId::from_table_key(Self::FPS_TABLE, hash.to_string());
        let entry: Option<ForeignFingerprintDBEntry> = self
            .db
            .select(rid)
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?;
        let Some(entry) = entry else {
            return Ok(None);
        };
        let fp = wire_keys::ProofFingerprint {
            amount: entry.amount,
            keyset_id: entry.keyset_id.into(),
            y: *entry.y.deref(),
            c: *entry.c.deref(),
            dleq: entry.dleq,
        };
        let mint_id = secp256k1::PublicKey::from_str(&entry.mint_id).expect("mint_id <--> String");
        Ok(Some((mint_id, fp)))
    }

    async fn remove_fps(&self, ys: &[cashu::PublicKey]) -> Result<()> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        let _: Vec<ForeignFingerprintDBEntry> = self
            .db
            .query("DELETE FROM type::table($table) WHERE array::any($ys, y)")
            .bind(("table", Self::FPS_TABLE))
            .bind(("ys", ys.to_vec()))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(())
    }
    async fn store_proofs(
        &self,
        mint_id: secp256k1::PublicKey,
        proofs: Vec<cashu::Proof>,
    ) -> Result<()> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        let mut entries: Vec<ForeignProofDBEntry> = Vec::with_capacity(proofs.len());
        for proof in proofs.into_iter() {
            let rid = RecordId::from_table_key(Self::PROOFS_TABLE, proof.y()?.to_string());
            let entry = ForeignProofDBEntry {
                id: rid,
                proof,
                mint_id: mint_id.to_string(),
            };
            entries.push(entry);
        }
        let _: Vec<ForeignProofDBEntry> = self
            .db
            .insert(Self::PROOFS_TABLE)
            .content(entries)
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(())
    }

    async fn load_proofs(&self, mint_id: secp256k1::PublicKey) -> Result<Vec<cashu::Proof>> {
        let entries: Vec<ForeignProofDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table) WHERE mint_id = $mint_id")
            .bind(("table", Self::PROOFS_TABLE))
            .bind(("mint_id", mint_id.to_string()))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        let mut ret_val = Vec::with_capacity(entries.len());
        for entry in entries {
            ret_val.push(entry.proof);
        }
        Ok(ret_val)
    }

    async fn remove_proofs(&self, ys: &[cashu::PublicKey]) -> Result<()> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        // records are keyed by y: a stored cashu::Proof has no y field to filter on
        let rids: Vec<RecordId> = ys
            .iter()
            .map(|y| RecordId::from_table_key(Self::PROOFS_TABLE, y.to_string()))
            .collect();
        let _: Vec<ForeignProofDBEntry> = self
            .db
            .query("DELETE $rids")
            .bind(("rids", rids))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(())
    }
    async fn list_foreign_pks(&self) -> Result<Vec<secp256k1::PublicKey>> {
        foreign_mint_ids(&self.db, Self::PROOFS_TABLE).await
    }

    async fn claim_redemption(&self, digest: [u8; 32]) -> Result<bool> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        let key = Sha256Hash::from_byte_array(digest).to_string();
        let rid = RecordId::from_table_key(Self::REDEMPTIONS_TABLE, key);
        // The upsert is the claim: no prior state means this call took it, unraced.
        let before: Option<ForeignRedemptionDBEntry> = self
            .db
            .query("UPSERT $rid SET claimed = true RETURN BEFORE")
            .bind(("rid", rid))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(before.is_none())
    }

    async fn reserve_exchange(
        &self,
        exchange: foreign::OfflineExchange,
        fps: Vec<wire_keys::ProofFingerprint>,
        hashes: Vec<Sha256Hash>,
    ) -> Result<bool> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        let ys: Vec<cashu::PublicKey> = fps.iter().map(|fp| fp.y.into()).collect();
        let fp_entries: Vec<ForeignFingerprintDBEntry> = hashes
            .into_iter()
            .zip(fps)
            .map(|(hash, fp)| ForeignFingerprintDBEntry {
                id: RecordId::from_table_key(Self::FPS_TABLE, hash.to_string()),
                amount: fp.amount,
                keyset_id: fp.keyset_id.into(),
                y: cashu::PublicKey::from(fp.y),
                c: cashu::PublicKey::from(fp.c),
                dleq: fp.dleq,
                mint_id: exchange.alpha_id.to_string(),
            })
            .collect();
        let entries: Vec<OfflineExchangeDBEntry> = Self::exchange_rids(&ys)
            .into_iter()
            .map(|id| OfflineExchangeDBEntry {
                id,
                exchange_digest: exchange.exchange_digest,
                alpha_id: exchange.alpha_id.to_string(),
                evidence_digest: exchange.evidence_digest,
                expires_at: exchange.expires_at.unix_timestamp(),
                proofs: exchange.proofs.clone(),
            })
            .collect();
        let errors = self
            .db
            .query(
                "
                BEGIN;
                    INSERT $entries RETURN NONE;
                    INSERT $fps RETURN NONE;
                COMMIT;
                ",
            )
            .bind(("entries", entries))
            .bind(("fps", fp_entries))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take_errors();
        if errors.is_empty() {
            return Ok(true);
        }
        if self.search_exchange(&ys).await?.is_some() {
            return Ok(false);
        }
        Err(Error::DB(anyhow!("reserve exchange: {errors:?}")))
    }

    async fn search_exchange(
        &self,
        ys: &[cashu::PublicKey],
    ) -> Result<Option<foreign::OfflineExchange>> {
        let held: Option<OfflineExchangeDBEntry> = self
            .db
            .query("SELECT * FROM $rids LIMIT 1")
            .bind(("rids", Self::exchange_rids(ys)))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(held.map(Into::into))
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct ForeignRedemptionDBEntry {
    id: RecordId,
    claimed: bool,
}

/////////////////////////////////////////////////////////////////////////////// Vault DB
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct VaultProofDBEntry {
    id: RecordId,
    proof: cashu::Proof,
}
impl std::convert::From<VaultProofDBEntry> for cashu::Proof {
    fn from(entry: VaultProofDBEntry) -> Self {
        entry.proof
    }
}

#[derive(Debug, Clone)]
pub struct DBVault {
    pub(super) db: Surreal<Any>,
    pub(super) table: &'static str,
}

impl DBVault {
    pub(super) const PROOFS_TABLE: &'static str = "vault_proofs";
    const RESERVE_TABLE: &'static str = "reserve_proofs";
    const MIGRATION_KEY: &'static str = "vault";

    pub async fn new(config: surreal::DBConnConfig) -> SurrealResult<Self> {
        let db_connection = Surreal::<Any>::init();
        db_connection.connect(config.connection).await?;
        db_connection.use_ns(config.namespace).await?;
        db_connection.use_db(config.database).await?;
        Ok(Self {
            db: db_connection,
            table: Self::PROOFS_TABLE,
        })
    }

    pub fn reserve(&self) -> Self {
        Self {
            db: self.db.clone(),
            table: Self::RESERVE_TABLE,
        }
    }

    pub async fn dump(&self) -> Result<Vec<cashu::Proof>> {
        let entries: Vec<VaultProofDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table)")
            .bind(("table", self.table))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        let proofs = entries.into_iter().map(Into::into).collect();
        Ok(proofs)
    }

    pub async fn is_migrated(&self) -> Result<bool> {
        is_marked_migrated(&self.db, Self::MIGRATION_KEY).await
    }
    pub async fn mark_migrated(&self) -> Result<()> {
        mark_migrated(&self.db, Self::MIGRATION_KEY).await
    }
}

#[async_trait]
impl vault::Repository for DBVault {
    async fn store_proofs(&self, proofs: Vec<cashu::Proof>) -> Result<()> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        let mut entries: Vec<VaultProofDBEntry> = Vec::with_capacity(proofs.len());
        for proof in proofs {
            let y = proof.y()?;
            let rid = RecordId::from_table_key(self.table, y.to_string());
            let entry = VaultProofDBEntry { id: rid, proof };
            entries.push(entry);
        }
        let _: Vec<VaultProofDBEntry> = self
            .db
            .insert(self.table)
            .content(entries)
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?;
        Ok(())
    }

    async fn load_proofs(&self, ys: Vec<cashu::PublicKey>) -> Result<Vec<cashu::Proof>> {
        let mut proofs = Vec::with_capacity(ys.len());
        for y in ys {
            let rid = RecordId::from_table_key(self.table, y.to_string());
            let entry: Option<VaultProofDBEntry> = self
                .db
                .select(rid)
                .await
                .map_err(|e| Error::DB(anyhow!(e)))?;
            if let Some(entry) = entry {
                proofs.push(entry.proof);
            }
        }
        Ok(proofs)
    }

    async fn list_ys(&self) -> Result<Vec<cashu::PublicKey>> {
        let rids: Vec<RecordId> = self
            .db
            .query("SELECT VALUE id FROM type::table($table)")
            .bind(("table", self.table))
            .await
            .map_err(|e| Error::DB(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::DB(anyhow!(e)))?;
        let mut ys = Vec::with_capacity(rids.len());
        for rid in rids {
            let y = cashu::PublicKey::from_str(&rid.key().to_string())
                .map_err(|e| Error::DB(anyhow!(e)))?;
            ys.push(y);
        }
        Ok(ys)
    }

    async fn delete_proofs(&self, ys: &[cashu::PublicKey]) -> Result<()> {
        ensure_writable(&self.db, Self::MIGRATION_KEY).await?;
        for y in ys {
            let rid = RecordId::from_table_key(self.table, y.to_string());
            let _: Option<VaultProofDBEntry> = self
                .db
                .delete(rid)
                .await
                .map_err(|e| Error::DB(anyhow!(e)))?;
        }
        Ok(())
    }
}

////////////////////////////////////////////////////////////////////////// Migrations DB
/// One record per repository migrated to PostgreSQL: a repository's tables are
/// migrated all together, so a single record keyed by the repository marks them.
const MIGRATIONS_TABLE: &str = "migrations";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct MigrationDBEntry {
    id: RecordId,
    #[serde(with = "time::serde::rfc3339")]
    migrated_at: TStamp,
}

async fn is_marked_migrated(db: &Surreal<Any>, key: &str) -> Result<bool> {
    let rid = RecordId::from_table_key(MIGRATIONS_TABLE, key);
    let entry: Option<MigrationDBEntry> =
        db.select(rid).await.map_err(|e| Error::DB(anyhow!(e)))?;
    Ok(entry.is_some())
}

async fn mark_migrated(db: &Surreal<Any>, key: &str) -> Result<()> {
    let rid = RecordId::from_table_key(MIGRATIONS_TABLE, key);
    let entry = MigrationDBEntry {
        id: rid.clone(),
        migrated_at: time::OffsetDateTime::now_utc(),
    };
    let _: Option<MigrationDBEntry> = db
        .upsert(rid)
        .content(entry)
        .await
        .map_err(|e| Error::DB(anyhow!(e)))?;
    Ok(())
}

fn surreal_tx_error(e: SurrealError) -> Error {
    let retryable = match &e {
        SurrealError::Db(SurrealDBError::TxRetryable) => true,
        SurrealError::Db(SurrealDBError::QueryNotExecutedDetail { message })
        | SurrealError::Api(SurrealApiError::Query(message)) => message.contains("can be retried"),
        _ => false,
    };
    if retryable {
        Error::TxConflict
    } else {
        Error::DB(anyhow!(e))
    }
}

/// Refuses writes to a repository already migrated to PostgreSQL, so a service
/// still pointing at SurrealDB cannot diverge from the migrated data.
async fn ensure_writable(db: &Surreal<Any>, key: &str) -> Result<()> {
    if is_marked_migrated(db, key).await? {
        tracing::error!("write to {key} refused: already migrated to PostgreSQL");
        return Err(Error::ServiceUnavailable(SUError::Unknown));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foreign::OfflineRepository;
    use bcr_common::{core, core_tests, ecash};
    use bitcoin::hashes::Hash;

    async fn init_foreignoffline_mem_db() -> DBForeignOffline {
        let sdb = Surreal::<Any>::init();
        sdb.connect("mem://").await.unwrap();
        sdb.use_ns("test").await.unwrap();
        sdb.use_db("test").await.unwrap();
        DBForeignOffline { db: sdb }
    }

    #[tokio::test]
    async fn offline_search_fps() {
        let db = init_foreignoffline_mem_db().await;

        let alpha_id = core::generate_random_keypair().public_key();
        let y = core::generate_random_keypair().public_key();
        let c = core::generate_random_keypair().public_key();
        let fps = vec![
            wire_keys::ProofFingerprint {
                amount: 10,
                keyset_id: ecash::Id::from_bytes(&[1; 33]).unwrap(),
                y,
                c,
                dleq: None,
            },
            wire_keys::ProofFingerprint {
                amount: 10,
                keyset_id: ecash::Id::from_bytes(&[1; 33]).unwrap(),
                y: core::generate_random_keypair().public_key(),
                c: core::generate_random_keypair().public_key(),
                dleq: None,
            },
        ];
        let hash = vec![
            Sha256Hash::from_slice(&[0u8; 32]).unwrap(),
            Sha256Hash::from_slice(&[1u8; 32]).unwrap(),
        ];
        let exchange = foreign::OfflineExchange {
            exchange_digest: [9u8; 32],
            alpha_id,
            evidence_digest: [2u8; 32],
            expires_at: time::OffsetDateTime::now_utc(),
            proofs: vec![],
        };
        assert!(db
            .reserve_exchange(exchange, fps, hash.clone())
            .await
            .unwrap());
        let result = db.search_fp(&hash[0]).await.unwrap();
        assert!(result.is_some());
        let (mint, fp) = result.unwrap();
        assert_eq!(mint, alpha_id);
        assert_eq!(fp.y, y);
    }

    #[tokio::test]
    async fn offline_list_foreign() {
        let db = init_foreignoffline_mem_db().await;
        let amounts = vec![cashu::Amount::from(8u64), cashu::Amount::from(16u64)];
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let alpha1 = core::generate_random_keypair().public_key();
        let proofs: Vec<cashu::Proof> = core_tests::generate_random_ecash_proofs(&keyset, &amounts);
        db.store_proofs(alpha1, proofs.clone()).await.unwrap();
        let alpha2 = core::generate_random_keypair().public_key();
        let proofs: Vec<cashu::Proof> = core_tests::generate_random_ecash_proofs(&keyset, &amounts);
        db.store_proofs(alpha2, proofs).await.unwrap();
        let result = db.list_foreign_pks().await.unwrap();
        assert_eq!(result.len(), 2);
        assert!(result.contains(&alpha1));
        assert!(result.contains(&alpha2));
    }

    #[tokio::test]
    async fn offline_load_proofs() {
        let db = init_foreignoffline_mem_db().await;
        let amounts = vec![cashu::Amount::from(8u64), cashu::Amount::from(16u64)];
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let alpha = core::generate_random_keypair().public_key();
        let proofs: Vec<cashu::Proof> = core_tests::generate_random_ecash_proofs(&keyset, &amounts);
        db.store_proofs(alpha, proofs.clone()).await.unwrap();
        let result = db.load_proofs(alpha).await.unwrap();
        assert_eq!(result.len(), proofs.len());
        for proof in proofs {
            assert!(result.contains(&proof));
        }
    }
    async fn init_vault_mem_db() -> DBVault {
        let sdb = Surreal::<Any>::init();
        sdb.connect("mem://").await.unwrap();
        sdb.use_ns("test").await.unwrap();
        sdb.use_db("test").await.unwrap();
        DBVault {
            db: sdb,
            table: DBVault::PROOFS_TABLE,
        }
    }

    #[tokio::test]
    async fn mark_migrated_sets_marker() {
        let db = init_vault_mem_db().await;
        assert!(!db.is_migrated().await.unwrap());
        db.mark_migrated().await.unwrap();
        assert!(db.is_migrated().await.unwrap());
        // marking again is harmless
        db.mark_migrated().await.unwrap();
    }

    #[tokio::test]
    async fn vault_writes_refused_once_migrated() {
        use crate::vault::Repository as _;
        let db = init_vault_mem_db().await;
        let amounts = vec![cashu::Amount::from(8u64)];
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &amounts);
        db.store_proofs(proofs.clone()).await.unwrap();
        db.mark_migrated().await.unwrap();
        let more = core_tests::generate_random_ecash_proofs(&keyset, &amounts);
        let res = db.store_proofs(more).await;
        assert!(matches!(res, Err(Error::ServiceUnavailable(_))));
        let ys: Vec<cashu::PublicKey> = proofs.iter().map(|p| p.y().unwrap()).collect();
        let res = db.delete_proofs(&ys).await;
        assert!(matches!(res, Err(Error::ServiceUnavailable(_))));
        // reads still work
        assert_eq!(db.load_proofs(ys).await.unwrap(), proofs);
    }

    #[tokio::test]
    async fn onchain_paid_mintop_legacy_bytes_dleq_readable() {
        use crate::onchain::Repository as _;
        // Layout used before DLEQ secret keys were stored as hex:
        // cashu::SecretKey is written as bytes to SurrealDB.
        #[derive(serde::Serialize)]
        struct LegacyBlindSignature {
            amount: cashu::Amount,
            keyset_id: cashu::Id,
            c: cashu::PublicKey,
            dleq: Option<cashu::BlindSignatureDleq>,
        }
        #[derive(serde::Serialize)]
        #[serde(tag = "status")]
        enum LegacyMintStatus {
            Paid {
                signatures: Vec<LegacyBlindSignature>,
            },
        }
        #[derive(serde::Serialize)]
        struct LegacyMintOperation {
            qid: Uuid,
            kid: cashu::Id,
            recipient: bitcoin::Address<bitcoin::address::NetworkUnchecked>,
            target: bitcoin::Amount,
            #[serde(with = "time::serde::rfc3339")]
            expiry: TStamp,
            status: LegacyMintStatus,
        }
        let sdb = Surreal::<Any>::init();
        sdb.connect("mem://").await.unwrap();
        sdb.use_ns("test").await.unwrap();
        sdb.use_db("test").await.unwrap();
        let db = DBOnChain { db: sdb };
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let mut signatures =
            core_tests::generate_ecash_signatures(&keyset, &[cashu::Amount::from(8u64)]);
        signatures[0].dleq = Some(cashu::BlindSignatureDleq {
            e: cashu::SecretKey::generate(),
            s: cashu::SecretKey::generate(),
        });
        let qid = Uuid::new_v4();
        let legacy = LegacyMintOperation {
            qid,
            kid: keyset.id.into(),
            recipient: bitcoin::Address::from_str("n28b7b8HZcrBqeabbjwGRbo8q9JLcusYFC").unwrap(),
            target: bitcoin::Amount::ZERO,
            expiry: time::OffsetDateTime::now_utc() + time::Duration::hours(1),
            status: LegacyMintStatus::Paid {
                signatures: signatures
                    .iter()
                    .map(|s| LegacyBlindSignature {
                        amount: s.amount,
                        keyset_id: s.keyset_id,
                        c: s.c,
                        dleq: s.dleq.clone(),
                    })
                    .collect(),
            },
        };
        let rid = RecordId::from_table_key(DBOnChain::MINTS_TABLE, qid);
        db.db
            .query("CREATE $rid CONTENT $content")
            .bind(("rid", rid))
            .bind(("content", legacy))
            .await
            .unwrap()
            .check()
            .unwrap();
        let loaded = db.load_mintop(qid).await.unwrap();
        let onchain::MintStatus::Paid { signatures: loaded } = loaded.status else {
            panic!("expected Paid status");
        };
        assert_eq!(loaded, signatures);
        let dumped = db.dump_mintops().await.unwrap();
        assert_eq!(dumped.len(), 1);
        assert_eq!(dumped[0].qid, qid);
    }

    #[tokio::test]
    async fn foreign_online_dump_and_writes_refused_once_migrated() {
        use crate::foreign::OnlineRepository as _;
        let sdb = Surreal::<Any>::init();
        sdb.connect("mem://").await.unwrap();
        sdb.use_ns("test").await.unwrap();
        sdb.use_db("test").await.unwrap();
        let db = DBForeignOnline { db: sdb };
        let amounts = vec![cashu::Amount::from(8u64)];
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let mint_id = core::generate_random_keypair().public_key();
        let hash = Sha256Hash::from_slice(&[7u8; 32]).unwrap();
        let locktime = TStamp::from_unix_timestamp(1_700_000_000).unwrap();
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &amounts);
        db.store(mint_id, proofs.clone()).await.unwrap();
        let htlcs = core_tests::generate_random_ecash_proofs(&keyset, &amounts);
        db.store_htlc(mint_id, hash, htlcs.clone()).await.unwrap();
        let issued = core_tests::generate_random_ecash_proofs(&keyset, &amounts);
        db.store_issued(hash, locktime, issued.clone())
            .await
            .unwrap();
        assert_eq!(
            db.dump_proofs().await.unwrap(),
            vec![(mint_id, proofs[0].clone())]
        );
        assert_eq!(
            db.dump_htlcs().await.unwrap(),
            vec![(mint_id, hash, htlcs[0].clone())]
        );
        assert_eq!(
            db.dump_issued().await.unwrap(),
            vec![(hash, locktime, issued[0].clone())]
        );
        db.mark_migrated().await.unwrap();
        let more = core_tests::generate_random_ecash_proofs(&keyset, &amounts);
        let res = db.store(mint_id, more.clone()).await;
        assert!(matches!(res, Err(Error::ServiceUnavailable(_))));
        let res = db.store_htlc(mint_id, hash, more.clone()).await;
        assert!(matches!(res, Err(Error::ServiceUnavailable(_))));
        let res = db.store_issued(hash, locktime, more).await;
        assert!(matches!(res, Err(Error::ServiceUnavailable(_))));
        let res = db.remove_issued_by_hash(&hash).await;
        assert!(matches!(res, Err(Error::ServiceUnavailable(_))));
        // reads still work
        assert_eq!(db.list(mint_id).await.unwrap(), proofs);
    }

    #[tokio::test]
    async fn foreign_offline_writes_refused_once_migrated() {
        let db = init_foreignoffline_mem_db().await;
        let amounts = vec![cashu::Amount::from(8u64)];
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let mint_id = core::generate_random_keypair().public_key();
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &amounts);
        db.store_proofs(mint_id, proofs.clone()).await.unwrap();
        db.mark_migrated().await.unwrap();
        assert!(db.is_migrated().await.unwrap());
        let more = core_tests::generate_random_ecash_proofs(&keyset, &amounts);
        let fp = wire_keys::ProofFingerprint::try_from(more[0].clone()).unwrap();
        let hash = Sha256Hash::hash(more[0].secret.as_bytes());
        let ys: Vec<cashu::PublicKey> = proofs.iter().map(|p| p.y().unwrap()).collect();
        let res = db.store_proofs(mint_id, more.clone()).await;
        assert!(matches!(res, Err(Error::ServiceUnavailable(_))));
        let res = db.remove_proofs(&ys).await;
        assert!(matches!(res, Err(Error::ServiceUnavailable(_))));
        let res = db.remove_fps(&ys).await;
        assert!(matches!(res, Err(Error::ServiceUnavailable(_))));
        let res = db.claim_redemption([1u8; 32]).await;
        assert!(matches!(res, Err(Error::ServiceUnavailable(_))));
        let exchange = foreign::OfflineExchange {
            exchange_digest: [9u8; 32],
            alpha_id: mint_id,
            evidence_digest: [2u8; 32],
            expires_at: time::OffsetDateTime::now_utc(),
            proofs: vec![],
        };
        let res = db.reserve_exchange(exchange, vec![fp], vec![hash]).await;
        assert!(matches!(res, Err(Error::ServiceUnavailable(_))));
        // reads still work
        assert_eq!(db.load_proofs(mint_id).await.unwrap(), proofs);
    }

    #[tokio::test]
    async fn denied_meltops_dump_and_writes_refused_once_migrated() {
        use crate::onchain::Repository as _;
        let sdb = Surreal::<Any>::init();
        sdb.connect("mem://").await.unwrap();
        sdb.use_ns("test").await.unwrap();
        sdb.use_db("test").await.unwrap();
        let db = DBOnChain { db: sdb };
        let created = TStamp::from_unix_timestamp(1_700_000_000).unwrap();
        let op = onchain::DeniedMeltOperation {
            qid: Uuid::new_v4(),
            inputs: bitcoin::Amount::from_sat(1_000),
            created,
        };
        db.store_denied_meltop(op.clone()).await.unwrap();
        let dumped = db.dump_denied_meltops().await.unwrap();
        assert_eq!(dumped.len(), 1);
        assert_eq!(dumped[0].qid, op.qid);
        assert_eq!(dumped[0].inputs, op.inputs);
        assert_eq!(dumped[0].created, op.created);
        db.mark_migrated().await.unwrap();
        assert!(db.is_migrated().await.unwrap());
        let other = onchain::DeniedMeltOperation {
            qid: Uuid::new_v4(),
            ..op.clone()
        };
        let res = db.store_denied_meltop(other).await;
        assert!(matches!(res, Err(Error::ServiceUnavailable(_))));
        let res = db.delete_denied_meltop(op.qid).await;
        assert!(matches!(res, Err(Error::ServiceUnavailable(_))));
        // reads still work
        assert_eq!(db.list_denied_meltops().await.unwrap().len(), 1);
    }
}
