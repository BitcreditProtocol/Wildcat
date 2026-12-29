// ----- standard library imports
use std::sync::Arc;
// ----- extra library imports
use axum::extract::{Json, Path, State};
use bcr_common::{
    cashu,
    client::clowder::ClowderNatsClient,
    wire::{
        clowder as wire_clowder, exchange as wire_exchange, melt as wire_melt, mint as wire_mint,
    },
};
use bcr_wdc_utils::nut19;
use bitcoin::base64::prelude::*;
// ----- local imports
use crate::{ebill, error::Result, foreign, onchain, vault};

// ----- end imports

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn online_exchange(
    State(ctrl): State<Arc<foreign::Service>>,
    Json(request): Json<wire_exchange::OnlineExchangeRequest>,
) -> Result<Json<wire_exchange::OnlineExchangeResponse>> {
    let wire_exchange::OnlineExchangeRequest {
        proofs,
        exchange_path,
    } = request;

    let now = time::OffsetDateTime::now_utc();
    let signatures = ctrl.online_exchange(proofs, exchange_path, now).await?;
    let response = wire_exchange::OnlineExchangeResponse { proofs: signatures };
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn offline_redeem_exchange(
    State(ctrl): State<Arc<foreign::Service>>,
    Json(request): Json<wire_exchange::RedeemOfflineExchangeRequest>,
) -> Result<Json<wire_exchange::RedeemOfflineExchangeResponse>> {
    let signatures = ctrl.redeem_offline_exchange(request).await?;
    Ok(Json(wire_exchange::RedeemOfflineExchangeResponse {
        signatures,
    }))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl, clwdr_nats))]
pub async fn offline_exchange(
    State(ctrl): State<Arc<foreign::Service>>,
    State(clwdr_nats): State<Arc<ClowderNatsClient>>,
    Json(request): Json<wire_exchange::OfflineExchangeRequest>,
) -> Result<Json<wire_exchange::OfflineExchangeResponse>> {
    let now = time::OffsetDateTime::now_utc();
    let proofs = ctrl
        .offline_exchange(
            request.fingerprints,
            request.hashes,
            request.wallet_pk,
            request.wallet_signature,
            now,
        )
        .await?;
    let payload = wire_exchange::OfflineExchangePayload { proofs };
    let serialized = borsh::to_vec(&payload)?;
    let request = wire_clowder::OfflineExchangeSignRequest {
        payload: serialized.clone(),
    };
    let signature = clwdr_nats.sign_offline_exchange(request).await?.signature;
    let content = BASE64_STANDARD.encode(&serialized);
    let response = wire_exchange::OfflineExchangeResponse { content, signature };
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl, vault_srvc, reserve, cache))]
pub async fn melt_quote_onchain(
    State(ctrl): State<Arc<onchain::Service>>,
    State(vault_srvc): State<Arc<vault::Service>>,
    State(reserve): State<vault::Reserve>,
    State(cache): State<Arc<dyn nut19::Cache>>,
    Json(request): Json<wire_melt::MeltQuoteOnchainRequest>,
) -> Result<Json<wire_melt::MeltQuoteOnchainResponse>> {
    let now = time::OffsetDateTime::now_utc();
    let key = nut19::onchain::melt_quote::request_to_key(request.clone());
    if let Some(blob) = cache.load(key).await {
        let response = nut19::onchain::melt_quote::blob_to_response(blob);
        return Ok(Json(response));
    }
    let vault = onchain::VaultSrvc {
        vault: vault_srvc,
        reserve,
    };
    let response = ctrl.create_onchain_melt_quote(request, now, &vault).await?;
    let blob = nut19::onchain::melt_quote::response_to_blob(&response);
    cache.store_and_clean(key, blob, now).await;
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl, vault_srvc, reserve, cache))]
pub async fn melt_onchain(
    State(ctrl): State<Arc<onchain::Service>>,
    State(vault_srvc): State<Arc<vault::Service>>,
    State(reserve): State<vault::Reserve>,
    State(cache): State<Arc<dyn nut19::Cache>>,
    Json(request): Json<wire_melt::MeltOnchainRequest>,
) -> Result<Json<wire_melt::MeltOnchainResponse>> {
    let now = time::OffsetDateTime::now_utc();
    let key = nut19::onchain::melt::request_to_key(request.clone());
    if let Some(blob) = cache.load(key).await {
        let response = nut19::onchain::melt::blob_to_response(blob);
        return Ok(Json(response));
    }
    let vault = onchain::VaultSrvc {
        vault: vault_srvc,
        reserve,
    };
    let response = ctrl.melt_onchain(request, now, &vault).await?;
    let blob = nut19::onchain::melt::response_to_blob(&response);
    cache.store_and_clean(key, blob, now).await;
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn melt_onchain_estimate(
    State(ctrl): State<Arc<onchain::Service>>,
    Json(request): Json<wire_melt::MeltOnchainEstimateRequest>,
) -> Result<Json<wire_melt::MeltOnchainEstimateResponse>> {
    let response = ctrl.estimate_onchain_melt(request).await?;
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn melt_onchain_config(
    State(ctrl): State<Arc<onchain::Service>>,
) -> Result<Json<wire_melt::MeltOnchainConfigResponse>> {
    let response = wire_melt::MeltOnchainConfigResponse {
        melt_fee_ppk: ctrl.melt_fee_ppk,
        credit_exchange_fee_ppk: ctrl.credit_exchange_fee_ppk,
    };
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn mint_quote_onchain(
    State(ctrl): State<Arc<onchain::Service>>,
    Json(request): Json<wire_mint::OnchainMintQuoteRequest>,
) -> Result<Json<wire_mint::OnchainMintQuoteResponse>> {
    let now = time::OffsetDateTime::now_utc();
    let response = ctrl.create_onchain_mint_quote(request, now).await?;
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn mint_onchain(
    State(ctrl): State<Arc<onchain::Service>>,
    Json(request): Json<wire_mint::OnchainMintRequest>,
) -> Result<Json<cashu::MintResponse>> {
    let signatures = ctrl.mint_onchain(request.quote, request.alpha_id).await?;
    let response = cashu::MintResponse { signatures };
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn mint_quote_onchain_status(
    State(ctrl): State<Arc<onchain::Service>>,
    Path(qid): Path<uuid::Uuid>,
) -> Result<Json<wire_mint::OnchainMintQuoteStatusResponse>> {
    let response = ctrl.onchain_mint_quote_status(qid).await?;
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn mint_onchain_config(
    State(ctrl): State<Arc<onchain::Service>>,
) -> Result<Json<wire_mint::OnchainMintConfigResponse>> {
    Ok(Json(ctrl.onchain_mint_config()))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl, request), fields(quote = %request.quote))]
pub async fn reclaim_onchain_mint(
    State(ctrl): State<Arc<onchain::Service>>,
    Json(request): Json<wire_mint::OnchainMintReclaimRequest>,
) -> Result<Json<wire_mint::OnchainMintResponse>> {
    let signatures = ctrl.reclaim_onchain_mint(request).await?;
    let response = wire_mint::OnchainMintResponse { signatures };
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl, vault_srvc, cache))]
pub async fn mint_ebill(
    State(ctrl): State<Arc<ebill::Service>>,
    State(vault_srvc): State<Arc<vault::Service>>,
    State(cache): State<Arc<dyn nut19::Cache>>,
    Json(request): Json<wire_mint::EbillMintRequest>,
) -> Result<Json<wire_mint::EbillMintResponse>> {
    let now = time::OffsetDateTime::now_utc();
    let key = nut19::ebill::mint::request_to_key(request.clone());
    if let Some(blob) = cache.load(key).await {
        let response = nut19::ebill::mint::blob_to_response(blob);
        return Ok(Json(response));
    }
    let vault = ebill::VaultSrvc { vault: vault_srvc };
    let response = ctrl.mint(request, &vault).await?;
    let blob = nut19::ebill::mint::response_to_blob(&response);
    cache.store_and_clean(key, blob, now).await;
    Ok(Json(response))
}
