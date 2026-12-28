// ----- standard library imports
// ----- extra library imports
use async_trait::async_trait;
use bcr_common::{
    cashu,
    core::{amount, maturity, BillId, NodeId},
    ecash,
    wire::{bill as wire_bill, quotes as wire_quotes},
};
use uuid::Uuid;
// ----- local imports
use crate::{
    error::{Error, Result},
    persistence::Repository,
    quotes::{BillInfo, LightQuote, Quote, Status, StatusDiscriminants},
    TStamp,
};

// ----- end imports

// ---------- required traits
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ListFilters {
    #[serde(with = "bcr_common::wire::bill_date::option")]
    pub bill_maturity_date_from: Option<time::Date>,
    #[serde(with = "bcr_common::wire::bill_date::option")]
    pub bill_maturity_date_to: Option<time::Date>,
    pub status: Option<StatusDiscriminants>,
    pub bill_id: Option<BillId>,
    pub bill_drawee_id: Option<NodeId>,
    pub bill_drawer_id: Option<NodeId>,
    pub bill_payer_id: Option<NodeId>,
    pub bill_holder_id: Option<NodeId>,
    pub bill_currency_unit: Option<ecash::CurrencyUnit>,
}

#[derive(Debug, Clone)]
pub enum SortOrder {
    BillMaturityDateAsc,
    BillMaturityDateDesc,
    SubmittedDesc,
    SubmittedAsc,
    AmountDesc,
    AmountAsc,
}

pub enum MintingStatus {
    Disabled,
    Enabled(u64),
}
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait WdcClient: Send + Sync {
    /// the keyset is denominated in `unit`, the currency of the bill being minted
    async fn get_keyset_with_expiration_date(
        &self,
        unit: ecash::CurrencyUnit,
        expiration_date: time::Date,
    ) -> Result<cashu::Id>;
    /// amount is the bill sum, the mint fee (amount - discounted) is minted by the treasury
    async fn add_new_mint_operation(
        &self,
        qid: Uuid,
        kid: cashu::Id,
        pk: cashu::PublicKey,
        amount: u64,
        discounted: u64,
        bill_id: BillId,
    ) -> Result<()>;
    async fn get_minting_status(&self, qid: Uuid) -> Result<MintingStatus>;
    async fn validate_and_decrypt_shared_bill(
        &self,
        shared_bill: &wire_quotes::SharedBill,
    ) -> Result<wire_quotes::BillInfo>;
    async fn validate_endorsed_bill_matches_shared_bill(
        &self,
        bill_id: BillId,
        shared_bill_data: String,
    ) -> Result<bool>;
    async fn get_shared_ebill_history(
        &self,
        bill_id: BillId,
        shared_bill_data: String,
    ) -> Result<Vec<wire_bill::BillHistoryBlock>>;
    async fn get_ebill(&self, bid: BillId) -> Result<wire_bill::BitcreditBill>;
    async fn notify_new_ebill_quote(
        &self,
        qid: Uuid,
        sum: amount::Amount,
        drawee: String,
        maturity_date: time::Date,
    ) -> Result<()>;
}

// ---------- Service
pub struct Service {
    pub wdc_client: Box<dyn WdcClient + Send + Sync>,
    pub quotes: Box<dyn Repository + Send + Sync>,
    pub mint_url: cashu::MintUrl,
    pub user_decision_retention: time::Duration,
}

impl Service {
    async fn _lookup(&self, qid: uuid::Uuid, now: TStamp) -> Result<Quote> {
        let mut quote = self
            .quotes
            .load(qid)
            .await?
            .ok_or(Error::ResourceNotFound(qid.to_string()))?;
        let changed = quote.check_expire(now);
        if changed {
            self.quotes
                .update_status_if_offered(quote.id, quote.status.clone())
                .await?;
        }
        Ok(quote)
    }

    async fn new_quote(
        &self,
        bill: BillInfo,
        minting_pub_key: cashu::PublicKey,
        submitted: TStamp,
    ) -> Result<Uuid> {
        let maturity = bill.maturity_date;
        let sum = bill.sum;
        let drawee = bill.drawee.name.clone();
        let quote = Quote::new(bill, minting_pub_key, submitted);
        let qid = quote.id;
        self.quotes.store(quote).await?;
        // best-effort: a failed notification must not fail the quote request
        if let Err(e) = self
            .wdc_client
            .notify_new_ebill_quote(qid, sum, drawee, maturity)
            .await
        {
            tracing::error!("new ebill quote {qid} notification failed: {e}");
        }
        Ok(qid)
    }

    pub async fn validate_and_decrypt_shared_bill(
        &self,
        shared_bill: &wire_quotes::SharedBill,
    ) -> Result<wire_quotes::BillInfo> {
        self.wdc_client
            .validate_and_decrypt_shared_bill(shared_bill)
            .await
    }

    pub async fn enquire(
        &self,
        bill: BillInfo,
        pub_key: cashu::PublicKey,
        submitted: TStamp,
    ) -> Result<uuid::Uuid> {
        validate_basic_ebill_rules(&bill, submitted)?;
        let holder_id = &bill.endorsees.last().unwrap_or(&bill.payee).node_id();
        let mut quotes = self.quotes.search_by_bill(&bill.id, holder_id).await?;

        // pick the more recent quote for this eBill/endorser
        quotes.sort_by_key(|q| q.submitted);
        if let Some(last) = quotes.last_mut() {
            let changed = last.check_expire(submitted);
            if changed {
                self.quotes
                    .update_status_if_offered(last.id, last.status.clone())
                    .await?;
            }
        }
        match quotes.last() {
            Some(Quote {
                id,
                status: Status::Canceled { tstamp },
                ..
            })
            | Some(Quote {
                id,
                status: Status::Denied { tstamp },
                ..
            })
            | Some(Quote {
                id,
                status: Status::OfferExpired { tstamp, .. },
                ..
            })
            | Some(Quote {
                id,
                status: Status::Rejected { tstamp, .. },
                ..
            }) => {
                if (submitted - *tstamp) > self.user_decision_retention {
                    self.new_quote(bill, pub_key, submitted).await
                } else {
                    Ok(*id)
                }
            }
            Some(Quote {
                id,
                status: Status::Pending { .. },
                ..
            })
            | Some(Quote {
                id,
                status: Status::Offered { .. },
                ..
            })
            | Some(Quote {
                id,
                status: Status::Accepted { .. },
                ..
            })
            | Some(Quote {
                id,
                status: Status::FailedEbillValidation { .. },
                ..
            }) => Ok(*id),
            Some(Quote {
                id,
                status: Status::MintingEnabled { .. },
                ..
            }) => Ok(*id),
            None => self.new_quote(bill, pub_key, submitted).await,
        }
    }

    pub async fn cancel(&self, id: uuid::Uuid, submitted: TStamp) -> Result<()> {
        let old = self.quotes.load(id).await?;
        if old.is_none() {
            return Err(Error::ResourceNotFound(id.to_string()));
        }
        let mut quote = old.unwrap();
        quote.cancel(submitted)?;
        self.quotes
            .update_status_if_pending(quote.id, quote.status)
            .await?;
        Ok(())
    }

    pub async fn deny(&self, id: uuid::Uuid, submitted: TStamp) -> Result<()> {
        let old = self.quotes.load(id).await?;
        if old.is_none() {
            return Err(Error::ResourceNotFound(id.to_string()));
        }
        let mut quote = old.unwrap();
        quote.deny(submitted)?;
        self.quotes
            .update_status_if_pending(quote.id, quote.status)
            .await?;
        Ok(())
    }

    pub async fn reject(&self, id: uuid::Uuid, tstamp: TStamp) -> Result<()> {
        let old = self.quotes.load(id).await?;
        if old.is_none() {
            return Err(Error::ResourceNotFound(id.to_string()));
        }
        let mut quote = old.unwrap();
        quote.reject(tstamp)?;
        self.quotes
            .update_status_if_offered(quote.id, quote.status)
            .await?;
        Ok(())
    }

    pub async fn accept(&self, id: uuid::Uuid, submitted: TStamp) -> Result<()> {
        let old = self.quotes.load(id).await?;
        if old.is_none() {
            return Err(Error::ResourceNotFound(id.to_string()));
        }
        let mut quote = old.unwrap();
        quote.accept(submitted)?;
        self.quotes
            .update_status_if_offered(quote.id, quote.status)
            .await?;
        Ok(())
    }

    pub async fn lookup(&self, qid: uuid::Uuid, now: TStamp) -> Result<Quote> {
        let quote = self._lookup(qid, now).await?;
        Ok(quote)
    }

    pub async fn list_light(
        &self,
        filters: ListFilters,
        sort: Option<SortOrder>,
        now: TStamp,
    ) -> Result<Vec<LightQuote>> {
        let mut lights = self.quotes.list_light(filters, sort).await?;

        for light in lights.iter_mut() {
            if matches!(light.status, StatusDiscriminants::Offered) {
                let mut quote = self
                    .quotes
                    .load(light.id)
                    .await?
                    .ok_or(Error::InternalServer(String::from(
                        "light quote ID not found in quote",
                    )))?;
                let changed = quote.check_expire(now);
                if changed {
                    self.quotes
                        .update_status_if_offered(light.id, quote.status.clone())
                        .await?;
                    light.status = StatusDiscriminants::from(quote.status.clone());
                }
            }
        }
        Ok(lights)
    }

    pub async fn offer(
        &self,
        qid: uuid::Uuid,
        discounted: u64,
        submitted: TStamp,
        ttl: Option<TStamp>,
    ) -> Result<(u64, TStamp)> {
        let mut quote = self._lookup(qid, submitted).await?;
        let Status::Pending { .. } = quote.status else {
            return Err(Error::InvalidQuoteStatus(
                qid,
                StatusDiscriminants::Pending,
                StatusDiscriminants::from(quote.status.clone()),
            ));
        };
        let credit_ends = credit_ends_at(quote.bill.maturity_date)?;
        if credit_ends <= submitted {
            return Err(Error::InvalidInput(String::from(
                "bill matured, cannot offer",
            )));
        }
        let expiration_date = calculate_expiration_from_maturity(quote.bill.maturity_date)?;
        let kid = self
            .wdc_client
            .get_keyset_with_expiration_date(quote.bill.sum.unit, expiration_date)
            .await?;
        let expiration = ttl
            .unwrap_or(calculate_default_expiration_date_for_quote(submitted))
            .min(credit_ends);
        quote.offer(kid, expiration, discounted)?;
        self.quotes
            .update_status_if_pending(quote.id, quote.status)
            .await?;
        Ok((discounted, expiration))
    }

    pub async fn set_failed_ebill_validation(&self, qid: uuid::Uuid) -> Result<()> {
        let mut quote = self
            .quotes
            .load(qid)
            .await?
            .ok_or(Error::ResourceNotFound(qid.to_string()))?;
        let Status::Accepted { .. } = quote.status else {
            return Err(Error::InvalidQuoteStatus(
                qid,
                StatusDiscriminants::Accepted,
                StatusDiscriminants::from(quote.status.clone()),
            ));
        };
        quote.set_failed_ebill_validation()?;
        self.quotes
            .update_status_if_accepted(quote.id, quote.status)
            .await?;
        Ok(())
    }

    pub async fn enable_minting_manual_override(&self, qid: uuid::Uuid) -> Result<()> {
        let mut quote = self
            .quotes
            .load(qid)
            .await?
            .ok_or(Error::ResourceNotFound(qid.to_string()))?;
        let Status::FailedEbillValidation {
            keyset_id,
            discounted,
            wallet_pubkey,
        } = quote.status
        else {
            return Err(Error::InvalidQuoteStatus(
                qid,
                StatusDiscriminants::FailedEbillValidation,
                StatusDiscriminants::from(quote.status.clone()),
            ));
        };
        let fees_amount = mint_fee(&quote.bill.sum, discounted)?;
        quote.override_failed_ebill_validation(fees_amount)?;
        self.trigger_enable_minting_operations(
            qid,
            keyset_id,
            wallet_pubkey,
            quote.bill.sum.amount,
            discounted,
            quote.bill.id.clone(),
        )
        .await?;
        self.quotes
            .update_status_if_failedebillvalidation(quote.id, quote.status)
            .await?;
        Ok(())
    }

    pub async fn enable_minting(&self, qid: uuid::Uuid) -> Result<()> {
        let mut quote = self
            .quotes
            .load(qid)
            .await?
            .ok_or(Error::ResourceNotFound(qid.to_string()))?;
        let Status::Accepted {
            keyset_id,
            discounted,
            wallet_pubkey,
        } = quote.status
        else {
            return Err(Error::InvalidQuoteStatus(
                qid,
                StatusDiscriminants::Accepted,
                StatusDiscriminants::from(quote.status.clone()),
            ));
        };
        let fees_amount = mint_fee(&quote.bill.sum, discounted)?;
        quote.start_minting(fees_amount)?;
        self.trigger_enable_minting_operations(
            qid,
            keyset_id,
            wallet_pubkey,
            quote.bill.sum.amount,
            discounted,
            quote.bill.id.clone(),
        )
        .await?;
        self.quotes
            .update_status_if_accepted(quote.id, quote.status)
            .await?;
        Ok(())
    }

    async fn trigger_enable_minting_operations(
        &self,
        qid: uuid::Uuid,
        keyset_id: cashu::Id,
        wallet_pubkey: cashu::PublicKey,
        amount: u64,
        discounted: u64,
        bill_id: BillId,
    ) -> Result<()> {
        self.wdc_client
            .add_new_mint_operation(qid, keyset_id, wallet_pubkey, amount, discounted, bill_id)
            .await?;
        Ok(())
    }

    pub async fn check_if_endorsed_bill_is_valid(
        &self,
        bill_id: BillId,
        quote: Quote,
    ) -> Result<bool> {
        let res = self
            .wdc_client
            .validate_endorsed_bill_matches_shared_bill(bill_id, quote.bill.shared_bill_data)
            .await?;
        Ok(res)
    }

    pub async fn get_shared_ebill_history(
        &self,
        qid: uuid::Uuid,
    ) -> Result<Vec<wire_bill::BillHistoryBlock>> {
        let quote = self
            .quotes
            .load(qid)
            .await?
            .ok_or(Error::ResourceNotFound(qid.to_string()))?;
        let history_blocks = self
            .wdc_client
            .get_shared_ebill_history(quote.bill.id, quote.bill.shared_bill_data)
            .await?;
        Ok(history_blocks)
    }
}

const MATURITY_OUT_OF_RANGE: &str = "maturity date out of range";

/// the mint fee is what the bill is worth beyond what the wallet is allowed to mint
/// `discounted` is implicitly denominated in the bill's currency
fn mint_fee(sum: &amount::Amount, discounted: u64) -> Result<u64> {
    sum.amount.checked_sub(discounted).ok_or_else(|| {
        Error::InvalidInput(format!(
            "discounted {discounted} exceeds bill amount {} {}",
            sum.amount, sum.unit
        ))
    })
}

fn credit_ends_at(maturity_date: time::Date) -> Result<TStamp> {
    TStamp::from_unix_timestamp(
        (maturity::credit_expires_at(maturity_date) + maturity::SECS_PER_DAY) as i64,
    )
    .map_err(|_| Error::InvalidInput(String::from(MATURITY_OUT_OF_RANGE)))
}

pub fn calculate_default_expiration_date_for_quote(now: crate::TStamp) -> super::TStamp {
    now + time::Duration::days(2)
}

pub fn calculate_expiration_from_maturity(maturity_date: time::Date) -> Result<time::Date> {
    maturity_date
        .checked_add(time::Duration::days(2))
        .ok_or(Error::InvalidInput(String::from(MATURITY_OUT_OF_RANGE)))
}

fn validate_basic_ebill_rules(bill: &BillInfo, now: TStamp) -> Result<()> {
    calculate_expiration_from_maturity(bill.maturity_date)?;
    if credit_ends_at(bill.maturity_date)? <= now {
        return Err(Error::InvalidInput(String::from("bill matured")));
    }
    if !bcr_wdc_utils::bill::verify_bill_sum(bill.sum) {
        let msg = format!(
            "bill sum {} {} outside the accepted limits",
            bill.sum.amount, bill.sum.unit
        );
        return Err(Error::InvalidInput(msg));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::MockRepository;
    use bcr_common::{core_tests, wire_tests};
    use mockall::predicate::*;
    use rand::Rng;
    use std::str::FromStr;

    pub const TEST_URL: &str = "http://localhost:8000";

    fn generate_random_bill() -> BillInfo {
        let mut rng = rand::thread_rng();
        let holder = wire_tests::random_identity_public_data().1;
        BillInfo {
            id: core_tests::random_bill_id(),
            drawee: wire_tests::random_identity_public_data().1,

            drawer: wire_tests::random_identity_public_data().1,

            payee: wire_bill::BillParticipant::Ident(holder.clone()),
            current_holder: wire_bill::BillParticipant::Ident(holder),
            endorsees: Default::default(),
            sum: amount::Amount {
                amount: rng.gen_range(1000..100000),
                unit: ecash::DEFAULT_CURRENCY_UNIT,
            },
            maturity_date: (time::OffsetDateTime::now_utc()
                + time::Duration::days(rng.gen_range(10..30)))
            .date(),
            file_urls: Vec::default(),
            shared_bill_data: String::default(),
        }
    }

    #[test]
    fn test_validate_basic_ebill_rules_maturity_date() {
        let today = time::macros::date!(2026 - 01 - 01);
        let last_second = today.with_hms(23, 59, 59).unwrap().assume_utc();
        let mut bill = generate_random_bill();

        bill.maturity_date = today;
        assert!(validate_basic_ebill_rules(&bill, last_second).is_ok());
        assert!(validate_basic_ebill_rules(&bill, last_second + time::Duration::SECOND).is_err());

        bill.maturity_date = today - time::Duration::days(1);
        assert!(validate_basic_ebill_rules(&bill, last_second).is_err());

        bill.maturity_date = time::Date::MAX;
        assert!(validate_basic_ebill_rules(&bill, last_second).is_err());
    }

    #[test]
    fn test_validate_basic_ebill_rules_amount_bounds_per_unit() {
        let now = time::OffsetDateTime::now_utc();
        let mut bill = generate_random_bill();
        let is_invalid = |bill: &BillInfo| {
            matches!(
                validate_basic_ebill_rules(bill, now),
                Err(Error::InvalidInput(_))
            )
        };

        bill.sum.unit = ecash::CurrencyUnit::usd();
        bill.sum.amount = bcr_wdc_utils::bill::MIN_EBILL_SUM_USD_CENTS;
        assert!(validate_basic_ebill_rules(&bill, now).is_ok());
        bill.sum.amount = bcr_wdc_utils::bill::MAX_BILL_SUM_USD_CENTS;
        assert!(validate_basic_ebill_rules(&bill, now).is_ok());
        bill.sum.amount = bcr_wdc_utils::bill::MIN_EBILL_SUM_USD_CENTS - 1;
        assert!(is_invalid(&bill));
        bill.sum.amount = bcr_wdc_utils::bill::MAX_BILL_SUM_USD_CENTS + 1;
        assert!(is_invalid(&bill));

        bill.sum.unit = ecash::CurrencyUnit::sat();
        bill.sum.amount = bcr_wdc_utils::bill::MIN_EBILL_SUM_SAT;
        assert!(validate_basic_ebill_rules(&bill, now).is_ok());
        bill.sum.amount = bcr_wdc_utils::bill::MIN_EBILL_SUM_SAT - 1;
        assert!(is_invalid(&bill));
        bill.sum.amount = 0;
        assert!(is_invalid(&bill));

        // a currency without limits is refused
        bill.sum = amount::Amount {
            amount: 1000,
            unit: ecash::CurrencyUnit::new("gbp").unwrap(),
        };
        assert!(is_invalid(&bill));
    }

    fn pending_quote_for(unit: ecash::CurrencyUnit, submitted: TStamp) -> Quote {
        let mut bill = generate_random_bill();
        bill.sum.unit = unit;
        bill.maturity_date = (submitted + time::Duration::days(20)).date();
        Quote::new(
            bill,
            bcr_common::core::generate_random_keypair()
                .public_key()
                .into(),
            submitted,
        )
    }

    #[tokio::test]
    async fn test_offer_requests_keyset_in_bill_unit() {
        let submitted = time::macros::datetime!(2026-01-01 12:00 UTC);
        let eur = ecash::CurrencyUnit::new("eur").unwrap();
        let quote = pending_quote_for(eur, submitted);
        let qid = quote.id;
        let expiration_date = calculate_expiration_from_maturity(quote.bill.maturity_date).unwrap();

        let mut repo = MockRepository::new();
        repo.expect_load()
            .times(1)
            .with(eq(qid))
            .returning(move |_| Ok(Some(quote.clone())));
        repo.expect_update_status_if_pending()
            .times(1)
            .returning(|_, _| Ok(()));
        let mut wdc_client = MockWdcClient::new();
        let kid = core_tests::generate_random_ecash_keyset().0.id;
        wdc_client
            .expect_get_keyset_with_expiration_date()
            .times(1)
            .with(eq(eur), eq(expiration_date))
            .returning(move |_, _| Ok(kid.into()));

        let service = Service {
            quotes: Box::new(repo),
            wdc_client: Box::new(wdc_client),
            mint_url: cashu::MintUrl::from_str(TEST_URL).unwrap(),
            user_decision_retention: time::Duration::days(1),
        };
        service.offer(qid, 900, submitted, None).await.unwrap();
    }

    #[tokio::test]
    async fn test_offer_without_keyset_in_bill_unit_keeps_quote_pending() {
        let submitted = time::macros::datetime!(2026-01-01 12:00 UTC);
        let eur = ecash::CurrencyUnit::new("eur").unwrap();
        let quote = pending_quote_for(eur, submitted);
        let qid = quote.id;

        let mut repo = MockRepository::new();
        repo.expect_load()
            .times(1)
            .with(eq(qid))
            .returning(move |_| Ok(Some(quote.clone())));
        repo.expect_update_status_if_pending().times(0);
        let mut wdc_client = MockWdcClient::new();
        wdc_client
            .expect_get_keyset_with_expiration_date()
            .times(1)
            .returning(|unit, _| Err(Error::UnsupportedUnit(unit)));

        let service = Service {
            quotes: Box::new(repo),
            wdc_client: Box::new(wdc_client),
            mint_url: cashu::MintUrl::from_str(TEST_URL).unwrap(),
            user_decision_retention: time::Duration::days(1),
        };
        let res = service.offer(qid, 900, submitted, None).await;
        assert!(matches!(res, Err(Error::UnsupportedUnit(u)) if u == eur));
    }

    #[tokio::test]
    async fn test_offer_ttl_clamped_to_bill_maturity() {
        let submitted = time::macros::datetime!(2026-01-01 12:00 UTC);
        let mut bill = generate_random_bill();
        bill.maturity_date = submitted.date();
        let credit_ends = credit_ends_at(bill.maturity_date).unwrap();
        let expiration_date = calculate_expiration_from_maturity(bill.maturity_date).unwrap();
        let quote = Quote::new(
            bill,
            bcr_common::core::generate_random_keypair()
                .public_key()
                .into(),
            submitted,
        );
        let qid = quote.id;

        let mut repo = MockRepository::new();
        repo.expect_load()
            .times(1)
            .with(eq(qid))
            .returning(move |_| Ok(Some(quote.clone())));
        repo.expect_update_status_if_pending()
            .times(1)
            .returning(|_, _| Ok(()));
        let mut wdc_client = MockWdcClient::new();
        let kid = core_tests::generate_random_ecash_keyset().0.id;
        wdc_client
            .expect_get_keyset_with_expiration_date()
            .times(1)
            .with(eq(ecash::DEFAULT_CURRENCY_UNIT), eq(expiration_date))
            .returning(move |_, _| Ok(kid.into()));

        let service = Service {
            quotes: Box::new(repo),
            wdc_client: Box::new(wdc_client),
            mint_url: cashu::MintUrl::from_str(TEST_URL).unwrap(),
            user_decision_retention: time::Duration::days(1),
        };
        let (_, ttl) = service.offer(qid, 1000, submitted, None).await.unwrap();
        assert_eq!(ttl, credit_ends);
        assert_eq!(ttl, time::macros::datetime!(2026-01-02 00:00 UTC));
        assert!(ttl < calculate_default_expiration_date_for_quote(submitted));
    }

    #[tokio::test]
    async fn test_offer_rejected_once_bill_matured() {
        let mut bill = generate_random_bill();
        bill.maturity_date = time::macros::date!(2026 - 01 - 01);
        let submitted = credit_ends_at(bill.maturity_date).unwrap();
        let quote = Quote::new(
            bill,
            bcr_common::core::generate_random_keypair()
                .public_key()
                .into(),
            submitted,
        );
        let qid = quote.id;

        let mut repo = MockRepository::new();
        repo.expect_load()
            .times(1)
            .with(eq(qid))
            .returning(move |_| Ok(Some(quote.clone())));

        let service = Service {
            quotes: Box::new(repo),
            wdc_client: Box::new(MockWdcClient::new()),
            mint_url: cashu::MintUrl::from_str(TEST_URL).unwrap(),
            user_decision_retention: time::Duration::days(1),
        };
        let err = service.offer(qid, 1000, submitted, None).await.unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)));
    }

    #[test]
    fn test_offer_expires_when_bill_matures() {
        let mut bill = generate_random_bill();
        bill.maturity_date = time::macros::date!(2026 - 01 - 01);
        let credit_ends = credit_ends_at(bill.maturity_date).unwrap();
        let mut quote = Quote::new(
            bill,
            bcr_common::core::generate_random_keypair()
                .public_key()
                .into(),
            credit_ends - time::Duration::HOUR,
        );
        let kid = core_tests::generate_random_ecash_keyset().0.id;
        quote.offer(kid.into(), credit_ends, 1000).unwrap();

        assert!(!quote.check_expire(credit_ends - time::Duration::NANOSECOND));
        assert!(quote.check_expire(credit_ends));
    }

    #[tokio::test]
    async fn test_new_quote_request_quote_not_present() {
        let mut quotes = MockRepository::new();
        quotes.expect_search_by_bill().returning(|_, _| Ok(vec![]));
        quotes.expect_store().returning(|_| Ok(()));
        let mut wdc_client = MockWdcClient::new();
        wdc_client
            .expect_notify_new_ebill_quote()
            .times(1)
            .returning(|_, _, _, _| Ok(()));

        let rnd_bill = generate_random_bill();
        let service = Service {
            quotes: Box::new(quotes),
            wdc_client: Box::new(wdc_client),
            mint_url: cashu::MintUrl::from_str(TEST_URL).unwrap(),
            user_decision_retention: time::Duration::days(1),
        };
        let test = service
            .enquire(
                rnd_bill,
                bcr_common::core::generate_random_keypair()
                    .public_key()
                    .into(),
                time::OffsetDateTime::now_utc(),
            )
            .await;
        assert!(test.is_ok());
    }

    #[tokio::test]
    async fn test_new_quote_request_quote_pending() {
        let id = Uuid::new_v4();
        let rnd_bill = generate_random_bill();
        let wallet_pubkey = bcr_common::cashu::PublicKey::from(
            bcr_common::core::generate_random_keypair().public_key(),
        );
        let mut repo = MockRepository::new();
        let cloned = rnd_bill.clone();
        repo.expect_search_by_bill()
            .with(
                eq(rnd_bill.id.clone()),
                eq(rnd_bill.payee.node_id().clone()),
            )
            .returning(move |_, _| {
                Ok(vec![Quote {
                    status: Status::Pending { wallet_pubkey },
                    id,
                    bill: cloned.clone(),
                    submitted: time::OffsetDateTime::now_utc(),
                }])
            });
        repo.expect_store().returning(|_| Ok(()));
        let wdc_client = MockWdcClient::new();

        let service = Service {
            quotes: Box::new(repo),
            wdc_client: Box::new(wdc_client),
            mint_url: cashu::MintUrl::from_str(TEST_URL).unwrap(),
            user_decision_retention: time::Duration::days(1),
        };
        let test_id = service
            .enquire(rnd_bill, wallet_pubkey, time::OffsetDateTime::now_utc())
            .await;
        assert!(test_id.is_ok());
        assert_eq!(id, test_id.unwrap());
    }

    #[tokio::test]
    async fn test_new_quote_request_quote_denied() {
        let id = Uuid::new_v4();
        let rnd_bill = generate_random_bill();
        let public_key = bcr_common::cashu::PublicKey::from(
            bcr_common::core::generate_random_keypair().public_key(),
        );
        let cloned = rnd_bill.clone();
        let now = TStamp::from_unix_timestamp(10000).unwrap();
        let mut repo = MockRepository::new();
        repo.expect_search_by_bill()
            .with(
                eq(rnd_bill.id.clone()),
                eq(rnd_bill.payee.node_id().clone()),
            )
            .returning(move |_, _| {
                Ok(vec![Quote {
                    status: Status::Denied { tstamp: now },
                    id,
                    bill: cloned.clone(),
                    submitted: now,
                }])
            });
        repo.expect_store().returning(|_| Ok(()));
        let wdc_client = MockWdcClient::new();

        let service = Service {
            quotes: Box::new(repo),
            wdc_client: Box::new(wdc_client),
            mint_url: cashu::MintUrl::from_str(TEST_URL).unwrap(),
            user_decision_retention: time::Duration::days(1),
        };
        let test_id = service.enquire(rnd_bill, public_key, now).await.unwrap();
        assert_eq!(id, test_id);
    }

    #[tokio::test]
    async fn test_new_quote_request_quote_offered() {
        let id = Uuid::new_v4();
        let rnd_bill = generate_random_bill();
        let keyset_id = core_tests::generate_random_ecash_keyset().0.id;
        let wallet_pubkey = bcr_common::cashu::PublicKey::from(
            bcr_common::core::generate_random_keypair().public_key(),
        );
        let now = TStamp::from_unix_timestamp(10000).unwrap();
        let cloned = rnd_bill.clone();
        let mut repo = MockRepository::new();
        repo.expect_search_by_bill()
            .with(
                eq(rnd_bill.id.clone()),
                eq(rnd_bill.payee.node_id().clone()),
            )
            .returning(move |_, _| {
                Ok(vec![Quote {
                    status: Status::Offered {
                        keyset_id: keyset_id.into(),
                        ttl: now + time::Duration::days(1),
                        discounted: rnd_bill.sum.amount,
                        wallet_pubkey,
                    },
                    id,
                    bill: cloned.clone(),
                    submitted: now,
                }])
            });
        repo.expect_store().returning(|_| Ok(()));
        let wdc_client = MockWdcClient::new();

        let service = Service {
            quotes: Box::new(repo),
            wdc_client: Box::new(wdc_client),
            mint_url: cashu::MintUrl::from_str(TEST_URL).unwrap(),
            user_decision_retention: time::Duration::days(1),
        };
        let test_id = service.enquire(rnd_bill, wallet_pubkey, now).await.unwrap();
        assert_eq!(id, test_id);
    }

    #[tokio::test]
    async fn test_new_quote_request_quote_offered_but_expired() {
        let id = Uuid::new_v4();
        let rnd_bill = generate_random_bill();
        let cloned = rnd_bill.clone();
        let keyset_id = core_tests::generate_random_ecash_keyset().0.id;
        let wallet_pubkey = bcr_common::cashu::PublicKey::from(
            bcr_common::core::generate_random_keypair().public_key(),
        );
        let mut repo = MockRepository::new();
        let now = TStamp::from_unix_timestamp(10000).unwrap();
        repo.expect_search_by_bill()
            .with(
                eq(rnd_bill.id.clone()),
                eq(rnd_bill.payee.node_id().clone()),
            )
            .returning(move |_, _| {
                Ok(vec![Quote {
                    status: Status::Offered {
                        keyset_id: keyset_id.into(),
                        ttl: now,
                        discounted: rnd_bill.sum.amount,
                        wallet_pubkey,
                    },
                    id,
                    bill: cloned.clone(),
                    submitted: now,
                }])
            });
        repo.expect_update_status_if_offered()
            .returning(|_, _| Ok(()));
        let wdc_client = MockWdcClient::new();

        let service = Service {
            quotes: Box::new(repo),
            wdc_client: Box::new(wdc_client),
            mint_url: cashu::MintUrl::from_str(TEST_URL).unwrap(),
            user_decision_retention: time::Duration::days(1),
        };
        let test_id = service
            .enquire(rnd_bill, wallet_pubkey, now + time::Duration::seconds(1))
            .await
            .unwrap();
        assert_eq!(id, test_id);
    }

    #[tokio::test]
    async fn test_new_quote_request_quote_offered_expired_retention_passed() {
        let id = Uuid::new_v4();
        let rnd_bill = generate_random_bill();
        let cloned = rnd_bill.clone();
        let keyset_id = core_tests::generate_random_ecash_keyset().0.id;
        let wallet_pubkey = bcr_common::cashu::PublicKey::from(
            bcr_common::core::generate_random_keypair().public_key(),
        );
        let mut repo = MockRepository::new();
        let now = TStamp::from_unix_timestamp(10000).unwrap();
        repo.expect_search_by_bill()
            .with(
                eq(rnd_bill.id.clone()),
                eq(rnd_bill.payee.node_id().clone()),
            )
            .returning(move |_, _| {
                Ok(vec![Quote {
                    status: Status::Offered {
                        keyset_id: keyset_id.into(),
                        ttl: now,
                        discounted: rnd_bill.sum.amount,
                        wallet_pubkey,
                    },
                    id,
                    bill: cloned.clone(),
                    submitted: now,
                }])
            });
        repo.expect_update_status_if_offered()
            .returning(|_, _| Ok(()));
        repo.expect_store().returning(|_| Ok(()));
        let mut wdc_client = MockWdcClient::new();
        wdc_client
            .expect_notify_new_ebill_quote()
            .times(1)
            .returning(|_, _, _, _| Ok(()));

        let service = Service {
            quotes: Box::new(repo),
            wdc_client: Box::new(wdc_client),
            mint_url: cashu::MintUrl::from_str(TEST_URL).unwrap(),
            user_decision_retention: time::Duration::days(1),
        };
        let submitted = now + service.user_decision_retention + time::Duration::seconds(1);
        let test_id = service.enquire(rnd_bill, wallet_pubkey, submitted).await;
        assert!(test_id.is_ok());
        assert_ne!(id, test_id.unwrap());
    }

    #[tokio::test]
    async fn test_enable_minting_manual_override_quote_not_found() {
        let qid = Uuid::new_v4();
        let mut repo = MockRepository::new();
        repo.expect_load()
            .with(eq(qid))
            .times(1)
            .returning(|_| Ok(None));
        let wdc_client = MockWdcClient::new();

        let service = Service {
            quotes: Box::new(repo),
            wdc_client: Box::new(wdc_client),
            mint_url: cashu::MintUrl::from_str(TEST_URL).unwrap(),
            user_decision_retention: time::Duration::days(1),
        };
        let res = service.enable_minting_manual_override(qid).await;
        assert!(matches!(
            res,
            Err(Error::ResourceNotFound(id)) if id == qid.to_string()
        ));
    }

    #[tokio::test]
    async fn test_enable_minting_manual_override_invalid_status() {
        let qid = Uuid::new_v4();
        let rnd_bill = generate_random_bill();
        let wallet_pubkey = bcr_common::cashu::PublicKey::from(
            bcr_common::core::generate_random_keypair().public_key(),
        );
        let mut repo = MockRepository::new();
        repo.expect_load()
            .with(eq(qid))
            .times(1)
            .returning(move |_| {
                Ok(Some(Quote {
                    id: qid,
                    status: Status::Pending { wallet_pubkey },
                    bill: rnd_bill.clone(),
                    submitted: time::OffsetDateTime::now_utc(),
                }))
            });

        let wdc_client = MockWdcClient::new();

        let service = Service {
            quotes: Box::new(repo),
            wdc_client: Box::new(wdc_client),
            mint_url: cashu::MintUrl::from_str(TEST_URL).unwrap(),
            user_decision_retention: time::Duration::days(1),
        };
        let res = service.enable_minting_manual_override(qid).await;
        assert!(matches!(
            res,
            Err(Error::InvalidQuoteStatus(
                id,
                StatusDiscriminants::FailedEbillValidation,
                StatusDiscriminants::Pending,
            )) if id == qid
        ));
    }

    #[tokio::test]
    async fn test_enable_minting_manual_override_success() {
        let qid = Uuid::new_v4();
        let mut quote = Quote::new(
            generate_random_bill(),
            bcr_common::core::generate_random_keypair()
                .public_key()
                .into(),
            time::OffsetDateTime::now_utc(),
        );
        quote.id = qid;
        let (_keyset_info, signing_keyset) = core_tests::generate_random_ecash_keyset();
        let keyset_id = signing_keyset.id;
        let wallet_pubkey = bcr_common::cashu::PublicKey::from(
            bcr_common::core::generate_random_keypair().public_key(),
        );
        let fee = 10;
        let discounted = quote.bill.sum.amount - 10;
        let bill_id = quote.bill.id.clone();
        let bill_sum = quote.bill.sum.amount;
        quote.status = Status::FailedEbillValidation {
            keyset_id: keyset_id.into(),
            discounted,
            wallet_pubkey,
        };

        let mut repo = MockRepository::new();
        repo.expect_load()
            .with(eq(qid))
            .times(1)
            .returning(move |_| {
                Ok(Some(Quote {
                    id: qid,
                    status: Status::FailedEbillValidation {
                        keyset_id: keyset_id.into(),
                        discounted,
                        wallet_pubkey,
                    },
                    bill: quote.bill.clone(),
                    submitted: time::OffsetDateTime::now_utc(),
                }))
            });
        repo.expect_update_status_if_failedebillvalidation()
            .withf(move |id, status| {
                *id == qid
                    && matches!(
                        status,
                        Status::MintingEnabled {
                            keyset_id: actual_keyset_id,
                            discounted: actual_discounted,
                            wallet_pubkey: actual_wallet_pubkey,
                            fee: actual_fee
                        } if *actual_keyset_id == keyset_id.into()
                            && *actual_discounted == discounted
                            && *actual_wallet_pubkey == wallet_pubkey
                            && *actual_fee == fee
                    )
            })
            .times(1)
            .returning(|_, _| Ok(()));

        let mut wdc_client = MockWdcClient::new();
        wdc_client
            .expect_add_new_mint_operation()
            .withf(
                move |actual_qid,
                      actual_keyset_id,
                      actual_wallet_pubkey,
                      amount,
                      actual_discounted,
                      actual_bill_id| {
                    *actual_qid == qid
                        && *actual_keyset_id == keyset_id.into()
                        && *actual_wallet_pubkey == wallet_pubkey
                        && *amount == bill_sum
                        && *actual_discounted == discounted
                        && *actual_bill_id == bill_id
                },
            )
            .times(1)
            .returning(|_, _, _, _, _, _| Ok(()));

        let service = Service {
            quotes: Box::new(repo),
            wdc_client: Box::new(wdc_client),
            mint_url: cashu::MintUrl::from_str(TEST_URL).unwrap(),
            user_decision_retention: time::Duration::days(1),
        };
        let res = service.enable_minting_manual_override(qid).await;
        assert!(res.is_ok());
    }
}
