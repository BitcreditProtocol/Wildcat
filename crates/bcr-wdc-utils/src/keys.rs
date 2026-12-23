// ----- standard library imports
use std::collections::{BTreeMap, HashMap};
// ----- extra library imports
use bcr_common::{cashu, ecash};
use bitcoin::{bip32 as btc32, secp256k1 as secp};
// ----- local imports

// ----- end imports

pub fn default_denominations() -> Vec<u64> {
    // 50 denominations, 2^0 to 2^49 sat, cover half the bitcoin supply in one onchain mint quote
    const MAX_ORDER: u8 = 49;
    (0..=MAX_ORDER).map(|i| 2u64.pow(i as u32)).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MintKeysEntry {
    pub id: ecash::Id,
    pub unit: ecash::CurrencyUnit,
    pub active: bool,
    pub valid_from: u64,
    pub derivation_path: btc32::DerivationPath,
    pub derivation_path_index: Option<u32>,
    pub amounts: Vec<u64>,
    pub input_fee_ppk: u64,
    pub final_expiry: Option<u64>,
    pub keys: BTreeMap<u64, secp::SecretKey>,
}

impl From<MintKeysEntry> for ecash::MintKeySet {
    fn from(entry: MintKeysEntry) -> Self {
        Self {
            id: entry.id,
            unit: entry.unit,
            input_fee_ppk: entry.input_fee_ppk,
            final_expiry: entry.final_expiry,
            keys: entry.keys,
        }
    }
}

impl From<MintKeysEntry> for ecash::MintKeySetInfo {
    fn from(entry: MintKeysEntry) -> Self {
        Self {
            id: entry.id,
            unit: entry.unit,
            active: entry.active,
            valid_from: entry.valid_from,
            derivation_path: entry.derivation_path,
            derivation_path_index: entry.derivation_path_index,
            amounts: entry.amounts,
            input_fee_ppk: entry.input_fee_ppk,
            final_expiry: entry.final_expiry,
        }
    }
}

pub fn from_entry(entry: MintKeysEntry) -> (ecash::MintKeySetInfo, ecash::MintKeySet) {
    let MintKeysEntry {
        id,
        unit,
        active,
        valid_from,
        derivation_path,
        derivation_path_index,
        amounts,
        input_fee_ppk,
        final_expiry,
        keys,
    } = entry;
    let info = ecash::MintKeySetInfo {
        id,
        unit: unit.clone(),
        active,
        valid_from,
        derivation_path,
        derivation_path_index,
        amounts,
        input_fee_ppk,
        final_expiry,
    };
    let keyset = ecash::MintKeySet {
        id,
        unit,
        input_fee_ppk,
        final_expiry,
        keys,
    };
    (info, keyset)
}

pub fn to_entry(info: ecash::MintKeySetInfo, keyset: ecash::MintKeySet) -> MintKeysEntry {
    MintKeysEntry {
        id: info.id,
        unit: info.unit,
        active: info.active,
        valid_from: info.valid_from,
        derivation_path: info.derivation_path,
        derivation_path_index: info.derivation_path_index,
        amounts: info.amounts,
        input_fee_ppk: info.input_fee_ppk,
        final_expiry: info.final_expiry,
        keys: keyset.keys,
    }
}

pub fn kinfos_list_to_map(
    kinfos: Vec<ecash::MintKeySetInfo>,
) -> HashMap<cashu::Id, ecash::KeySetInfo> {
    HashMap::from_iter(
        kinfos
            .into_iter()
            .map(|kinfo| (kinfo.id.into(), kinfo.into())),
    )
}

pub use bcr_common::core::keys::{to_fee_and_amounts, to_keyset};
