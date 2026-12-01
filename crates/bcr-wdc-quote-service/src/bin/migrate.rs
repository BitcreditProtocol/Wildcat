// ----- standard library imports
// ----- extra library imports
use bcr_wdc_quote_service::persistence::{self, Repository as _};
// ----- local imports

// ----- end imports

fn default_batch_size() -> usize {
    100
}

#[derive(Debug, serde::Deserialize)]
struct MigrateConfig {
    appcfg: bcr_wdc_quote_service::AppConfig,
    /// rows read from SurrealDB per query, overridable via QUOTE_SERVICE__BATCH_SIZE
    #[serde(default = "default_batch_size")]
    batch_size: usize,
}

#[tokio::main]
async fn main() {
    let dry_run = std::env::args().any(|a| a == "--dry-run");
    let settings = config::Config::builder()
        .add_source(config::File::with_name("config.toml"))
        .add_source(config::Environment::with_prefix("QUOTE_SERVICE").separator("__"))
        .build()
        .expect("Failed to build config");
    let cfg: MigrateConfig = settings
        .try_deserialize()
        .expect("Failed to parse migrate config");
    let batch_size = cfg.batch_size;
    assert!(batch_size > 0, "batch_size must be greater than 0");
    // Connect to SurrealDB (source)
    let surreal_quotes = persistence::surreal::DBQuotes::new(cfg.appcfg.repository)
        .await
        .expect("Failed to connect to SurrealDB");
    let migrated = surreal_quotes
        .is_migrated()
        .await
        .expect("Failed to read migration marker from SurrealDB");
    if migrated {
        println!("quote DB already migrated, nothing to do");
        return;
    }
    if dry_run {
        println!("DRY RUN: Would migrate");
        let quotes = surreal_quotes
            .count_quotes()
            .await
            .expect("Failed to count quotes in SurrealDB");
        println!("   {quotes} quotes in SurrealDB");
        return;
    }
    // Connect to PostgreSQL (destination)
    bcr_wdc_utils::db::postgres::run_migration(&cfg.appcfg.repository_new).await;
    let pool = bcr_wdc_utils::db::postgres::connect(&cfg.appcfg.repository_new)
        .await
        .expect("Failed to connect to PostgreSQL");
    let sqlx_quotes = persistence::sqlx::DBQuotes::from_pool(pool);
    // quotes are read in batches of `batch_size` rows, to bound memory usage
    let mut start = 0;
    loop {
        let quotes = surreal_quotes
            .dump_quotes(start, batch_size)
            .await
            .expect("Failed to list quotes from SurrealDB");
        let len = quotes.len();
        for quote in quotes {
            let qid = quote.id;
            if let Err(e) = sqlx_quotes.store(quote).await {
                eprintln!("Failed to migrate quote {qid}: {e}");
                std::process::exit(1);
            }
        }
        start += len;
        if len < batch_size {
            break;
        }
    }
    println!("Found {start} quotes in SurrealDB");
    surreal_quotes
        .mark_migrated()
        .await
        .expect("Failed to mark quote DB as migrated in SurrealDB");
    println!("Migration complete");
}
