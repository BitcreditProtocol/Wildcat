// ----- standard library imports
// ----- extra library imports
use axum::http::StatusCode;
use bcr_common::{
    cashu::{self, nut00 as cdk00, nut02 as cdk02, nut12 as cdk12},
    client::admin::{
        core::{BRError, RNFError},
        treasury::SUError,
    },
    core::signature,
};
use bcr_wdc_utils::signatures as signatures_utils;
use thiserror::Error;
// ----- local imports

pub type Result<T> = std::result::Result<T, Error>;

#[allow(dead_code)]
#[derive(Debug, Error)]
pub enum Error {
    //db errors
    #[error("keys repository {0}")]
    KeysRepository(anyhow::Error),
    #[error("signatures repository {0}")]
    SignaturesRepository(anyhow::Error),
    #[error("Proof Repository error: {0}")]
    ProofRepository(anyhow::Error),
    #[error("Commitment Repository error: {0}")]
    CommitmentRepository(anyhow::Error),
    #[error("Reserved Ys Repository error: {0}")]
    ReservedYsRepository(anyhow::Error),
    // external errors
    #[error("eCash sign/verify: {0}")]
    SignVerifyEcash(#[from] bcr_common::core::signature::ECashSignatureError),
    #[error("borsh signed verification: {0}")]
    BorshVerify(#[from] signature::BorshMsgSignatureError),
    #[error("clowder client {0}")]
    ClowderClient(#[from] bcr_common::client::clowder::ClowderClientError),
    #[error("clowder rest client {0}")]
    ClowderRestClient(#[from] bcr_common::client::admin::clowder::Error),
    #[error("ebill client {0}")]
    EbillClient(#[from] bcr_common::client::ebill::Error),
    #[error("foreign mint client {0}")]
    MintClient(#[from] bcr_common::client::mint::Error),
    #[error("bcr_common::wallet {0}")]
    BcrWallet(#[from] bcr_common::wallet::Error),
    #[error("bcr_common::core::swap::wallet {0}")]
    BcrSwapWallet(#[from] bcr_common::core::swap::wallet::Error),
    #[error("database error {0}")]
    DB(#[source] anyhow::Error),
    #[error("DHKE error: {0}")]
    CdkDhke(#[from] cashu::dhke::Error),
    #[error("cdk::nut00 error: {0}")]
    CDKNUT00(#[from] cdk00::Error),
    #[error("cdk::nut12 error: {0}")]
    CDKNUT12(#[from] cdk12::Error),
    #[error("checks {0}")]
    BasicChecks(#[from] signatures_utils::ChecksError),
    #[error("Verification: {0}")]
    Verify(#[from] bcr_common::core::swap::mint::VerificationError),
    #[error("Attestation: {0}")]
    Attestation(#[from] bcr_common::wire::attestation::AttestationError),
    #[error("AttestationVerify: {0}")]
    AttestationVerify(#[from] bcr_wdc_utils::attestation::VerifyError),
    #[error("bitcoin::address: {0}")]
    BtcParse(#[from] bitcoin::address::ParseError),
    // domain errors
    #[error("invalid inputs {0}")]
    InvalidInput(BRError),
    #[error("resource not found {0}")]
    ResourceNotFound(RNFError),
    #[error("conflict {0}")]
    Conflict(String),

    #[error("inactive keyset {0}")]
    InactiveKeyset(cdk02::Id),
    #[error("active keyset {0}")]
    ActiveKeyset(cdk02::Id),

    #[error("internal {0}")]
    Internal(String),
    #[error("service temporarily unavailable, retry later")]
    ServiceUnavailable,
    /// unavailable with a reason the wallet can read, as treasury-service reports it
    #[error("Unavailable: {0}")]
    Unavailable(SUError),
}

impl axum::response::IntoResponse for Error {
    fn into_response(self) -> axum::response::Response {
        tracing::error!("Error: {}", self);
        let response = match self {
            Error::KeysRepository(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::SignaturesRepository(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::ProofRepository(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::CommitmentRepository(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::ReservedYsRepository(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),

            Error::SignVerifyEcash(e) => {
                let v = BRError::Generic(e.to_string());
                let j = serde_json::to_string(&v).unwrap_or_default();
                (StatusCode::BAD_REQUEST, j)
            }
            Error::BorshVerify(e) => {
                let v = BRError::Generic(e.to_string());
                let j = serde_json::to_string(&v).unwrap_or_default();
                (StatusCode::BAD_REQUEST, j)
            }
            Error::ClowderClient(bcr_common::client::clowder::ClowderClientError::Rejected(r)) => {
                use bcr_common::wire::clowder::ClowderRejection as Rej;
                let msg = r.to_string();
                match r {
                    Rej::CommitmentNotFound => {
                        let j = serde_json::to_string(&RNFError::Generic(msg)).unwrap_or_default();
                        (StatusCode::NOT_FOUND, j)
                    }
                    Rej::CommitmentMismatch => {
                        let j =
                            serde_json::to_string(&BRError::CommitmentMismatch).unwrap_or_default();
                        (StatusCode::BAD_REQUEST, j)
                    }
                    Rej::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
                    r if r.is_transient() => (StatusCode::SERVICE_UNAVAILABLE, String::new()),
                    _ => {
                        let j = serde_json::to_string(&BRError::Generic(msg)).unwrap_or_default();
                        (StatusCode::BAD_REQUEST, j)
                    }
                }
            }
            Error::ClowderClient(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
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
            Error::EbillClient(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::MintClient(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::BcrWallet(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::BcrSwapWallet(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::DB(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::CdkDhke(e) => {
                let v = BRError::Generic(e.to_string());
                let j = serde_json::to_string(&v).unwrap_or_default();
                (StatusCode::BAD_REQUEST, j)
            }
            Error::CDKNUT00(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::CDKNUT12(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::BasicChecks(e) => {
                let v = BRError::Generic(e.to_string());
                let j = serde_json::to_string(&v).unwrap_or_default();
                (StatusCode::BAD_REQUEST, j)
            }
            Error::Verify(e) => {
                let v = BRError::Generic(e.to_string());
                let j = serde_json::to_string(&v).unwrap_or_default();
                (StatusCode::BAD_REQUEST, j)
            }
            Error::Attestation(e) => {
                let v = BRError::Generic(e.to_string());
                let j = serde_json::to_string(&v).unwrap_or_default();
                (StatusCode::BAD_REQUEST, j)
            }
            Error::AttestationVerify(e) => match e {
                bcr_wdc_utils::attestation::VerifyError::Attestation(a) => {
                    let v = BRError::Generic(a.to_string());
                    let j = serde_json::to_string(&v).unwrap_or_default();
                    (StatusCode::BAD_REQUEST, j)
                }
                bcr_wdc_utils::attestation::VerifyError::Rest(_) => {
                    (StatusCode::INTERNAL_SERVER_ERROR, String::new())
                }
            },
            Error::BtcParse(e) => {
                let v = BRError::Generic(e.to_string());
                let j = serde_json::to_string(&v).unwrap_or_default();
                (StatusCode::BAD_REQUEST, j)
            }
            Error::InvalidInput(brerror) => {
                let v = serde_json::to_string(&brerror).unwrap_or(brerror.to_string());
                (StatusCode::BAD_REQUEST, v)
            }
            Error::Conflict(e) => (StatusCode::CONFLICT, e.to_string()),
            Error::ResourceNotFound(e) => {
                let v = serde_json::to_string(&e).unwrap_or(e.to_string());
                (StatusCode::NOT_FOUND, v)
            }
            Error::ActiveKeyset(id) => {
                let v = BRError::Generic(format!("Active keyset: {id}"));
                let j = serde_json::to_string(&v).unwrap_or_default();
                (StatusCode::BAD_REQUEST, j)
            }
            Error::InactiveKeyset(id) => {
                let v = BRError::Generic(format!("Inactive keyset: {id}"));
                let j = serde_json::to_string(&v).unwrap_or_default();
                (StatusCode::BAD_REQUEST, j)
            }

            Error::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            Error::ServiceUnavailable => (StatusCode::SERVICE_UNAVAILABLE, String::new()),
            Error::Unavailable(suerror) => (
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::to_string(&suerror).unwrap_or_default(),
            ),
        };

        response.into_response()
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
