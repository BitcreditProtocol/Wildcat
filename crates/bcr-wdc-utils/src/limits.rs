// ----- standard library imports
// ----- extra library imports
use bcr_common::ecash;
// ----- local imports

// ----- end imports

pub const MAX_BILL_SUM_USD_CENTS: u64 = 1_000_000 * 100;

pub fn max_bill_sum(unit: ecash::CurrencyUnit) -> Option<u64> {
    match unit.to_string().as_str() {
        "usd" => Some(MAX_BILL_SUM_USD_CENTS),
        "sat" => Some(bitcoin::Amount::MAX_MONEY.to_sat()),
        "btc" => Some(bitcoin::Amount::MAX_MONEY.to_btc().round() as u64),
        _ => return None,
    }
}
