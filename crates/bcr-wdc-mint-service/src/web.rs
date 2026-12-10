// ----- standard library imports
use std::sync::Arc;
// ----- extra library imports
use axum::extract::{Json, Path, Query, State};
use bcr_common::{
    cashu,
    client::ebill::Client as EbillClient,
    ecash,
    wire::{keys as wire_keys, melt as wire_melt, mint as wire_mint, swap as wire_swap},
};
use bcr_wdc_utils::nut19;
// ----- local imports
use crate::{core, ebill, error::Result, onchain, vault};

// ----- end imports

/// --------------------------- Look up keysets info
#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn lookup_keyset(
    State(ctrl): State<Arc<core::Service>>,
    Path(kid): Path<cashu::Id>,
) -> Result<Json<cashu::KeySetInfo>> {
    tracing::debug!("Received keyset lookup request");

    let info = ctrl.info(kid).await?;
    Ok(Json(info.into()))
}

/// --------------------------- list keysets info
fn convert_keyset_filters(filters: wire_keys::KeysetInfoFilters) -> core::service::ListFilters {
    core::service::ListFilters {
        unit: filters.unit,
        min_expiration: filters.min_expiration,
        max_expiration: filters.max_expiration,
    }
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn list_keysets(
    State(ctrl): State<Arc<core::Service>>,
    Query(filters): Query<wire_keys::KeysetInfoFilters>,
) -> Result<Json<cashu::KeysetResponse>> {
    tracing::debug!("Received keysets list request");

    let list_filters = convert_keyset_filters(filters);
    let infos = ctrl
        .list_info(list_filters)
        .await?
        .into_iter()
        .map(cashu::KeySetInfo::from)
        .collect();
    let response = cashu::KeysetResponse { keysets: infos };
    Ok(Json(response))
}

/// --------------------------- Look up keys
#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn lookup_keys_v1(
    State(ctrl): State<Arc<core::Service>>,
    Path(kid): Path<cashu::Id>,
) -> Result<Json<cashu::KeysResponse>> {
    let mint_keyset = ctrl.keys(kid).await?;
    let c_keyset = cashu::KeySet {
        active: None,
        keys: cashu::Keys::from(mint_keyset.keys),
        final_expiry: mint_keyset.final_expiry,
        unit: mint_keyset.unit.into(),
        id: mint_keyset.id.into(),
        input_fee_ppk: mint_keyset.input_fee_ppk,
    };
    let response = cashu::KeysResponse {
        keysets: vec![c_keyset],
    };
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn lookup_keys_v2(
    State(ctrl): State<Arc<core::Service>>,
    Path(kid): Path<cashu::Id>,
) -> Result<Json<ecash::KeySet>> {
    let mint_keyset = ctrl.keys(kid).await?;
    let keyset = ecash::KeySet {
        active: None,
        keys: cashu::Keys::from(mint_keyset.keys),
        final_expiry: mint_keyset.final_expiry,
        unit: mint_keyset.unit,
        id: mint_keyset.id,
        input_fee_ppk: mint_keyset.input_fee_ppk,
    };
    Ok(Json(keyset))
}
/// --------------------------- Restore signatures
#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn restore(
    State(ctrl): State<Arc<core::Service>>,
    Json(req): Json<cashu::RestoreRequest>,
) -> Result<Json<cashu::RestoreResponse>> {
    let mut response = cashu::RestoreResponse {
        outputs: Vec::new(),
        signatures: Vec::new(),
    };
    for blind in req.outputs.into_iter() {
        let sign_opt = ctrl.search_signature(&blind).await?;
        if let Some(signature) = sign_opt {
            response.signatures.push(signature);
            response.outputs.push(blind);
        }
    }
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl, cache))]
pub async fn commit_to_swap(
    State(ctrl): State<Arc<core::Service>>,
    State(cache): State<Arc<dyn nut19::Cache>>,
    Json(request): Json<wire_swap::SwapCommitmentRequest>,
) -> Result<Json<wire_swap::SwapCommitmentResponse>> {
    let now = time::OffsetDateTime::now_utc();
    let key = nut19::swap_commitment::request_to_key(request.clone());
    if let Some(blob) = cache.load(key).await {
        let response = nut19::swap_commitment::blob_to_response(blob);
        return Ok(Json(response));
    }
    let (content, commitment) = ctrl.commit_to_swap(request, now).await?;
    let response = wire_swap::SwapCommitmentResponse {
        content,
        commitment,
    };
    let blob = nut19::swap_commitment::response_to_blob(&response);
    cache.store_and_clean(key, blob, now).await;
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl, vault_srvc, cache))]
pub async fn swap_tokens(
    State(ctrl): State<Arc<core::Service>>,
    State(vault_srvc): State<Arc<vault::Service>>,
    State(cache): State<Arc<dyn nut19::Cache>>,
    Json(request): Json<wire_swap::SwapRequest>,
) -> Result<Json<wire_swap::SwapResponse>> {
    let now = time::OffsetDateTime::now_utc();
    let key = nut19::swap::request_to_key(request.clone());
    if let Some(blob) = cache.load(key).await {
        let response = nut19::swap::blob_to_response(blob);
        return Ok(Json(response));
    }
    let treasury = core::clients::VaultSrvc { vault: vault_srvc };
    let wire_swap::SwapRequest {
        inputs,
        outputs,
        commitment,
    } = request;
    let c_signatures = ctrl
        .swap(&treasury, inputs, outputs, commitment, now)
        .await?;
    let signatures = c_signatures
        .into_iter()
        .map(ecash::BlindSignature::from)
        .collect::<Vec<_>>();
    let response = wire_swap::SwapResponse { signatures };
    let blob = nut19::swap::response_to_blob(&response);
    cache.store_and_clean(key, blob, now).await;
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl, cache))]
pub async fn signed_commit_to_swap(
    State(ctrl): State<Arc<core::Service>>,
    State(cache): State<Arc<dyn nut19::Cache>>,
    Json(request): Json<wire_swap::SignedSwapCommitmentRequest>,
) -> Result<Json<wire_swap::SwapCommitmentResponse>> {
    let now = time::OffsetDateTime::now_utc();
    let key = nut19::swap_commitment::signed_request_to_key(&request);
    if let Some(blob) = cache.load(key).await {
        let response = nut19::swap_commitment::blob_to_response(blob);
        return Ok(Json(response));
    }
    let (content, commitment) = ctrl
        .signed_commit_to_swap(request.payload, request.signature, now)
        .await?;
    let response = wire_swap::SwapCommitmentResponse {
        content,
        commitment,
    };
    let blob = nut19::swap_commitment::response_to_blob(&response);
    cache.store_and_clean(key, blob, now).await;
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn check_state(
    State(ctrl): State<Arc<core::Service>>,
    Json(request): Json<cashu::CheckStateRequest>,
) -> Result<Json<cashu::CheckStateResponse>> {
    let now = time::OffsetDateTime::now_utc();
    let states = ctrl.check_state(&request.ys, now).await?;
    let response = cashu::CheckStateResponse { states };
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl, core_srvc, ebill_cl, cache))]
pub async fn mint_ebill(
    State(ctrl): State<Arc<ebill::Service>>,
    State(core_srvc): State<Arc<core::Service>>,
    State(ebill_cl): State<Arc<EbillClient>>,
    State(cache): State<Arc<dyn nut19::Cache>>,
    Json(request): Json<wire_mint::EbillMintRequest>,
) -> Result<Json<wire_mint::EbillMintResponse>> {
    let now = time::OffsetDateTime::now_utc();
    let key = nut19::ebill::mint::request_to_key(request.clone());
    if let Some(blob) = cache.load(key).await {
        let response = nut19::ebill::mint::blob_to_response(blob);
        return Ok(Json(response));
    }
    let wdc_cl = ebill::WildcatCl {
        core: core_srvc,
        ebill: ebill_cl,
    };
    let response = ctrl.mint(&wdc_cl, request).await?;
    let blob = nut19::ebill::mint::response_to_blob(&response);
    cache.store_and_clean(key, blob, now).await;
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl, clowder, core_srvc, cache))]
pub async fn melt_quote_onchain(
    State(ctrl): State<Arc<onchain::Service>>,
    State(clowder): State<Arc<dyn onchain::ClowderClient>>,
    State(core_srvc): State<Arc<core::Service>>,
    State(cache): State<Arc<dyn nut19::Cache>>,
    Json(request): Json<wire_melt::MeltQuoteOnchainRequest>,
) -> Result<Json<wire_melt::MeltQuoteOnchainResponse>> {
    let now = time::OffsetDateTime::now_utc();
    let key = nut19::onchain::melt_quote::request_to_key(request.clone());
    if let Some(blob) = cache.load(key).await {
        let response = nut19::onchain::melt_quote::blob_to_response(blob);
        return Ok(Json(response));
    }
    let wdc = onchain::WildcatCl { core: core_srvc };
    let response = ctrl
        .create_onchain_melt_quote(&wdc, clowder.as_ref(), request, now)
        .await?;
    let blob = nut19::onchain::melt_quote::response_to_blob(&response);
    cache.store_and_clean(key, blob, now).await;
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl, clowder, core_srvc, vault_srvc, cache))]
pub async fn melt_onchain(
    State(ctrl): State<Arc<onchain::Service>>,
    State(clowder): State<Arc<dyn onchain::ClowderClient>>,
    State(core_srvc): State<Arc<core::Service>>,
    State(vault_srvc): State<Arc<vault::Service>>,
    State(cache): State<Arc<dyn nut19::Cache>>,
    Json(request): Json<wire_melt::MeltOnchainRequest>,
) -> Result<Json<wire_melt::MeltOnchainResponse>> {
    let now = time::OffsetDateTime::now_utc();
    let key = nut19::onchain::melt::request_to_key(request.clone());
    if let Some(blob) = cache.load(key).await {
        let response = nut19::onchain::melt::blob_to_response(blob);
        return Ok(Json(response));
    }
    let wdc = onchain::WildcatCl { core: core_srvc };
    let vault = onchain::VaultSrvc { vault: vault_srvc };
    let response = ctrl
        .melt_onchain(&wdc, clowder.as_ref(), &vault, request, now)
        .await?;
    let blob = nut19::onchain::melt::response_to_blob(&response);
    cache.store_and_clean(key, blob, now).await;
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl, clowder))]
pub async fn melt_onchain_estimate(
    State(ctrl): State<Arc<onchain::Service>>,
    State(clowder): State<Arc<dyn onchain::ClowderClient>>,
    Json(request): Json<wire_melt::MeltOnchainEstimateRequest>,
) -> Result<Json<wire_melt::MeltOnchainEstimateResponse>> {
    let response = ctrl
        .estimate_onchain_melt(clowder.as_ref(), request)
        .await?;
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl))]
pub async fn melt_onchain_config(
    State(ctrl): State<Arc<onchain::Service>>,
) -> Result<Json<wire_melt::MeltOnchainConfigResponse>> {
    let response = wire_melt::MeltOnchainConfigResponse {
        melt_fee_ppk: ctrl.melt_fee_ppk,
    };
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl, clowder, core_srvc))]
pub async fn mint_quote_onchain(
    State(ctrl): State<Arc<onchain::Service>>,
    State(clowder): State<Arc<dyn onchain::ClowderClient>>,
    State(core_srvc): State<Arc<core::Service>>,
    Json(request): Json<wire_mint::OnchainMintQuoteRequest>,
) -> Result<Json<wire_mint::OnchainMintQuoteResponse>> {
    let now = time::OffsetDateTime::now_utc();
    let wdc = onchain::WildcatCl { core: core_srvc };
    let response = ctrl
        .create_onchain_mint_quote(&wdc, clowder.as_ref(), request, now)
        .await?;
    Ok(Json(response))
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(ctrl, clowder))]
pub async fn mint_onchain(
    State(ctrl): State<Arc<onchain::Service>>,
    State(clowder): State<Arc<dyn onchain::ClowderClient>>,
    Json(request): Json<wire_mint::OnchainMintRequest>,
) -> Result<Json<cashu::MintResponse>> {
    let signatures = ctrl
        .mint_onchain(clowder.as_ref(), request.quote, request.alpha_id)
        .await?;
    let response = cashu::MintResponse { signatures };
    Ok(Json(response))
}
