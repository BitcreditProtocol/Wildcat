// ----- standard library imports
// ----- extra library imports
use anyhow::Error as AnyError;
use axum::http::StatusCode;
use bcr_common::{
    cashu::{
        self, nut00::Error as CDK00Error, nut10::Error as CDK10Error, nut11::Error as CDK11Error,
        nut12::Error as CDK12Error, nut13::Error as CDK13Error, nut14::Error as CDK14Error,
        nut20::Error as CDK20Error,
    },
    client::admin::treasury::SUError,
};
use bcr_wdc_utils::signatures as signatures_utils;
use thiserror::Error;
// ----- local imports

pub type Result<T> = std::result::Result<T, Error>;
#[allow(dead_code)]
#[derive(Debug, Error)]
pub enum Error {
    // external errors wrappers
    #[error("bcr_utils::signature {0}")]
    BcrSignatures(#[from] bcr_wdc_utils::signatures::ChecksError),
    #[error("bcr_common::core::swap::wallet {0}")]
    BcrSwapWallet(#[from] bcr_common::core::swap::wallet::Error),
    #[error("bcr_common::ecash {0}")]
    BcrEcashProof(#[from] bcr_common::ecash::Error),
    #[error("bcr_common::wallet {0}")]
    BcrWallet(#[from] bcr_common::wallet::Error),
    #[error("bcr_common::signature::ecash {0}")]
    BcrEcash(#[from] bcr_common::core::signature::ECashSignatureError),
    #[error("bcr_common::signature::borsh {0}")]
    BcrBorshSignature(#[from] bcr_common::core::signature::BorshMsgSignatureError),
    #[error("borsh {0}")]
    Borsh(#[from] borsh::io::Error),
    #[error("bitcoin::address: {0}")]
    BtcParse(#[from] bitcoin::address::ParseError),
    #[error("cashu::nut00 {0}")]
    CDK00(#[from] CDK00Error),
    #[error("cashu::nut10 {0}")]
    CDK10(#[from] CDK10Error),
    #[error("cashu::nut11 {0}")]
    CDK11(#[from] CDK11Error),
    #[error("cashu::nut12 {0}")]
    CDK12(#[from] CDK12Error),
    #[error("cashu::nut13 {0}")]
    CDK13(#[from] CDK13Error),
    #[error("cashu::nut14 {0}")]
    CDK14(#[from] CDK14Error),
    #[error("cashu::nut20 {0}")]
    CDK20(#[from] CDK20Error),
    #[error("CDK secret {0}")]
    CDKSecret(#[from] cashu::secret::Error),
    #[error("CDK dhke {0}")]
    CDKdhke(#[from] cashu::dhke::Error),
    #[error("DB error {0}")]
    DB(#[source] AnyError),
    #[error("Secp256k1 error {0}")]
    Secp256k1(#[from] bitcoin::secp256k1::Error),
    #[error("Serde_json error {0}")]
    SerdeJson(#[from] serde_json::Error),
    #[error("core client {0}")]
    CoreClient(#[from] bcr_common::client::core::Error),
    #[error("clowder rest client {0}")]
    ClowderRestClient(#[from] bcr_common::client::admin::clowder::Error),
    #[error("clowder nats client {0}")]
    ClowderNatsClient(#[from] bcr_common::client::clowder::ClowderClientError),
    #[error("quote client {0}")]
    QuoteClient(#[from] bcr_common::client::quote::Error),
    #[error("ebill client {0}")]
    EbillClient(#[from] bcr_common::client::ebill::Error),
    #[error("foreign mint client {0}")]
    MintClient(#[from] bcr_common::client::mint::Error),
    #[error("attestation: {0}")]
    Attestation(#[from] bcr_common::wire::attestation::AttestationError),
    #[error("attestation verify: {0}")]
    AttestationVerify(#[from] bcr_wdc_utils::attestation::VerifyError),
    // internal errors
    #[error("Unavailable: {0}")]
    ServiceUnavailable(SUError),
    #[error("transaction conflict")]
    TxConflict,
    #[error("invalid inputs {0}")]
    InvalidInput(String),
    #[error("invalid outputs {0}")]
    InvalidOutput(signatures_utils::ChecksError),
    #[error("inactive keyset {0}")]
    InactiveKeyset(cashu::Id),
    #[error("active keyset {0}")]
    ActiveKeyset(cashu::Id),
    #[error("Unmatching amount: input {0} != output {1}")]
    UnmatchingAmount(u64, u64),
    #[error("error in unblinding signatures {0}")]
    UnblindSignatures(String),
    #[error("Insufficient amount for melting {0}")]
    InsufficientOnchainMeltAmount(bitcoin::Amount),
    #[error("Insufficient amount for minting {0}")]
    InsufficientOnchainMintAmount(bitcoin::Amount),
    #[error("Proofs supplied for melting does not match original request")]
    MeltAmountMismatch(u64),
    #[error("Signatures supplied for minting does not match original request")]
    MintAmountMismatch(u64),

    #[error("resource not found: {0}")]
    ResourceNotFound(String),
    #[error("resource already exists: {0}")]
    AlreadyExists(String),
    #[error("internal {0}")]
    Internal(String),
}

impl axum::response::IntoResponse for Error {
    fn into_response(self) -> axum::response::Response {
        tracing::error!("Error: {}", self);
        let resp = match self {
            Error::BcrSignatures(e) => {
                let v = serde_json::Value::String(e.to_string());
                let j = serde_json::to_string(&v).unwrap_or_default();
                (StatusCode::BAD_REQUEST, j)
            }
            Error::BcrSwapWallet(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::BcrEcashProof(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::BcrWallet(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::BcrEcash(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::BcrBorshSignature(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::Borsh(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::BtcParse(e) => {
                let v = serde_json::Value::String(e.to_string());
                let j = serde_json::to_string(&v).unwrap_or_default();
                (StatusCode::BAD_REQUEST, j)
            }
            Error::CDK00(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::CDK10(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::CDK11(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::CDK12(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::CDK13(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::CDK14(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::CDK20(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::CDKSecret(e) => {
                let v = serde_json::Value::String(e.to_string());
                let j = serde_json::to_string(&v).unwrap_or_default();
                (StatusCode::BAD_REQUEST, j)
            }
            Error::CDKdhke(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::DB(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::Secp256k1(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::SerdeJson(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::CoreClient(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::from("")),
            Error::ClowderRestClient(e) => {
                use bcr_common::client::admin::clowder::Error as Rest;
                match e {
                    Rest::ResourceNotFound(v) => (StatusCode::NOT_FOUND, v.to_string()),
                    Rest::InvalidRequest(v) => (StatusCode::BAD_REQUEST, v.to_string()),
                    Rest::ServiceUnavailable(_) => (StatusCode::SERVICE_UNAVAILABLE, String::new()),
                    Rest::Internal(body)
                        if matches!(
                            serde_json::from_str(&body),
                            Ok(bcr_common::wire::clowder::ClowderRejection::Conflict(_))
                        ) =>
                    {
                        (StatusCode::BAD_REQUEST, body)
                    }
                    _ => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
                }
            }
            Error::ClowderNatsClient(
                bcr_common::client::clowder::ClowderClientError::Rejected(r),
            ) => {
                use bcr_common::wire::clowder::ClowderRejection as Rej;
                let j = serde_json::to_string(&serde_json::Value::String(r.to_string()))
                    .unwrap_or_default();
                match r {
                    Rej::CommitmentNotFound => (StatusCode::NOT_FOUND, j),
                    Rej::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
                    r if r.is_transient() => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        serde_json::to_string(&SUError::Unknown).unwrap_or_default(),
                    ),
                    _ => (StatusCode::BAD_REQUEST, j),
                }
            }
            Error::ClowderNatsClient(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::QuoteClient(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::EbillClient(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::from("")),
            Error::MintClient(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::from("")),
            Error::Attestation(e) => {
                let v = serde_json::Value::String(e.to_string());
                let j = serde_json::to_string(&v).unwrap_or_default();
                (StatusCode::BAD_REQUEST, j)
            }
            Error::AttestationVerify(e) => match e {
                bcr_wdc_utils::attestation::VerifyError::Attestation(a) => {
                    let v = serde_json::Value::String(a.to_string());
                    let j = serde_json::to_string(&v).unwrap_or_default();
                    (StatusCode::BAD_REQUEST, j)
                }
                bcr_wdc_utils::attestation::VerifyError::Rest(_) => {
                    (StatusCode::INTERNAL_SERVER_ERROR, String::new())
                }
            },

            Error::ServiceUnavailable(suerror) => (
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::to_string(&suerror).unwrap_or_default(),
            ),
            Error::TxConflict => (
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::to_string(&SUError::Unknown).unwrap_or_default(),
            ),
            Error::InvalidInput(e) => {
                let v = serde_json::Value::String(e.to_string());
                let j = serde_json::to_string(&v).unwrap_or_default();
                (StatusCode::BAD_REQUEST, j)
            }
            Error::InvalidOutput(e) => {
                let v = serde_json::Value::String(e.to_string());
                let j = serde_json::to_string(&v).unwrap_or_default();
                (StatusCode::BAD_REQUEST, j)
            }
            Error::InactiveKeyset(id) => {
                let v = serde_json::Value::String(format!("Inactive keyset: {id}"));
                let j = serde_json::to_string(&v).unwrap_or_default();
                (StatusCode::BAD_REQUEST, j)
            }
            Error::ActiveKeyset(id) => {
                let v = serde_json::Value::String(format!("Active keyset: {id}"));
                let j = serde_json::to_string(&v).unwrap_or_default();
                (StatusCode::BAD_REQUEST, j)
            }
            Error::UnmatchingAmount(a, b) => {
                let v = serde_json::Value::String(format!("Unmatching amount: {a} {b}"));
                let j = serde_json::to_string(&v).unwrap_or_default();
                (StatusCode::BAD_REQUEST, j)
            }
            Error::UnblindSignatures(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::from("")),
            Error::InsufficientOnchainMeltAmount(_) => (StatusCode::BAD_REQUEST, String::new()),
            Error::InsufficientOnchainMintAmount(_) => (StatusCode::BAD_REQUEST, String::new()),
            Error::MeltAmountMismatch(a) => {
                let v = serde_json::Value::String(format!("Melt amount mismatch: {a}"));
                let j = serde_json::to_string(&v).unwrap_or_default();
                (StatusCode::BAD_REQUEST, j)
            }
            Error::MintAmountMismatch(a) => {
                let v = serde_json::Value::String(format!("Mint amount mismatch: {a}"));
                let j = serde_json::to_string(&v).unwrap_or_default();
                (StatusCode::BAD_REQUEST, j)
            }

            Error::ResourceNotFound(v) => {
                let v = serde_json::Value::String(v);
                let j = serde_json::to_string(&v).unwrap_or_default();
                (StatusCode::NOT_FOUND, j)
            }
            Error::AlreadyExists(v) => {
                let v = serde_json::Value::String(v);
                let j = serde_json::to_string(&v).unwrap_or_default();
                (StatusCode::CONFLICT, j)
            }
            Error::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::from("")),
        };
        resp.into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::IntoResponse;
    use bcr_common::client::admin::clowder::Error as Rest;

    fn status(e: Rest) -> StatusCode {
        Error::ClowderRestClient(e).into_response().status()
    }

    #[test]
    fn a_clowder_conflict_reaches_the_wallet_as_a_refusal() {
        let body = serde_json::to_string(&bcr_common::wire::clowder::ClowderRejection::Conflict(
            String::from("exchange does not verify"),
        ))
        .unwrap();
        assert_eq!(status(Rest::Internal(body)), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn other_internal_clowder_errors_stay_500() {
        assert_eq!(
            status(Rest::Internal(String::from("boom"))),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
}
