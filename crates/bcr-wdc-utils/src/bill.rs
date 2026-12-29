// ----- standard library imports
// ----- extra library imports
use bcr_common::{
    core::amount,
    ecash::CurrencyUnit,
    rust_decimal::{Decimal, RoundingStrategy},
};
// ----- local imports

// ----- end imports

pub type Result<T> = std::result::Result<T, Error>;
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("btc price {0} is too small to convert a bill sum to sat")]
    BtcPriceTooSmall(Decimal),
    #[error("cannot convert bill sum {amount} {unit} to sat: {source}")]
    Conversion {
        amount: u64,
        unit: CurrencyUnit,
        source: amount::Error,
    },
}

pub const MAX_BILL_SUM_USD_CENTS: u64 = 1_000_000 * 100; // 1 million USD in cents
pub const MIN_EBILL_SUM_USD_CENTS: u64 = 100 * 100; // $100.00 in cents
pub const MIN_EBILL_SUM_SAT: u64 = 546; // dust limit

/// Whether a bill sum lies within the limits of its currency; a currency without limits is
/// refused. A btc amount counts hundred-millionths of a bitcoin, so it is checked in sats.
pub fn verify_bill_sum(sum: amount::Amount) -> bool {
    if sum.unit == CurrencyUnit::usd() {
        (MIN_EBILL_SUM_USD_CENTS..=MAX_BILL_SUM_USD_CENTS).contains(&sum.amount)
    } else if sum.unit == CurrencyUnit::sat() || sum.unit == CurrencyUnit::btc() {
        let amount = bitcoin::Amount::from_sat(sum.amount);
        let min = bitcoin::Amount::from_sat(MIN_EBILL_SUM_SAT);
        amount >= min && amount <= bitcoin::Amount::MAX_MONEY
    } else {
        false
    }
}

/// The rate e-bill records for a bill's request to pay, always priced in sats, and the bill
/// sum it is paid with in sats. `btc_price` is quoted the way markets do, as the price of one
/// bitcoin in the bill's currency (e.g. 45400 for a usd bill), and becomes the sats one unit
/// of that currency is worth; a bill already in bitcoin needs no market price, so `btc_price`
/// is ignored for sat and btc bills.
pub fn request_to_pay_rate(
    bill: amount::Amount,
    btc_price: Decimal,
) -> Result<(amount::ExchangeRate, bitcoin::Amount)> {
    let invalid = |source: amount::Error| Error::Conversion {
        amount: bill.amount,
        unit: bill.unit,
        source,
    };
    if bill.unit == CurrencyUnit::btc() {
        let rate = amount::ExchangeRate::btc_sat();
        let amount = bill
            .to_rate(rate)
            .map_err(invalid)?
            .convert(RoundingStrategy::MidpointNearestEven)
            .map_err(invalid)?;
        let amount = bitcoin::Amount::from_sat(amount.amount);
        return Ok((rate, amount));
    }
    if bill.unit == CurrencyUnit::sat() {
        let rate = amount::ExchangeRate::identity(CurrencyUnit::sat());
        let amount = bitcoin::Amount::from_sat(bill.amount);
        return Ok((rate, amount));
    }
    let sat_rate = amount::ExchangeRate::btc_sat()
        .rate
        .checked_div(btc_price)
        .ok_or(Error::BtcPriceTooSmall(btc_price))?;
    // one unit of the bill's currency is worth `sat_rate` sats
    let rate = amount::ExchangeRate {
        rate: sat_rate,
        base: bill.unit,
        quote: CurrencyUnit::sat(),
    };
    let sat_amount = bill
        .to_rate(rate)
        .map_err(invalid)?
        .convert(RoundingStrategy::ToPositiveInfinity)
        .map_err(invalid)?;
    assert_eq!(sat_amount.unit, CurrencyUnit::sat());
    Ok((rate, bitcoin::Amount::from_sat(sat_amount.amount)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sum(amount: u64, unit: CurrencyUnit) -> amount::Amount {
        amount::Amount { amount, unit }
    }

    #[test]
    fn verify_bill_sum_usd_bounds() {
        let usd = CurrencyUnit::usd();
        assert!(!verify_bill_sum(sum(MIN_EBILL_SUM_USD_CENTS - 1, usd)));
        assert!(verify_bill_sum(sum(MIN_EBILL_SUM_USD_CENTS, usd)));
        assert!(verify_bill_sum(sum(MAX_BILL_SUM_USD_CENTS, usd)));
        assert!(!verify_bill_sum(sum(MAX_BILL_SUM_USD_CENTS + 1, usd)));
    }

    #[test]
    fn verify_bill_sum_bitcoin_bounds() {
        let max = bitcoin::Amount::MAX_MONEY.to_sat();
        for unit in [CurrencyUnit::sat(), CurrencyUnit::btc()] {
            assert!(!verify_bill_sum(sum(MIN_EBILL_SUM_SAT - 1, unit)));
            assert!(verify_bill_sum(sum(MIN_EBILL_SUM_SAT, unit)));
            assert!(verify_bill_sum(sum(max, unit)));
            assert!(!verify_bill_sum(sum(max + 1, unit)));
        }
    }

    #[test]
    fn verify_bill_sum_refuses_unit_without_limits() {
        let gbp = CurrencyUnit::new("gbp").expect("unit");
        assert!(!verify_bill_sum(sum(1_000_000, gbp)));
    }

    #[test]
    fn request_to_pay_rate_usd_bill_priced_in_sats() {
        // $10,000.00 at 50,000 usd per btc is 0.2 btc; one usd is 2000 sats
        let bill = amount::Amount {
            amount: 1_000_000,
            unit: CurrencyUnit::usd(),
        };
        let (rate, sats) = request_to_pay_rate(bill, Decimal::new(50_000, 0)).unwrap();
        let expected = amount::ExchangeRate {
            rate: Decimal::new(2_000, 0),
            base: CurrencyUnit::usd(),
            quote: CurrencyUnit::sat(),
        };
        assert_eq!(rate, expected);
        assert_eq!(sats, bitcoin::Amount::from_sat(20_000_000));
    }

    #[test]
    fn request_to_pay_rate_usd_bill_rounds_up_like_ebill() {
        // $1.23 at 45,400 usd per btc is 2709.251... sats
        let bill = amount::Amount {
            amount: 123,
            unit: CurrencyUnit::usd(),
        };
        let (_, sats) = request_to_pay_rate(bill, Decimal::new(45_400, 0)).unwrap();
        assert_eq!(sats, bitcoin::Amount::from_sat(2_710));
    }

    #[test]
    fn request_to_pay_rate_sat_bill_ignores_btc_price() {
        let bill = amount::Amount {
            amount: 1_234,
            unit: CurrencyUnit::sat(),
        };
        let (rate, sats) = request_to_pay_rate(bill, Decimal::new(45_400, 0)).unwrap();
        assert_eq!(rate, amount::ExchangeRate::identity(CurrencyUnit::sat()));
        assert_eq!(sats, bitcoin::Amount::from_sat(1_234));
    }

    #[test]
    fn request_to_pay_rate_btc_bill_ignores_btc_price() {
        let bill = amount::Amount {
            amount: 150_000_000,
            unit: CurrencyUnit::btc(),
        };
        let (rate, sats) = request_to_pay_rate(bill, Decimal::ZERO).unwrap();
        assert_eq!(rate, amount::ExchangeRate::btc_sat());
        assert_eq!(sats, bitcoin::Amount::from_sat(150_000_000));
    }

    #[test]
    fn request_to_pay_rate_fiat_bill_rejects_non_positive_price() {
        let bill = amount::Amount {
            amount: 1_000,
            unit: CurrencyUnit::new("eur").expect("unit"),
        };
        let err = request_to_pay_rate(bill, Decimal::ZERO).unwrap_err();
        assert!(matches!(err, Error::BtcPriceTooSmall(_)));
    }
}
