// ----- standard library imports
// ----- extra library imports
use bcr_common::{
    client::admin::treasury::{web_ep, Client as TreasuryClient},
    wire::melt as wire_melt,
};
// ----- local imports

#[tokio::test]
async fn melt_onchain_config() {
    let (server, ctrl) = bcr_wdc_mint_service::test_utils::build_test_server(None).await;
    let response = server.get(web_ep::MELT_ONCHAIN_CONFIG_V1).await;
    response.assert_status_ok();
    let config: wire_melt::MeltOnchainConfigResponse = response.json();
    assert_eq!(config.melt_fee_ppk, ctrl.onchain.melt_fee_ppk);
}

#[tokio::test]
async fn denied_meltops() {
    let (server, _) = bcr_wdc_mint_service::test_utils::build_test_server(None).await;
    let server_url = server.server_address().expect("address");
    let client = TreasuryClient::new(server_url);

    let denied = client.list_denied().await.expect("list denied meltops");
    assert!(denied.is_empty());
    let missing = client.delete_denied(uuid::Uuid::new_v4()).await;
    assert!(missing.is_err());
}
