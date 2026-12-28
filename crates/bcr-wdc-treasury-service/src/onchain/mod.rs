// ----- standard library imports
// ----- extra library imports
use async_trait::async_trait;
use bcr_common::{
    cashu, ecash,
    wire::{
        attestation::AttestedFingerprints, clowder as wire_clowder, keys as wire_keys,
        melt as wire_melt, mint as wire_mint,
    },
};
use bitcoin::secp256k1::PublicKey;
use uuid::Uuid;
// ----- local modules
mod clients;
mod monitor;
mod service;
// ----- local imports
use crate::{error::Result, TStamp};

// ----- end imports

pub use clients::ClowderCl;
pub use clients::VaultSrvc;
pub use clients::WildcatCl;
pub use monitor::MintOpMonitor;
pub use service::Service;

#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait WildcatClient: Send + Sync {
    async fn verify_fingerprints(&self, fps: &[wire_keys::ProofFingerprint]) -> Result<()>;
    async fn verify_proofs(&self, proofs: &[cashu::Proof]) -> Result<()>;
    async fn check_spendable(
        &self,
        proofs: Vec<cashu::PublicKey>,
    ) -> Result<Vec<cashu::ProofState>>;
    async fn sign(&self, blinds: Vec<cashu::BlindedMessage>) -> Result<Vec<cashu::BlindSignature>>;
    async fn is_signed(&self, blinds: &[cashu::BlindedMessage]) -> Result<bool>;
    async fn burn(&self, inputs: Vec<cashu::Proof>) -> Result<()>;
    async fn recover(&self, inputs: Vec<cashu::Proof>) -> Result<()>;
    async fn reserve_inputs(&self, inputs: Vec<cashu::PublicKey>, deadline: TStamp) -> Result<()>;
    async fn keyset_info(&self, kid: cashu::Id) -> Result<ecash::KeySetInfo>;
    async fn keyset(&self, kid: cashu::Id) -> Result<ecash::KeySet>;
    async fn get_active_keyset(&self) -> Result<cashu::Id>;
}

#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait ClowderClient: Send + Sync {
    async fn request_to_pay_bill(
        &self,
        req: wire_clowder::RequestToPayEbillRequest,
        resp: wire_clowder::RequestToPayEbillResponse,
    ) -> Result<()>;
    async fn request_onchain_mint_address(
        &self,
        qid: Uuid,
        kid: cashu::Id,
    ) -> Result<bitcoin::Address>;
    async fn verify_onchain_mint_payment(
        &self,
        qid: Uuid,
        kid: cashu::Id,
        payment_amount: bitcoin::Amount,
        expiry: TStamp,
    ) -> Result<Option<bitcoin::Amount>>;
    async fn verify_onchain_mint_reclaim(
        &self,
        qid: Uuid,
        kid: cashu::Id,
    ) -> Result<bitcoin::Amount>;
    async fn mint_deposits(
        &self,
        qid: Uuid,
        kid: cashu::Id,
        payment_amount: bitcoin::Amount,
        expiry: TStamp,
    ) -> Result<Vec<wire_mint::OnchainMintDeposit>>;
    fn min_confirmations(&self) -> u32;
    async fn mint_onchain(
        &self,
        qid: Uuid,
        kid: cashu::Id,
        signatures: Vec<cashu::BlindSignature>,
    ) -> Result<Vec<cashu::BlindSignature>>;
    async fn reclaim_onchain(
        &self,
        qid: Uuid,
        kid: cashu::Id,
        reclaim: wire_clowder::MintOnchainReclaim,
        signatures: Vec<cashu::BlindSignature>,
    ) -> Result<Vec<cashu::BlindSignature>>;
    async fn sign_onchain_mint_response(
        &self,
        msg: &wire_mint::OnchainMintQuoteResponseBodyV1,
    ) -> Result<(String, secp256k1::schnorr::Signature)>;
    async fn sign_onchain_melt_response(
        &self,
        msg: &wire_melt::MeltQuoteOnchainResponseBody,
    ) -> Result<(String, secp256k1::schnorr::Signature)>;
    async fn verify_onchain_address(
        &self,
        address: bitcoin::Address<bitcoin::address::NetworkUnchecked>,
    ) -> Result<bitcoin::Address>;
    async fn melt_onchain(&self, req: MeltOnchainOrder) -> Result<bitcoin::Txid>;
    async fn fetch_mint_signatures(
        &self,
        qid: Uuid,
        mint_id: secp256k1::PublicKey,
    ) -> Result<Vec<cashu::BlindSignature>>;
    async fn estimate_onchain_tx(
        &self,
        amount: bitcoin::Amount,
        address: Option<bitcoin::Address<bitcoin::address::NetworkUnchecked>>,
    ) -> Result<wire_clowder::OnchainTxEstimateResponse>;
    async fn get_onchain_reserve(&self) -> Result<bitcoin::Amount>;
    async fn authenticate_attestation(
        &self,
        alpha_id: &PublicKey,
        inputs: &AttestedFingerprints,
    ) -> Result<()>;
}

#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait VaultService: Send + Sync {
    async fn store_proofs(&self, proofs: Vec<cashu::Proof>) -> Result<()>;
    async fn store_reserve(&self, proofs: Vec<cashu::Proof>) -> Result<()>;
    async fn remove_reserve(&self, proofs: &[cashu::Proof]) -> Result<()>;
    async fn reserve_debit(
        &self,
        amount: cashu::Amount,
        now: TStamp,
        deadline: TStamp,
    ) -> Result<Vec<cashu::Proof>>;
}

#[derive(Debug, Clone, strum::EnumDiscriminants, serde::Serialize, serde::Deserialize)]
#[strum_discriminants(
    derive(
        serde::Serialize,
        serde::Deserialize,
        strum::Display,
        strum::EnumString
    ),
    strum(serialize_all = "lowercase")
)]
#[serde(tag = "status")]
pub enum MintStatus {
    Pending {
        blinds: Vec<cashu::BlindedMessage>,
    },
    Paid {
        signatures: Vec<cashu::BlindSignature>,
    },
    Expired,
}
#[derive(Debug, Clone)]
pub struct MintOperation {
    pub qid: Uuid,
    pub kid: cashu::Id,
    pub recipient: bitcoin::Address<bitcoin::address::NetworkUnchecked>,
    pub target: bitcoin::Amount,
    pub expiry: TStamp,
    pub wallet_key: Option<secp256k1::PublicKey>,
    pub reclaim: Option<MintReclaim>,
    pub reserve: Option<ReserveMint>,
    pub status: MintStatus,
}

fn deserialize_premints<'de, D>(
    deserializer: D,
) -> std::result::Result<Vec<cashu::PreMint>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(serde::Deserialize)]
    struct Entry {
        blinded_message: cashu::BlindedMessage,
        secret: cashu::secret::Secret,
        r: cashu::SecretKey,
        amount: cashu::Amount,
    }
    let entries: Vec<Entry> = serde::Deserialize::deserialize(deserializer)?;
    Ok(entries
        .into_iter()
        .map(|entry| cashu::PreMint {
            blinded_message: entry.blinded_message,
            secret: entry.secret,
            r: entry.r,
            amount: entry.amount,
        })
        .collect())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ReserveMint {
    pub reserve_id: Uuid,
    #[serde(deserialize_with = "deserialize_premints")]
    pub premints: Vec<cashu::PreMint>,
}

/// A reclaim clowder has yet to debit. Until it does, the quote signs no other outputs.
#[derive(Debug, Clone)]
pub struct MintReclaim {
    pub outputs: Vec<cashu::BlindedMessage>,
    pub signature: secp256k1::schnorr::Signature,
    pub issued: bitcoin::Amount,
    pub credited: bitcoin::Amount,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, strum::EnumDiscriminants)]
#[serde(tag = "status")]
#[strum_discriminants(
    derive(
        serde::Serialize,
        serde::Deserialize,
        strum::Display,
        strum::EnumString
    ),
    strum(serialize_all = "lowercase")
)]
pub enum MeltStatus {
    Pending,
    Paid { tx: bitcoin::Txid },
    Expired,
    Canceled,
}
#[derive(Debug, Clone, PartialEq)]
pub struct MeltOnchainOrder {
    pub qid: Uuid,
    pub target: bitcoin::Amount,
    pub network_fee: bitcoin::Amount,
    pub address: bitcoin::Address,
    pub inputs: Vec<cashu::Proof>,
    pub fees: Vec<cashu::BlindSignature>,
    pub commitment: secp256k1::schnorr::Signature,
    pub credit_stored: Vec<cashu::BlindSignature>,
    pub exchange_proofs: Vec<cashu::Proof>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CreditExchange {
    #[serde(deserialize_with = "deserialize_premints")]
    pub premints: Vec<cashu::PreMint>,
    pub proofs: Vec<cashu::Proof>,
}

impl CreditExchange {
    pub fn blinds(&self) -> Vec<cashu::BlindedMessage> {
        self.premints
            .iter()
            .map(|premint| premint.blinded_message.clone())
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct MeltOperation {
    pub qid: Uuid,
    pub address: String,
    pub target: bitcoin::Amount,
    pub available: u64,
    pub fees: u64,
    pub credit_fee: u64,
    // network fees = available - target - fees
    pub expiry: TStamp,
    pub wallet_key: cashu::PublicKey,
    pub input_ys: Vec<cashu::PublicKey>,
    pub fp_digest: [u8; 32],
    pub commitment: Option<secp256k1::schnorr::Signature>,
    pub exchange: Option<CreditExchange>,
    pub status: MeltStatus,
}

impl MeltOperation {
    /// target + network fees
    pub fn outflow(&self) -> Option<bitcoin::Amount> {
        self.available
            .checked_sub(self.fees)
            .map(bitcoin::Amount::from_sat)
    }

    pub fn network_fee(&self) -> Option<bitcoin::Amount> {
        self.outflow()?.checked_sub(self.target)
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DeniedMeltOperation {
    pub qid: Uuid,
    pub inputs: bitcoin::Amount,
    pub created: TStamp,
}

#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait Repository: Send + Sync {
    async fn store_mintop(&self, op: MintOperation) -> Result<()>;
    async fn load_mintop(&self, qid: Uuid) -> Result<MintOperation>;
    async fn load_reserve_mintop(&self, reserve_id: Uuid) -> Result<Option<MintOperation>>;
    async fn update_mintop_status(&self, qid: Uuid, status: MintStatus) -> Result<()>;
    async fn list_pending_mintops(&self) -> Result<Vec<Uuid>>;
    async fn start_mint_reclaim(&self, qid: Uuid, reclaim: MintReclaim) -> Result<()>;
    async fn finish_mint_reclaim(&self, qid: Uuid) -> Result<()>;
    async fn list_unfinished_mint_reclaims(&self) -> Result<Vec<Uuid>>;
    async fn store_meltop(&self, op: MeltOperation, now: TStamp) -> Result<()>;
    async fn reserve_meltop(
        &self,
        op: MeltOperation,
        now: TStamp,
        reserve: bitcoin::Amount,
    ) -> Result<bitcoin::Amount>;
    async fn set_meltop_commitment(
        &self,
        qid: Uuid,
        commitment: secp256k1::schnorr::Signature,
        exchange: Option<CreditExchange>,
    ) -> Result<()>;
    async fn load_meltop(&self, qid: Uuid) -> Result<MeltOperation>;
    async fn update_meltop_status(&self, qid: Uuid, status: MeltStatus) -> Result<()>;
    async fn list_pending_meltops(&self, now: TStamp) -> Result<Vec<Uuid>>;
    async fn store_denied_meltop(&self, op: DeniedMeltOperation) -> Result<()>;
    async fn list_denied_meltops(&self) -> Result<Vec<DeniedMeltOperation>>;
    async fn delete_denied_meltop(&self, qid: Uuid) -> Result<()>;
}
