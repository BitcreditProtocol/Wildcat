// ----- standard library imports
use std::sync::Arc;
// ----- extra library imports
use axum::extract::{Json, Path, Query, State};
use bcr_common::{
    cashu, ecash,
    wire::{clowder as wire_clowder, exchange as wire_exchange, treasury as wire_treasury},
};
// ----- local imports
use crate::{
    ebill,
    error::{Error, Result},
    foreign, onchain, vault,
};

// ----- end imports

// ----- sat APIs
#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn request_to_pay_ebill(
    State(ctrl): State<Arc<ebill::Service>>,
    Json(request): Json<wire_treasury::RequestToPayFromEBillRequest>,
) -> Result<Json<wire_treasury::RequestToPayFromEBillResponse>> {
    ctrl.request_to_pay_ebill(request.ebill_id, request.rate, request.deadline)
        .await?;
    let response = wire_treasury::RequestToPayFromEBillResponse {};
    Ok(Json(response))
}

pub async fn try_htlc_swap(
    State(ctrl): State<Arc<foreign::Service>>,
    Json(request): Json<wire_exchange::HtlcSwapAttemptRequest>,
) -> Result<Json<u64>> {
    let now = time::OffsetDateTime::now_utc();
    let amount = ctrl.try_swap_htlc(&request.preimage, now).await?;
    Ok(Json(amount))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn new_ebill_mintop(
    State(ctrl): State<Arc<ebill::Service>>,
    Json(request): Json<wire_treasury::NewMintOperationRequest>,
) -> Result<Json<wire_treasury::NewMintOperationResponse>> {
    let now = time::OffsetDateTime::now_utc();
    ctrl.new_minting_operation(
        request.quote_id,
        request.kid.into(),
        cashu::PublicKey::from(request.pub_key),
        request.amount,
        request.discounted,
        request.bill_id,
        now,
    )
    .await?;
    let response = wire_treasury::NewMintOperationResponse {};
    Ok(Json(response))
}

fn convert_ebill_mintop_status(status: ebill::MintOperation) -> wire_treasury::MintOperationStatus {
    wire_treasury::MintOperationStatus {
        kid: status.kid.into(),
        quote_id: status.uid,
        target: status.target,
        current: status.minted,
    }
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn ebill_mintop_status(
    State(ctrl): State<Arc<ebill::Service>>,
    Path(qid): Path<uuid::Uuid>,
) -> Result<Json<wire_treasury::MintOperationStatus>> {
    let status = ctrl.mintop_status(qid).await?;
    let status = convert_ebill_mintop_status(status);
    Ok(Json(status))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn list_ebill_mintops(
    State(ctrl): State<Arc<ebill::Service>>,
    Path(kid): Path<cashu::Id>,
) -> Result<Json<Vec<uuid::Uuid>>> {
    let mint_ops = ctrl.list_mintops_for_kid(kid).await?;
    let response = mint_ops.into_iter().map(|mop| mop.uid).collect();
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn store_fees_proofs(
    State(ctrl): State<Arc<vault::Service>>,
    Json(request): Json<wire_treasury::StoreProofsRequest>,
) -> Result<Json<wire_treasury::StoreProofsResponse>> {
    let c_proofs = request.proofs.into_iter().map(From::from).collect();
    ctrl.store_proofs(c_proofs).await?;
    let response = wire_treasury::StoreProofsResponse {};
    Ok(Json(response))
}

#[derive(Debug, serde::Deserialize)]
pub struct FeesTokenParams {
    /// the unit of the collected fees, sat if not given
    #[serde(default)]
    unit: ecash::CurrencyUnit,
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn generate_fees_token(
    State(ctrl): State<Arc<vault::Service>>,
    Query(params): Query<FeesTokenParams>,
) -> Result<Json<wire_treasury::FeesTokenResponse>> {
    let now = time::OffsetDateTime::now_utc();
    let token = ctrl.generate_token(params.unit, now).await?;
    let total = token.value()?.to_u64();
    let unit = token
        .unit()
        .map(ecash::CurrencyUnit::try_from)
        .transpose()
        .map_err(|e| Error::Internal(format!("fees token unit: {e}")))?
        .unwrap_or_default();
    let response = wire_treasury::FeesTokenResponse {
        token: token.to_string(),
        total,
        unit,
    };
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn add_reserve(
    State(ctrl): State<Arc<onchain::Service>>,
    Json(request): Json<wire_clowder::AddReserveRequest>,
) -> Result<Json<wire_clowder::AddReserveResponse>> {
    let now = time::OffsetDateTime::now_utc();
    let response = ctrl.add_reserve(request, now).await?;
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn get_reserve(
    State(ctrl): State<Arc<onchain::Service>>,
    Path(reserve_id): Path<uuid::Uuid>,
) -> Result<Json<wire_clowder::AddReserveResponse>> {
    let response = ctrl.get_reserve(reserve_id).await?;
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn treasury_balance(
    State(ctrl): State<vault::Reserve>,
) -> Result<Json<wire_treasury::TreasuryBalanceResponse>> {
    let now = time::OffsetDateTime::now_utc();
    let balance = ctrl.0.balance(now).await?;
    let response = wire_treasury::TreasuryBalanceResponse {
        debit: balance.debit.to_u64(),
        debit_reserved: balance.debit_reserved.to_u64(),
        credit: balance.credit.to_u64(),
    };
    Ok(Json(response))
}

impl From<foreign::MintBalance> for wire_treasury::ForeignBalanceEntry {
    fn from(balance: foreign::MintBalance) -> Self {
        Self {
            mint_id: balance.mint_id,
            unit: balance.unit,
            cr_settled: balance.cr_settled,
            cr_unsettled: balance.cr_unsettled,
            db_settled: balance.db_settled,
            db_unsettled: balance.db_unsettled,
        }
    }
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn foreign_balance(
    State(ctrl): State<Arc<foreign::Service>>,
) -> Result<Json<wire_treasury::ForeignBalanceResponse>> {
    let now = time::OffsetDateTime::now_utc();
    let balances = ctrl.balance(now).await?;
    let balances = balances.into_iter().map(Into::into).collect();
    let response = wire_treasury::ForeignBalanceResponse { balances };
    Ok(Json(response))
}

fn convert_denied_meltop(mo: onchain::DeniedMeltOperation) -> wire_treasury::DeniedMeltOp {
    wire_treasury::DeniedMeltOp {
        id: mo.qid,
        amount: mo.inputs,
        created: mo.created,
    }
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn list_denied_meltops(
    State(ctrl): State<Arc<onchain::Service>>,
) -> Result<Json<wire_treasury::DeniedMeltOperations>> {
    let ops = ctrl.list_denied_meltops().await?;
    let ops = ops.into_iter().map(convert_denied_meltop).collect();
    let response = wire_treasury::DeniedMeltOperations { ops };
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn delete_denied_meltop(
    State(ctrl): State<Arc<onchain::Service>>,
    Path(qid): Path<uuid::Uuid>,
) -> Result<()> {
    ctrl.delete_denied_meltop(qid).await?;
    Ok(())
}
