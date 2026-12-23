// ----- standard library imports
// ----- extra library imports
use bcr_common::{
    cashu,
    client::admin::core::BRError,
    core::{amount, BillId},
    ecash,
    rust_decimal::{Decimal, RoundingStrategy},
    wire::mint as wire_mint,
};
use uuid::Uuid;
// ----- local imports
use crate::{
    ebill::{ClowderClient, MintOperation, Repository, WildcatClient},
    error::{Error, Result},
    TStamp,
};

// ----- end imports

/// The rate e-bill records for a bill's request to pay, always priced in sats, and the bill
/// sum it is paid with in sats. `btc_price` is quoted the way markets do, as the price of one
/// bitcoin in the bill's currency (e.g. 45400 for a usd bill), and becomes the sats one unit
/// of that currency is worth; a bill already in bitcoin needs no market price, so `btc_price`
/// is ignored for sat and btc bills.
fn request_to_pay_rate(
    bill: amount::Amount,
    btc_price: Decimal,
) -> Result<(amount::ExchangeRate, bitcoin::Amount)> {
    let invalid = |e: amount::Error| {
        let msg = format!(
            "cannot convert bill sum {} {} to sat: {e}",
            bill.amount, bill.unit
        );
        Error::InvalidInput(BRError::Generic(msg))
    };
    if bill.unit == ecash::CurrencyUnit::btc() {
        let rate = amount::ExchangeRate::btc_sat();
        let amount = bill
            .to_rate(rate)
            .map_err(invalid)?
            .convert(RoundingStrategy::MidpointNearestEven)
            .map_err(invalid)?;
        let amount = bitcoin::Amount::from_sat(amount.amount);
        return Ok((rate, amount));
    }
    if bill.unit == ecash::CurrencyUnit::sat() {
        let rate = amount::ExchangeRate::identity(ecash::CurrencyUnit::sat());
        let amount = bitcoin::Amount::from_sat(bill.amount);
        return Ok((rate, amount));
    }
    let sat_rate = amount::ExchangeRate::btc_sat()
        .rate
        .checked_div(btc_price)
        .ok_or_else(|| {
            let msg = format!(
                "btc price {btc_price} is too small to convert bill sum {} {} to sat",
                bill.amount, bill.unit
            );
            Error::InvalidInput(BRError::Generic(msg))
        })?;
    // one unit of the bill's currency is worth `sat_rate` sats
    let rate = amount::ExchangeRate {
        rate: sat_rate,
        base: bill.unit,
        quote: ecash::CurrencyUnit::sat(),
    };
    let sat_amount = bill
        .to_rate(rate)
        .map_err(invalid)?
        .convert(RoundingStrategy::MidpointNearestEven)
        .map_err(invalid)?;
    assert_eq!(sat_amount.unit, ecash::CurrencyUnit::sat());
    Ok((rate, bitcoin::Amount::from_sat(sat_amount.amount)))
}

fn is_same_op(a: &MintOperation, b: &MintOperation) -> bool {
    a.uid == b.uid
        && a.kid == b.kid
        && a.pub_key == b.pub_key
        && a.target == b.target
        && a.bill_id == b.bill_id
}

pub struct Service {
    pub repo: Box<dyn Repository>,
    pub clowdercl: Box<dyn ClowderClient>,
    pub multiplier: u64,
}

impl Service {
    #[allow(clippy::too_many_arguments)]
    pub async fn new_minting_operation(
        &self,
        wdc_cl: &dyn WildcatClient,
        uid: Uuid,
        kid: cashu::Id,
        pub_key: cashu::PublicKey,
        amount: u64,
        discounted: u64,
        bill_id: BillId,
        _now: TStamp,
    ) -> Result<()> {
        let _kinfo = wdc_cl.info(kid).await?;
        // clowder registers the bill in the currency it is denominated in
        let bill_sum = wdc_cl.get_bill_amount(bill_id.clone()).await?;
        let fee = amount.checked_sub(discounted).ok_or_else(|| {
            Error::InvalidInput(BRError::Generic(format!(
                "discounted {discounted} exceeds bill amount {amount}"
            )))
        })?;
        let new = MintOperation {
            uid,
            kid,
            pub_key,
            target: amount,
            minted: 0,
            bill_id,
            fee,
        };
        if let Some(existing) = self.repo.mint_lookup_by_bill(new.bill_id.clone()).await? {
            if !is_same_op(&existing, &new) {
                let msg = format!(
                    "bill {} already bound to mint operation {}",
                    new.bill_id, existing.uid
                );
                return Err(Error::Conflict(msg));
            }
        } else if let Err(e) = self.repo.mint_store(new.clone()).await {
            match e {
                Error::Conflict(_) => {
                    match self.repo.mint_lookup_by_bill(new.bill_id.clone()).await? {
                        Some(existing) if is_same_op(&existing, &new) => {}
                        _ => return Err(e),
                    }
                }
                _ => return Err(e),
            }
        }
        self.clowdercl
            .register_ebill(new.bill_id.clone(), amount, bill_sum.unit)
            .await
    }

    pub async fn mintop_status(&self, uid: Uuid) -> Result<MintOperation> {
        let operation = self.repo.mint_load(uid).await?;
        Ok(operation)
    }

    pub async fn list_mintops_for_kid(&self, kid: cashu::Id) -> Result<Vec<MintOperation>> {
        self.repo.mint_list(kid).await
    }

    pub async fn mint(
        &self,
        wdc_cl: &dyn WildcatClient,
        request: wire_mint::EbillMintRequest,
    ) -> Result<wire_mint::EbillMintResponse> {
        // basic checks
        let blinds: Vec<_> = request
            .outputs
            .iter()
            .cloned()
            .map(ecash::BlindedMessage::try_from)
            .collect::<std::result::Result<_, _>>()
            .map_err(|e| Error::InvalidInput(BRError::Generic(e.to_string())))?;
        bcr_wdc_utils::signatures::basic_blinds_checks(&blinds)
            .map_err(|e| Error::InvalidInput(BRError::Generic(e.to_string())))?;
        let output_amount = request.outputs.iter().fold(0u64, |acc, blind| {
            acc.checked_add(blind.amount.to_u64())
                .expect("basic_blinds_checks should prevent overflow")
        });
        let operation = self.repo.mint_load(request.quote).await?;
        let signature_is_ok = request.verify_signature(&operation.pub_key);
        if !signature_is_ok {
            return Err(Error::InvalidInput(BRError::Generic(String::from(
                "invalid signature",
            ))));
        }
        let same_kid = request
            .outputs
            .iter()
            .all(|blind| blind.keyset_id == operation.kid);
        if !same_kid {
            return Err(Error::InvalidInput(BRError::Generic(String::from(
                "invalid keyset id",
            ))));
        }
        // every output must have a key in the keyset, or signing fails after the allowance is
        // already reserved
        let kinfo = wdc_cl.info(operation.kid).await?;
        let unsupported = request
            .outputs
            .iter()
            .find(|blind| !kinfo.amounts.contains(&blind.amount.to_u64()));
        if let Some(blind) = unsupported {
            let msg = format!("unsupported amount {}", blind.amount);
            return Err(Error::InvalidInput(BRError::Generic(msg)));
        }
        let target = operation
            .target
            .checked_mul(self.multiplier)
            .unwrap_or(operation.target);
        if operation.minted + output_amount > target {
            return Err(Error::InvalidInput(BRError::Generic(String::from(
                "exceeding amount",
            ))));
        }
        let uid = operation.uid;
        let old = operation.minted;
        let new = operation.minted + output_amount;
        self.repo.mint_update_field(uid, old, new).await?;
        let signatures = match wdc_cl.sign(&request.outputs).await {
            Ok(signatures) => signatures,
            Err(e) => {
                self.repo.mint_update_field(uid, new, old).await?;
                return Err(e);
            }
        };
        let signatures = match self
            .clowdercl
            .minting_ebill(
                operation.kid,
                request.quote,
                output_amount,
                operation.bill_id.clone(),
                signatures.clone(),
            )
            .await
        {
            Ok(signatures) => signatures,
            Err(e) => {
                self.repo.mint_update_field(uid, new, old).await?;
                return Err(e);
            }
        };
        let store_signatures = request
            .outputs
            .iter()
            .map(|b| b.blinded_secret)
            .zip(signatures.iter().cloned())
            .collect();
        match wdc_cl.store(store_signatures).await {
            Ok(_) => {}
            Err(e) => {
                self.repo.mint_update_field(uid, new, old).await?;
                return Err(e);
            }
        }
        Ok(wire_mint::EbillMintResponse { signatures })
    }

    /// `btc_price` is the price of one bitcoin in the bill's currency, see
    /// [`request_to_pay_rate`]
    pub async fn request_to_pay_ebill(
        &self,
        wdc_cl: &dyn WildcatClient,
        bid: BillId,
        btc_price: Decimal,
        deadline: TStamp,
    ) -> Result<()> {
        let bill_sum = wdc_cl.get_bill_amount(bid.clone()).await?;
        let (rate, sats) = request_to_pay_rate(bill_sum, btc_price)?;
        let (block_id, previous_block_hash) = wdc_cl.prepare_request_to_pay(bid.clone()).await?;
        let payment_address = self
            .clowdercl
            .request_onchain_ebill_address(bid.clone(), block_id, previous_block_hash)
            .await?;
        let _bill_private_key = wdc_cl
            .request_to_pay(bid.clone(), deadline, rate, payment_address.clone())
            .await?;
        self.clowdercl
            .request_to_pay_ebill(bid, payment_address, block_id, previous_block_hash, sats)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ebill::{MockClowderClient, MockRepository, MockWildcatClient};
    use bcr_common::{cashu, client::clowder::ClowderClientError, core_tests};
    use bcr_wdc_utils::signatures::test_utils as signatures_test;
    use mockall::predicate::eq;

    #[test]
    fn request_to_pay_rate_usd_bill_priced_in_sats() {
        // $10,000.00 at 50,000 usd per btc is 0.2 btc; one usd is 2000 sats
        let bill = amount::Amount {
            amount: 1_000_000,
            unit: ecash::CurrencyUnit::usd(),
        };
        let (rate, sats) = request_to_pay_rate(bill, Decimal::new(50_000, 0)).unwrap();
        let expected = amount::ExchangeRate {
            rate: Decimal::new(2_000, 0),
            base: ecash::CurrencyUnit::usd(),
            quote: ecash::CurrencyUnit::sat(),
        };
        assert_eq!(rate, expected);
        assert_eq!(sats, bitcoin::Amount::from_sat(20_000_000));
    }

    #[test]
    fn request_to_pay_rate_usd_bill_rounds_to_sat() {
        // $1.23 at 45,400 usd per btc is 2709.251... sats
        let bill = amount::Amount {
            amount: 123,
            unit: ecash::CurrencyUnit::usd(),
        };
        let (_, sats) = request_to_pay_rate(bill, Decimal::new(45_400, 0)).unwrap();
        assert_eq!(sats, bitcoin::Amount::from_sat(2_709));
    }

    #[test]
    fn request_to_pay_rate_sat_bill_ignores_btc_price() {
        let bill = amount::Amount {
            amount: 1_234,
            unit: ecash::CurrencyUnit::sat(),
        };
        let (rate, sats) = request_to_pay_rate(bill, Decimal::new(45_400, 0)).unwrap();
        assert_eq!(
            rate,
            amount::ExchangeRate::identity(ecash::CurrencyUnit::sat())
        );
        assert_eq!(sats, bitcoin::Amount::from_sat(1_234));
    }

    #[test]
    fn request_to_pay_rate_btc_bill_ignores_btc_price() {
        let bill = amount::Amount {
            amount: 150_000_000,
            unit: ecash::CurrencyUnit::btc(),
        };
        let (rate, sats) = request_to_pay_rate(bill, Decimal::ZERO).unwrap();
        assert_eq!(rate, amount::ExchangeRate::btc_sat());
        assert_eq!(sats, bitcoin::Amount::from_sat(150_000_000));
    }

    #[test]
    fn request_to_pay_rate_fiat_bill_rejects_non_positive_price() {
        let bill = amount::Amount {
            amount: 1_000,
            unit: ecash::CurrencyUnit::new("eur").expect("unit"),
        };
        let err = request_to_pay_rate(bill, Decimal::ZERO).unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)));
    }

    fn sat_bill_sum() -> amount::Amount {
        amount::Amount {
            amount: 32,
            unit: ecash::CurrencyUnit::sat(),
        }
    }

    #[tokio::test]
    async fn new_minting_operation_missing_keyset() {
        let repo = MockRepository::new();
        let clowder_cl = MockClowderClient::new();
        let mut core_cl = MockWildcatClient::new();
        let kid = bcr_common::core_tests::generate_random_ecash_keyset().0.id;
        let uid = Uuid::new_v4();
        let pub_key = bcr_common::core::generate_random_keypair()
            .public_key()
            .into();
        let amount: u64 = 32;
        let bill_id = core_tests::random_bill_id();
        core_cl
            .expect_info()
            .times(1)
            .with(eq(cashu::Id::from(kid)))
            .returning(|_| Err(Error::InvalidInput(BRError::Generic(String::new()))));
        let service = Service {
            clowdercl: Box::new(clowder_cl),
            repo: Box::new(repo),
            multiplier: 1,
        };
        let now = time::OffsetDateTime::now_utc();
        let err = service
            .new_minting_operation(
                &core_cl,
                uid,
                kid.into(),
                pub_key,
                amount,
                amount,
                bill_id,
                now,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)));
    }

    #[tokio::test]
    async fn new_minting_operation_ok() {
        let mut repo = MockRepository::new();
        let mut clowder_cl = MockClowderClient::new();
        let mut core_cl = MockWildcatClient::new();
        let (kinfo, _keyset) = bcr_common::core_tests::generate_random_ecash_keyset();
        let kid = kinfo.id;
        let uid = Uuid::new_v4();
        let pub_key = bcr_common::core::generate_random_keypair()
            .public_key()
            .into();
        let amount: u64 = 64;
        let bill_id = core_tests::random_bill_id();
        core_cl
            .expect_info()
            .times(1)
            .with(eq(cashu::Id::from(kid)))
            .returning(move |_| Ok(kinfo.clone()));
        core_cl
            .expect_get_bill_amount()
            .returning(|_| Ok(sat_bill_sum()));
        repo.expect_mint_lookup_by_bill()
            .times(1)
            .with(eq(bill_id.clone()))
            .returning(|_| Ok(None));
        clowder_cl
            .expect_register_ebill()
            .times(1)
            .with(
                eq(bill_id.clone()),
                eq(amount),
                eq(ecash::CurrencyUnit::sat()),
            )
            .returning(|_, _, _| Ok(()));
        let mintop = MintOperation {
            uid,
            kid: kid.into(),
            pub_key,
            target: amount,
            minted: 0,
            bill_id: bill_id.clone(),
            fee: 0,
        };
        repo.expect_mint_store()
            .times(1)
            .with(eq(mintop))
            .returning(|_| Ok(()));
        let service = Service {
            clowdercl: Box::new(clowder_cl),
            repo: Box::new(repo),
            multiplier: 1,
        };
        let now = time::OffsetDateTime::now_utc();
        service
            .new_minting_operation(
                &core_cl,
                uid,
                kid.into(),
                pub_key,
                amount,
                amount,
                bill_id,
                now,
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn new_minting_operation_refire_same_uid_is_idempotent() {
        let mut repo = MockRepository::new();
        let mut clowder_cl = MockClowderClient::new();
        let mut core_cl = MockWildcatClient::new();
        let (kinfo, _keyset) = bcr_common::core_tests::generate_random_ecash_keyset();
        let kid = kinfo.id;
        let uid = Uuid::new_v4();
        let pub_key = bcr_common::core::generate_random_keypair()
            .public_key()
            .into();
        let amount: u64 = 64;
        let bill_id = core_tests::random_bill_id();
        core_cl
            .expect_info()
            .times(1)
            .with(eq(cashu::Id::from(kid)))
            .returning(move |_| Ok(kinfo.clone()));
        core_cl
            .expect_get_bill_amount()
            .returning(|_| Ok(sat_bill_sum()));
        let existing = MintOperation {
            uid,
            kid: kid.into(),
            pub_key,
            target: amount,
            minted: 0,
            bill_id: bill_id.clone(),
            fee: 0,
        };
        repo.expect_mint_lookup_by_bill()
            .times(1)
            .with(eq(bill_id.clone()))
            .returning(move |_| Ok(Some(existing.clone())));
        clowder_cl
            .expect_register_ebill()
            .times(1)
            .with(
                eq(bill_id.clone()),
                eq(amount),
                eq(ecash::CurrencyUnit::sat()),
            )
            .returning(|_, _, _| Ok(()));
        let service = Service {
            clowdercl: Box::new(clowder_cl),
            repo: Box::new(repo),
            multiplier: 1,
        };
        let now = time::OffsetDateTime::now_utc();
        service
            .new_minting_operation(
                &core_cl,
                uid,
                kid.into(),
                pub_key,
                amount,
                amount,
                bill_id,
                now,
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn new_minting_operation_other_op_same_bill_rejected() {
        let mut repo = MockRepository::new();
        let clowder_cl = MockClowderClient::new();
        let mut core_cl = MockWildcatClient::new();
        let (kinfo, _keyset) = bcr_common::core_tests::generate_random_ecash_keyset();
        let kid = kinfo.id;
        let pub_key = bcr_common::core::generate_random_keypair()
            .public_key()
            .into();
        let amount: u64 = 64;
        let bill_id = core_tests::random_bill_id();
        core_cl
            .expect_info()
            .times(1)
            .with(eq(cashu::Id::from(kid)))
            .returning(move |_| Ok(kinfo.clone()));
        core_cl
            .expect_get_bill_amount()
            .returning(|_| Ok(sat_bill_sum()));
        let existing = MintOperation {
            uid: Uuid::new_v4(),
            kid: kid.into(),
            pub_key,
            target: amount,
            minted: 0,
            bill_id: bill_id.clone(),
            fee: 0,
        };
        repo.expect_mint_lookup_by_bill()
            .times(1)
            .with(eq(bill_id.clone()))
            .returning(move |_| Ok(Some(existing.clone())));
        let service = Service {
            clowdercl: Box::new(clowder_cl),
            repo: Box::new(repo),
            multiplier: 1,
        };
        let now = time::OffsetDateTime::now_utc();
        let err = service
            .new_minting_operation(
                &core_cl,
                Uuid::new_v4(),
                kid.into(),
                pub_key,
                amount,
                amount,
                bill_id,
                now,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Conflict(_)));
    }

    #[tokio::test]
    async fn new_minting_operation_refire_same_uid_different_params_rejected() {
        let mut repo = MockRepository::new();
        let clowder_cl = MockClowderClient::new();
        let mut core_cl = MockWildcatClient::new();
        let (kinfo, _keyset) = bcr_common::core_tests::generate_random_ecash_keyset();
        let kid = kinfo.id;
        let uid = Uuid::new_v4();
        let pub_key = bcr_common::core::generate_random_keypair()
            .public_key()
            .into();
        let amount: u64 = 64;
        let bill_id = core_tests::random_bill_id();
        core_cl
            .expect_info()
            .times(1)
            .with(eq(cashu::Id::from(kid)))
            .returning(move |_| Ok(kinfo.clone()));
        core_cl
            .expect_get_bill_amount()
            .returning(|_| Ok(sat_bill_sum()));
        let existing = MintOperation {
            uid,
            kid: kid.into(),
            pub_key,
            target: 128,
            minted: 0,
            bill_id: bill_id.clone(),
            fee: 0,
        };
        repo.expect_mint_lookup_by_bill()
            .times(1)
            .with(eq(bill_id.clone()))
            .returning(move |_| Ok(Some(existing.clone())));
        let service = Service {
            clowdercl: Box::new(clowder_cl),
            repo: Box::new(repo),
            multiplier: 1,
        };
        let now = time::OffsetDateTime::now_utc();
        let err = service
            .new_minting_operation(
                &core_cl,
                uid,
                kid.into(),
                pub_key,
                amount,
                amount,
                bill_id,
                now,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Conflict(_)));
    }

    #[tokio::test]
    async fn new_minting_operation_register_failure_heals_on_refire() {
        let mut repo = MockRepository::new();
        let mut clowder_cl = MockClowderClient::new();
        let mut core_cl = MockWildcatClient::new();
        let (kinfo, _keyset) = bcr_common::core_tests::generate_random_ecash_keyset();
        let kid = kinfo.id;
        let uid = Uuid::new_v4();
        let pub_key = bcr_common::core::generate_random_keypair()
            .public_key()
            .into();
        let amount: u64 = 64;
        let bill_id = core_tests::random_bill_id();
        core_cl
            .expect_info()
            .times(2)
            .with(eq(cashu::Id::from(kid)))
            .returning(move |_| Ok(kinfo.clone()));
        core_cl
            .expect_get_bill_amount()
            .returning(|_| Ok(sat_bill_sum()));
        repo.expect_mint_lookup_by_bill()
            .times(1)
            .with(eq(bill_id.clone()))
            .returning(|_| Ok(None));
        let stored = MintOperation {
            uid,
            kid: kid.into(),
            pub_key,
            target: amount,
            minted: 0,
            bill_id: bill_id.clone(),
            fee: 0,
        };
        repo.expect_mint_store()
            .times(1)
            .with(eq(stored.clone()))
            .returning(|_| Ok(()));
        clowder_cl
            .expect_register_ebill()
            .times(1)
            .with(
                eq(bill_id.clone()),
                eq(amount),
                eq(ecash::CurrencyUnit::sat()),
            )
            .returning(|_, _, _| Err(clowder_transport_error()));
        repo.expect_mint_lookup_by_bill()
            .times(1)
            .with(eq(bill_id.clone()))
            .returning(move |_| Ok(Some(stored.clone())));
        clowder_cl
            .expect_register_ebill()
            .times(1)
            .with(
                eq(bill_id.clone()),
                eq(amount),
                eq(ecash::CurrencyUnit::sat()),
            )
            .returning(|_, _, _| Ok(()));
        let service = Service {
            clowdercl: Box::new(clowder_cl),
            repo: Box::new(repo),
            multiplier: 1,
        };
        let now = time::OffsetDateTime::now_utc();
        let err = service
            .new_minting_operation(
                &core_cl,
                uid,
                kid.into(),
                pub_key,
                amount,
                amount,
                bill_id.clone(),
                now,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Error::ClowderClient(_)));
        service
            .new_minting_operation(
                &core_cl,
                uid,
                kid.into(),
                pub_key,
                amount,
                amount,
                bill_id,
                now,
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn new_minting_operation_store_race_is_idempotent() {
        let mut repo = MockRepository::new();
        let mut clowder_cl = MockClowderClient::new();
        let mut core_cl = MockWildcatClient::new();
        let (kinfo, _keyset) = bcr_common::core_tests::generate_random_ecash_keyset();
        let kid = kinfo.id;
        let uid = Uuid::new_v4();
        let pub_key = bcr_common::core::generate_random_keypair()
            .public_key()
            .into();
        let amount: u64 = 64;
        let bill_id = core_tests::random_bill_id();
        core_cl
            .expect_info()
            .times(1)
            .with(eq(cashu::Id::from(kid)))
            .returning(move |_| Ok(kinfo.clone()));
        core_cl
            .expect_get_bill_amount()
            .returning(|_| Ok(sat_bill_sum()));
        repo.expect_mint_lookup_by_bill()
            .times(1)
            .with(eq(bill_id.clone()))
            .returning(|_| Ok(None));
        clowder_cl
            .expect_register_ebill()
            .times(1)
            .with(
                eq(bill_id.clone()),
                eq(amount),
                eq(ecash::CurrencyUnit::sat()),
            )
            .returning(|_, _, _| Ok(()));
        repo.expect_mint_store()
            .times(1)
            .returning(|op| Err(Error::Conflict(op.uid.to_string())));
        let stored = MintOperation {
            uid,
            kid: kid.into(),
            pub_key,
            target: amount,
            minted: 0,
            bill_id: bill_id.clone(),
            fee: 0,
        };
        repo.expect_mint_lookup_by_bill()
            .times(1)
            .with(eq(bill_id.clone()))
            .returning(move |_| Ok(Some(stored.clone())));
        let service = Service {
            clowdercl: Box::new(clowder_cl),
            repo: Box::new(repo),
            multiplier: 1,
        };
        let now = time::OffsetDateTime::now_utc();
        service
            .new_minting_operation(
                &core_cl,
                uid,
                kid.into(),
                pub_key,
                amount,
                amount,
                bill_id,
                now,
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn new_minting_operation_store_race_other_op_rejected() {
        let mut repo = MockRepository::new();
        let clowder_cl = MockClowderClient::new();
        let mut core_cl = MockWildcatClient::new();
        let (kinfo, _keyset) = bcr_common::core_tests::generate_random_ecash_keyset();
        let kid = kinfo.id;
        let uid = Uuid::new_v4();
        let pub_key = bcr_common::core::generate_random_keypair()
            .public_key()
            .into();
        let amount: u64 = 64;
        let bill_id = core_tests::random_bill_id();
        core_cl
            .expect_info()
            .times(1)
            .with(eq(cashu::Id::from(kid)))
            .returning(move |_| Ok(kinfo.clone()));
        core_cl
            .expect_get_bill_amount()
            .returning(|_| Ok(sat_bill_sum()));
        repo.expect_mint_lookup_by_bill()
            .times(1)
            .with(eq(bill_id.clone()))
            .returning(|_| Ok(None));
        repo.expect_mint_store()
            .times(1)
            .returning(|op| Err(Error::Conflict(op.uid.to_string())));
        let stored = MintOperation {
            uid: Uuid::new_v4(),
            kid: kid.into(),
            pub_key,
            target: amount,
            minted: 0,
            bill_id: bill_id.clone(),
            fee: 0,
        };
        repo.expect_mint_lookup_by_bill()
            .times(1)
            .with(eq(bill_id.clone()))
            .returning(move |_| Ok(Some(stored.clone())));
        let service = Service {
            clowdercl: Box::new(clowder_cl),
            repo: Box::new(repo),
            multiplier: 1,
        };
        let now = time::OffsetDateTime::now_utc();
        let err = service
            .new_minting_operation(
                &core_cl,
                uid,
                kid.into(),
                pub_key,
                amount,
                amount,
                bill_id,
                now,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Conflict(_)));
    }

    #[tokio::test]
    async fn mint_ok() {
        let mut mintop_repo = MockRepository::new();
        let mut clowder_cl = MockClowderClient::new();
        let mut core_cl = MockWildcatClient::new();
        let (kinfo, keyset) = bcr_common::core_tests::generate_random_ecash_keyset();
        let kid = kinfo.id;
        let uid = Uuid::new_v4();
        let kp = bcr_common::core::generate_random_keypair();
        let pub_key = cashu::PublicKey::from(kp.public_key());
        let amounts = [cashu::Amount::from(128), cashu::Amount::from(64)];
        let total = amounts
            .iter()
            .fold(0u64, |acc, amount| acc + amount.to_u64());
        let bill_id = core_tests::random_bill_id();
        mintop_repo
            .expect_mint_update_field()
            .times(1)
            .with(eq(uid), eq(0u64), eq(total))
            .returning(|_, _, _| Ok(()));
        let info = kinfo.clone();
        core_cl
            .expect_info()
            .times(1)
            .with(eq(cashu::Id::from(kid)))
            .returning(move |_| Ok(info.clone()));
        core_cl.expect_sign().times(1).returning(move |msgs| {
            let amounts: Vec<cashu::Amount> = msgs.iter().map(|msg| msg.amount).collect();
            let signs = core_tests::generate_ecash_signatures(&keyset, &amounts);
            Ok(signs)
        });
        let mintop = MintOperation {
            uid,
            kid: kid.into(),
            pub_key,
            target: total,
            minted: 0,
            bill_id: bill_id.clone(),
            fee: total,
        };
        mintop_repo
            .expect_mint_load()
            .times(1)
            .with(eq(uid))
            .returning(move |_| Ok(mintop.clone()));
        clowder_cl
            .expect_minting_ebill()
            .times(1)
            .returning(|_, _, _, _, signatures| Ok(signatures));
        core_cl.expect_store().times(1).returning(|_| Ok(()));
        let service = Service {
            clowdercl: Box::new(clowder_cl),
            repo: Box::new(mintop_repo),
            multiplier: 1,
        };
        let outputs = signatures_test::generate_blinds(kid.into(), &amounts);
        let blinds: Vec<_> = outputs.iter().map(|(blind, _, _)| blind.clone()).collect();
        let c_blinds: Vec<_> = blinds
            .into_iter()
            .map(cashu::BlindedMessage::from)
            .collect();
        let request = wire_mint::EbillMintRequest::new(uid, c_blinds, &kp);
        let response = service.mint(&core_cl, request).await.unwrap();
        assert_eq!(response.signatures.len(), amounts.len());
    }

    #[tokio::test]
    async fn mint_missing_mintop() {
        let mut mintop_repo = MockRepository::new();
        let clowder_cl = MockClowderClient::new();
        let core_cl = MockWildcatClient::new();
        let kid = bcr_common::core_tests::generate_random_ecash_keyset().0.id;
        let uid = Uuid::new_v4();
        let kp = bcr_common::core::generate_random_keypair();
        let amounts = [cashu::Amount::from(128)];
        mintop_repo
            .expect_mint_load()
            .times(1)
            .with(eq(uid))
            .returning(move |_| Err(Error::InvalidInput(BRError::Generic(String::new()))));
        let service = Service {
            clowdercl: Box::new(clowder_cl),
            repo: Box::new(mintop_repo),
            multiplier: 1,
        };
        let outputs = signatures_test::generate_blinds(kid.into(), &amounts);
        let blinds: Vec<_> = outputs.iter().map(|(blind, _, _)| blind.clone()).collect();
        let c_blinds: Vec<_> = blinds
            .into_iter()
            .map(cashu::BlindedMessage::from)
            .collect();
        let request = wire_mint::EbillMintRequest::new(uid, c_blinds, &kp);
        let err = service.mint(&core_cl, request).await.unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)));
    }

    #[tokio::test]
    async fn mint_unsupported_amount_does_not_reserve() {
        let mintop_repo = MockRepository::new();
        let clowder_cl = MockClowderClient::new();
        let core_cl = MockWildcatClient::new();
        let (kinfo, _keyset) = bcr_common::core_tests::generate_random_ecash_keyset();
        let kid = kinfo.id;
        let uid = Uuid::new_v4();
        let kp = bcr_common::core::generate_random_keypair();
        let amounts = [cashu::Amount::from(3)];
        let service = Service {
            clowdercl: Box::new(clowder_cl),
            repo: Box::new(mintop_repo),
            multiplier: 1,
        };
        let outputs = signatures_test::generate_blinds(kid.into(), &amounts);
        let blinds: Vec<_> = outputs.iter().map(|(blind, _, _)| blind.clone()).collect();
        let c_blinds: Vec<_> = blinds
            .into_iter()
            .map(cashu::BlindedMessage::from)
            .collect();
        let request = wire_mint::EbillMintRequest::new(uid, c_blinds, &kp);
        let err = service.mint(&core_cl, request).await.unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)));
    }

    #[tokio::test]
    async fn mint_sign_failure_releases_reservation() {
        let mut mintop_repo = MockRepository::new();
        let clowder_cl = MockClowderClient::new();
        let mut core_cl = MockWildcatClient::new();
        let (kinfo, _keyset) = bcr_common::core_tests::generate_random_ecash_keyset();
        let kid = kinfo.id;
        let uid = Uuid::new_v4();
        let kp = bcr_common::core::generate_random_keypair();
        let amounts = [cashu::Amount::from(1), cashu::Amount::from(2)];
        let total: u64 = 3;
        let mintop = MintOperation {
            uid,
            kid: kid.into(),
            pub_key: cashu::PublicKey::from(kp.public_key()),
            target: total,
            minted: 0,
            bill_id: core_tests::random_bill_id(),
            fee: total,
        };
        mintop_repo
            .expect_mint_load()
            .times(1)
            .with(eq(uid))
            .returning(move |_| Ok(mintop.clone()));
        mintop_repo
            .expect_mint_update_field()
            .times(1)
            .with(eq(uid), eq(0u64), eq(total))
            .returning(|_, _, _| Ok(()));
        mintop_repo
            .expect_mint_update_field()
            .times(1)
            .with(eq(uid), eq(total), eq(0u64))
            .returning(|_, _, _| Ok(()));
        core_cl
            .expect_info()
            .times(1)
            .with(eq(cashu::Id::from(kid)))
            .returning(move |_| Ok(kinfo.clone()));
        core_cl
            .expect_sign()
            .times(1)
            .returning(|_| Err(Error::Internal(String::from("sign failed"))));
        let service = Service {
            clowdercl: Box::new(clowder_cl),
            repo: Box::new(mintop_repo),
            multiplier: 1,
        };
        let outputs = signatures_test::generate_blinds(kid.into(), &amounts);
        let blinds: Vec<_> = outputs.iter().map(|(blind, _, _)| blind.clone()).collect();
        let c_blinds: Vec<_> = blinds
            .into_iter()
            .map(cashu::BlindedMessage::from)
            .collect();
        let request = wire_mint::EbillMintRequest::new(uid, c_blinds, &kp);
        let err = service.mint(&core_cl, request).await.unwrap_err();
        assert!(matches!(err, Error::Internal(_)));
    }

    fn clowder_transport_error() -> Error {
        Error::ClowderClient(
            bcr_common::client::clowder::ClowderClientError::Serialization(String::from("timeout")),
        )
    }

    fn mint_clowder_failure_service(
        clowder_cl: MockClowderClient,
    ) -> (Service, MockWildcatClient, wire_mint::EbillMintRequest) {
        let mut mintop_repo = MockRepository::new();
        let mut core_cl = MockWildcatClient::new();
        let (kinfo, keyset) = bcr_common::core_tests::generate_random_ecash_keyset();
        let kid = kinfo.id;
        let uid = Uuid::new_v4();
        let kp = bcr_common::core::generate_random_keypair();
        let pub_key = cashu::PublicKey::from(kp.public_key());
        let amounts = [cashu::Amount::from(128)];
        let total = amounts
            .iter()
            .fold(0u64, |acc, amount| acc + amount.to_u64());
        let bill_id = core_tests::random_bill_id();
        mintop_repo
            .expect_mint_update_field()
            .times(1)
            .with(eq(uid), eq(0u64), eq(total))
            .returning(|_, _, _| Ok(()));
        mintop_repo
            .expect_mint_update_field()
            .times(1)
            .with(eq(uid), eq(total), eq(0u64))
            .returning(|_, _, _| Ok(()));
        let info = kinfo.clone();
        core_cl
            .expect_info()
            .times(1)
            .with(eq(cashu::Id::from(kid)))
            .returning(move |_| Ok(info.clone()));
        core_cl.expect_sign().times(1).returning(move |msgs| {
            let amounts: Vec<cashu::Amount> = msgs.iter().map(|msg| msg.amount).collect();
            let signs = core_tests::generate_ecash_signatures(&keyset, &amounts);
            Ok(signs)
        });
        let mintop = MintOperation {
            uid,
            kid: kid.into(),
            pub_key,
            target: total,
            minted: 0,
            bill_id,
            fee: total,
        };
        mintop_repo
            .expect_mint_load()
            .times(1)
            .with(eq(uid))
            .returning(move |_| Ok(mintop.clone()));
        let service = Service {
            clowdercl: Box::new(clowder_cl),
            repo: Box::new(mintop_repo),
            multiplier: 1,
        };
        let outputs = signatures_test::generate_blinds(kid.into(), &amounts);
        let blinds: Vec<_> = outputs.iter().map(|(blind, _, _)| blind.clone()).collect();
        let c_blinds: Vec<_> = blinds
            .into_iter()
            .map(cashu::BlindedMessage::from)
            .collect();
        let request = wire_mint::EbillMintRequest::new(uid, c_blinds, &kp);
        (service, core_cl, request)
    }

    #[tokio::test]
    async fn mint_clowder_error_releases_reservation() {
        let mut clowder_cl = MockClowderClient::new();
        clowder_cl
            .expect_minting_ebill()
            .times(1)
            .returning(|_, _, _, _, _| Err(clowder_transport_error()));
        let (service, core_cl, request) = mint_clowder_failure_service(clowder_cl);
        let err = service.mint(&core_cl, request).await.unwrap_err();
        assert!(matches!(err, Error::ClowderClient(_)));
    }

    #[tokio::test]
    async fn mint_clowder_rejection_releases_reservation() {
        let mut clowder_cl = MockClowderClient::new();
        clowder_cl
            .expect_minting_ebill()
            .times(1)
            .returning(|_, _, _, _, _| {
                Err(Error::ClowderClient(ClowderClientError::Rejected(
                    bcr_common::wire::clowder::ClowderRejection::Expired,
                )))
            });
        let (service, core_cl, request) = mint_clowder_failure_service(clowder_cl);
        let err = service.mint(&core_cl, request).await.unwrap_err();
        assert!(matches!(
            err,
            Error::ClowderClient(ClowderClientError::Rejected(_))
        ));
    }

    #[tokio::test]
    async fn request_to_pay_quotes_sat_per_natural_unit_of_the_bill() {
        let bid = core_tests::random_bill_id();
        let usd = ecash::CurrencyUnit::new("usd").unwrap();
        let mut wildcatcl = MockWildcatClient::new();
        let mut clowdercl = MockClowderClient::new();
        wildcatcl.expect_get_bill_amount().returning(move |_| {
            Ok(amount::Amount {
                amount: 100,
                unit: usd,
            })
        });
        wildcatcl
            .expect_prepare_request_to_pay()
            .returning(|_| Ok((1, bitcoin::hashes::Hash::all_zeros())));
        let address = bitcoin::Address::p2tr_tweaked(
            bitcoin::key::TweakedPublicKey::dangerous_assume_tweaked(
                bcr_common::core::generate_random_keypair()
                    .x_only_public_key()
                    .0,
            ),
            bitcoin::Network::Testnet,
        );
        clowdercl
            .expect_request_onchain_ebill_address()
            .returning(move |_, _, _| Ok(address.clone()));
        wildcatcl
            .expect_request_to_pay()
            .times(1)
            .withf(move |_, _, rate, _| {
                rate.base == usd && rate.quote == ecash::CurrencyUnit::default()
            })
            .returning(|_, _, _, _| Ok(bcr_common::core::generate_random_keypair().secret_key()));
        // $1.00 at 1005.1 usd per btc is 99492.587... sats
        clowdercl
            .expect_request_to_pay_ebill()
            .times(1)
            .withf(|_, _, _, _, amount| *amount == bitcoin::Amount::from_sat(99_493))
            .returning(|_, _, _, _, _| Ok(()));
        let service = Service {
            clowdercl: Box::new(clowdercl),
            repo: Box::new(MockRepository::new()),
            multiplier: 1,
        };
        service
            .request_to_pay_ebill(
                &wildcatcl,
                bid,
                bcr_common::rust_decimal::Decimal::new(10051, 1),
                time::OffsetDateTime::now_utc(),
            )
            .await
            .unwrap();
    }
}
