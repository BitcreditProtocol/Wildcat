// ----- standard library imports
// ----- extra library imports
use bcr_common::client;
use bcr_wdc_utils::postgres;
use bitcoin::bip32 as btc32;
// ----- local imports

// ----- end imports:

#[derive(Clone, Debug, serde::Deserialize)]
pub struct App {
    pub repository: postgres::DBConnConfig,
    pub clowder_url: client::Url,
    #[serde(default)]
    pub clowder_nkey_seed: Option<String>,
    pub clowder_rest_url: client::Url,
    pub starting_derivation_path: btc32::DerivationPath,
    pub max_expiry_sec: u64,
    pub minimum_keyset_fees_ppk: u64,
    pub cache_expiry_sec: u64,
    pub settle_window_sec: u64,
    pub ebill: Ebill,
    pub ebill_url: client::Url,
    pub onchain: Onchain,
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct Onchain {
    pub monitor_interval_sec: u32,
    pub melt_quote_expiry_seconds: u32,
    pub mint_quote_expiry_seconds: u32,
    pub min_confirmations: u32,
    pub melt_fee_ppk: u64,
    pub min_mint_threshold: bitcoin::Amount,
    #[serde(default = "default_min_feerate_sat_per_vb")]
    pub min_feerate_sat_per_vb: f64,
}

fn default_min_feerate_sat_per_vb() -> f64 {
    0.1
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct Ebill {
    #[serde(default = "default_multiplier")]
    pub multiplier: u64,
}

fn default_multiplier() -> u64 {
    1
}
