// ----- standard library imports
use std::{str::FromStr, sync::Arc};
// ----- extra library imports
use axum::{
    extract::FromRef,
    routing::{delete, get, patch, post},
    Router,
};
use bcr_common::{
    cashu,
    client::{
        admin::{clowder::Client as ClowderClient, notification::Client as NotificationClient},
        core::Client as CoreClient,
        ebill::Client as EBillClient,
        quote,
        treasury::Client as TreasuryClient,
        Url as ClientUrl,
    },
    wire::clowder as wire_clowder,
};
use bcr_wdc_utils::{db, routine::RoutineHandle, surreal};
// ----- local modules
mod admin;
mod client;
mod error;
mod monitor;
pub mod persistence;
mod quotes;
mod service;
mod web;
// ----- local imports

// ----- end imports

use bcr_common::TStamp;

pub const MINIMUM_MONITOR_INTERVAL_SECONDS: u64 = 5;
pub const NOTIFICATION_TIMEOUT: time::SignedDuration = time::SignedDuration::seconds(3);

#[derive(Clone, Debug, serde::Deserialize)]
pub struct AppConfig {
    pub repository: surreal::DBConnConfig,
    pub repository_new: db::postgres::DBConnConfig,
    core_url: ClientUrl,
    treasury_url: ClientUrl,
    ebill_url: ClientUrl,
    clowder_url: reqwest::Url,
    notification_url: ClientUrl,
    monitor_interval_seconds: u64,
    user_decision_retention_seconds: u64,
}

#[derive(Clone, FromRef)]
pub struct AppController {
    quote: Arc<service::Service>,
}

pub async fn init_app(cfg: AppConfig) -> (AppController, RoutineHandle) {
    let AppConfig {
        repository: quotes,
        repository_new: quotes_new,
        core_url,
        treasury_url,
        ebill_url,
        clowder_url,
        notification_url,
        monitor_interval_seconds,
        user_decision_retention_seconds,
    } = cfg;
    let surreal_quotes = persistence::surreal::DBQuotes::new(quotes)
        .await
        .expect("DB connection to quotes failed");
    let migrated = surreal_quotes
        .is_migrated()
        .await
        .expect("Failed to read migration marker");
    let backend = db::select_db_backend("quote-service", migrated, quotes_new.clone());
    let quotes_repository: Box<dyn persistence::Repository> = match backend {
        db::DBBackend::Surreal => Box::new(surreal_quotes),
        db::DBBackend::Postgres | db::DBBackend::DefaultPostgres => {
            db::postgres::run_migration(&quotes_new).await;
            let pool = db::postgres::connect(&quotes_new)
                .await
                .expect("Failed to connect to PostgreSQL");
            Box::new(persistence::sqlx::DBQuotes::from_pool(pool))
        }
    };

    let clwdr_cl = ClowderClient::new(clowder_url);
    let public_key = clwdr_cl
        .get_info()
        .await
        .expect("Failed to get Clowder ID")
        .node_id;
    let wire_clowder::MintUrlResponse { mint_url, .. } = clwdr_cl
        .get_mint_url(&public_key)
        .await
        .expect("Failed to get mint URL");
    let core = CoreClient::new(core_url);
    let treasury_cl = TreasuryClient::new(treasury_url);
    let ebill = EBillClient::new(ebill_url);
    let notifcation_tout = NOTIFICATION_TIMEOUT.try_into().expect("timeout conversion");
    let notification = NotificationClient::new(notification_url, notifcation_tout);
    let wdc_cl = client::WildcatCl {
        core,
        treasury: treasury_cl,
        ebill,
        notification,
    };
    let cashu_mint_url =
        cashu::MintUrl::from_str(mint_url.as_ref()).expect("cashu::MintUrl == reqwest::Url");
    let user_decision_retention = time::Duration::seconds(user_decision_retention_seconds as i64);
    let quoting_service = service::Service {
        wdc_client: Box::new(wdc_cl),
        quotes: quotes_repository,
        mint_url: cashu_mint_url,
        user_decision_retention,
    };
    let quote = Arc::new(quoting_service);
    let monitor = monitor::EbillMonitor {
        srvc: quote.clone(),
    };
    let interval = std::time::Duration::from_secs(std::cmp::max(
        monitor_interval_seconds,
        MINIMUM_MONITOR_INTERVAL_SECONDS,
    ));
    let routine_handle = RoutineHandle::new(monitor, interval);
    (AppController { quote }, routine_handle)
}

pub fn routes<Cntrlr>(ctrl: Cntrlr) -> Router
where
    Arc<service::Service>: FromRef<Cntrlr> + Send + Sync + 'static,
    Cntrlr: Send + Sync + Clone + 'static,
{
    let web = Router::new()
        .route("/health", get(get_health))
        .route(quote::web_ep::ENQUIRE_V1, post(web::enquire_quote_v1))
        // same borsh payload as v1, served for wallets on the newer client
        .route(quote::web_ep::ENQUIRE_V2, post(web::enquire_quote))
        .route(quote::web_ep::LOOKUP_V1, get(web::lookup_quote))
        .route(quote::web_ep::RESOLVE_V1, delete(web::cancel))
        .route(quote::web_ep::RESOLVE_V1, patch(web::resolve_offer));

    let admin = Router::new()
        .route(quote::admin_ep::LIST, get(admin::list_quotes))
        .route(quote::admin_ep::LOOKUP, get(admin::lookup_quote))
        .route(quote::admin_ep::UPDATE, patch(admin::update_quote))
        .route(
            quote::admin_ep::ENABLE_MINTING,
            patch(admin::enable_minting),
        )
        .route(
            quote::admin_ep::SHARED_EBILL_HISTORY,
            get(admin::get_shared_ebill_history),
        );

    Router::new().merge(web).merge(admin).with_state(ctrl)
}

async fn get_health() -> &'static str {
    "{ \"status\": \"OK\" }"
}
