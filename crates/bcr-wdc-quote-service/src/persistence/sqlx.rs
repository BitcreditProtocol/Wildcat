// ----- standard library imports
use std::str::FromStr;
// ----- extra library imports
use anyhow::anyhow;
use async_trait::async_trait;
use bcr_common::{
    core::{amount, BillId, NodeId},
    ecash,
};
use sqlx::{types::Json, PgPool, QueryBuilder};
use strum::IntoDiscriminant;
use uuid::Uuid;
// ----- local imports
use crate::{
    error::{Error, Result},
    persistence::{self, DbBillIdentParticipant, DbBillParticipant},
    quotes, service, TStamp,
};

// ----- end imports

// ///////////////////////////////////////////////////////////////////////// Versioned blob for quotes
time::serde::format_description!(pub db_date, Date, "[year]-[month]-[day]");

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "version", content = "data")]
// WARNING: keep `status` field in all blob versions, otherwise grep for jsonb_set in this file
enum QuoteBlob {
    V1(QuoteBlobV1),
    V2(QuoteBlobV2),
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct QuoteBlobV1 {
    bill: DbBillInfoV1,
    status: quotes::Status,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct QuoteBlobV2 {
    bill: DbBillInfoV2,
    status: quotes::Status,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DbBillInfoV1 {
    pub id: String,
    pub drawee: DbBillIdentParticipant,
    pub drawer: DbBillIdentParticipant,
    pub payee: DbBillParticipant,
    pub endorsees: Vec<DbBillParticipant>,
    pub current_holder: DbBillParticipant,
    pub sum: u64,
    #[serde(with = "db_date")]
    pub maturity_date: time::Date,
    pub file_urls: Vec<url::Url>,
    pub shared_bill_data: String,
}

impl TryFrom<DbBillInfoV1> for quotes::BillInfo {
    type Error = Error;

    fn try_from(bill: DbBillInfoV1) -> Result<Self> {
        let DbBillInfoV1 {
            id,
            drawee,
            drawer,
            payee,
            endorsees,
            current_holder,
            sum,
            maturity_date,
            file_urls,
            shared_bill_data,
        } = bill;
        let myself = Self {
            id: BillId::from_str(&id).map_err(|e| Error::QuotesRepository(anyhow!(e)))?,
            drawee: drawee.try_into()?,
            drawer: drawer.try_into()?,
            payee: payee.try_into()?,
            endorsees: endorsees
                .into_iter()
                .map(|p| p.try_into())
                .collect::<persistence::Result<Vec<_>>>()?,
            current_holder: current_holder.try_into()?,
            sum: amount::Amount {
                amount: sum,
                unit: ecash::DEFAULT_CURRENCY_UNIT,
            },
            maturity_date,
            file_urls,
            shared_bill_data,
        };
        Ok(myself)
    }
}

/// [`DbBillInfo`] with the sum stored as an [`amount::Amount`]
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct DbBillInfoV2 {
    id: String,
    drawee: DbBillIdentParticipant,
    drawer: DbBillIdentParticipant,
    payee: DbBillParticipant,
    endorsees: Vec<DbBillParticipant>,
    current_holder: DbBillParticipant,
    sum: amount::Amount,
    #[serde(with = "persistence::db_date")]
    maturity_date: time::Date,
    file_urls: Vec<url::Url>,
    shared_bill_data: String,
}

impl From<quotes::BillInfo> for DbBillInfoV2 {
    fn from(bill: quotes::BillInfo) -> Self {
        let quotes::BillInfo {
            id,
            drawee,
            drawer,
            payee,
            endorsees,
            current_holder,
            sum,
            maturity_date,
            file_urls,
            shared_bill_data,
        } = bill;
        Self {
            id: id.to_string(),
            drawee: DbBillIdentParticipant::from(drawee),
            drawer: DbBillIdentParticipant::from(drawer),
            payee: DbBillParticipant::from(payee),
            endorsees: endorsees.into_iter().map(DbBillParticipant::from).collect(),
            current_holder: DbBillParticipant::from(current_holder),
            sum,
            maturity_date,
            file_urls,
            shared_bill_data,
        }
    }
}

impl TryFrom<DbBillInfoV2> for quotes::BillInfo {
    type Error = Error;

    fn try_from(bill: DbBillInfoV2) -> Result<Self> {
        let DbBillInfoV2 {
            id,
            drawee,
            drawer,
            payee,
            endorsees,
            current_holder,
            sum,
            maturity_date,
            file_urls,
            shared_bill_data,
        } = bill;
        let myself = Self {
            id: BillId::from_str(&id).map_err(|e| Error::QuotesRepository(anyhow!(e)))?,
            drawee: drawee.try_into()?,
            drawer: drawer.try_into()?,
            payee: payee.try_into()?,
            endorsees: endorsees
                .into_iter()
                .map(|p| p.try_into())
                .collect::<persistence::Result<Vec<_>>>()?,
            current_holder: current_holder.try_into()?,
            sum,
            maturity_date,
            file_urls,
            shared_bill_data,
        };
        Ok(myself)
    }
}

// ///////////////////////////////////////////////////////////////////////// QuoteRow

#[derive(sqlx::FromRow)]
struct QuoteRow {
    pub qid: Uuid,
    pub status: String,
    pub submitted: TStamp,
    pub maturity_date: time::Date,
    pub bill_id: String,
    pub bill_sum: i64,
    pub bill_unit: String,
    pub bill_drawee_id: String,
    pub bill_drawer_id: String,
    pub bill_payer_id: String,
    pub bill_holder_id: String,
    pub blob: Json<QuoteBlob>,
}

fn quote_to_row(quote: quotes::Quote) -> QuoteRow {
    let quotes::Quote {
        status,
        id,
        bill,
        submitted,
    } = quote;
    let bill = DbBillInfoV2::from(bill);
    let maturity_date = bill.maturity_date;
    let bill_id = bill.id.clone();
    let bill_sum =
        i64::try_from(bill.sum.amount).expect("bill sums are capped well below i64::MAX");
    let bill_unit = bill.sum.unit.to_string();
    let bill_drawee_id = bill.drawee.node_id.clone();
    let bill_drawer_id = bill.drawer.node_id.clone();
    let bill_payer_id = bill.payee.node_id().to_owned();
    let bill_holder_id = bill.current_holder.node_id().to_owned();
    let status_d = status.discriminant().to_string();
    let blob = Json(QuoteBlob::V2(QuoteBlobV2 { bill, status }));
    QuoteRow {
        qid: id,
        status: status_d,
        submitted,
        maturity_date,
        bill_id,
        bill_sum,
        bill_unit,
        bill_drawee_id,
        bill_drawer_id,
        bill_payer_id,
        bill_holder_id,
        blob,
    }
}

fn quote_from_row(row: QuoteRow) -> Result<quotes::Quote> {
    let (bill, status) = match row.blob.0 {
        QuoteBlob::V1(QuoteBlobV1 { bill, status }) => (quotes::BillInfo::try_from(bill)?, status),
        QuoteBlob::V2(QuoteBlobV2 { bill, status }) => (quotes::BillInfo::try_from(bill)?, status),
    };
    if row.bill_unit != bill.sum.unit.to_string() {
        tracing::error!(
            "unit mismatch for {}: blob says {}, column says {}",
            row.qid,
            bill.sum.unit,
            row.bill_unit,
        );
    }
    let expected_d = status.discriminant().to_string();
    if expected_d != row.status {
        tracing::error!(
            "status mismatch for {}: expected {expected_d}, found {}",
            row.qid,
            row.status,
        );
    }
    Ok(quotes::Quote {
        id: row.qid,
        bill: bill,
        status,
        submitted: row.submitted,
    })
}

// ///////////////////////////////////////////////////////////////////////// DBQuotes

fn add_filter_statement<'q, DB, F>(
    query: &mut QueryBuilder<'q, DB>,
    first: bool,
    filter: Option<F>,
    statement: &str,
) -> bool
where
    DB: sqlx::Database,
    F: sqlx::Encode<'q, DB> + sqlx::Type<DB> + 'q,
{
    if let Some(filter) = filter {
        if first {
            query.push(" WHERE ");
        } else {
            query.push(" AND ");
        }
        query.push(statement).push_bind(filter);
        false
    } else {
        first
    }
}

#[derive(Debug, Clone)]
pub struct DBQuotes {
    pool: PgPool,
}

impl DBQuotes {
    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    async fn update_status_if(
        &self,
        id: Uuid,
        expected: quotes::StatusDiscriminants,
        new_status: quotes::Status,
    ) -> Result<()> {
        let new_disc = new_status.discriminant().to_string();
        let new_status_val =
            serde_json::to_value(&new_status).map_err(|e| Error::QuotesRepository(anyhow!(e)))?;
        let rows = sqlx::query!(
            r#"
            UPDATE quote_quotes
            SET status = $2,
                blob = jsonb_set(blob, '{data,status}', $3, true)
            WHERE qid = $1 AND status = $4
            "#,
            id,
            new_disc,
            new_status_val,
            expected.to_string(),
        )
        .execute(&self.pool)
        .await
        .map_err(|e| Error::QuotesRepository(anyhow!(e)))?
        .rows_affected();
        if rows == 0 {
            return Err(Error::QuotesRepository(anyhow!(
                "quote {id} not found or not {expected}"
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl persistence::Repository for DBQuotes {
    async fn load(&self, id: uuid::Uuid) -> Result<Option<quotes::Quote>> {
        let row = sqlx::query_as!(
            QuoteRow,
            r#"
            SELECT qid, status, submitted, maturity_date, bill_id, bill_sum, bill_unit,
                   bill_drawee_id, bill_drawer_id, bill_payer_id, bill_holder_id, blob as "blob: Json<QuoteBlob>"
            FROM quote_quotes
            WHERE qid = $1
            "#,
            id,
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| Error::QuotesRepository(anyhow!(e)))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let quote = quote_from_row(row)?;
        Ok(Some(quote))
    }

    async fn update_status_if_pending(
        &self,
        id: uuid::Uuid,
        new_status: quotes::Status,
    ) -> Result<()> {
        self.update_status_if(id, quotes::StatusDiscriminants::Pending, new_status)
            .await
    }

    async fn update_status_if_offered(
        &self,
        id: uuid::Uuid,
        new_status: quotes::Status,
    ) -> Result<()> {
        self.update_status_if(id, quotes::StatusDiscriminants::Offered, new_status)
            .await
    }

    async fn update_status_if_accepted(
        &self,
        id: uuid::Uuid,
        new_status: quotes::Status,
    ) -> Result<()> {
        self.update_status_if(id, quotes::StatusDiscriminants::Accepted, new_status)
            .await
    }

    async fn update_status_if_failedebillvalidation(
        &self,
        id: uuid::Uuid,
        new_status: quotes::Status,
    ) -> Result<()> {
        self.update_status_if(
            id,
            quotes::StatusDiscriminants::FailedEbillValidation,
            new_status,
        )
        .await
    }

    async fn list_light(
        &self,
        filters: service::ListFilters,
        sort: Option<service::SortOrder>,
    ) -> Result<Vec<quotes::LightQuote>> {
        let mut qb: QueryBuilder<'_, sqlx::Postgres> = QueryBuilder::new(
            "SELECT qid, status, bill_sum, bill_unit, maturity_date FROM quote_quotes",
        );
        let service::ListFilters {
            bill_maturity_date_from,
            bill_maturity_date_to,
            status,
            bill_id,
            bill_drawer_id,
            bill_drawee_id,
            bill_payer_id,
            bill_holder_id,
            bill_currency_unit,
        } = filters;

        let first =
            add_filter_statement(&mut qb, true, bill_maturity_date_from, "maturity_date >= ");
        let first =
            add_filter_statement(&mut qb, first, bill_maturity_date_to, "maturity_date <= ");
        let status = status.map(|s| s.to_string());
        let first = add_filter_statement(&mut qb, first, status, "status = ");
        let bid = bill_id.as_ref().map(|id| id.to_string());
        let first = add_filter_statement(&mut qb, first, bid, "bill_id = ");
        let drawer_id = bill_drawer_id.as_ref().map(|id| id.to_string());
        let first = add_filter_statement(&mut qb, first, drawer_id, "bill_drawer_id = ");
        let drawee_id = bill_drawee_id.as_ref().map(|id| id.to_string());
        let first = add_filter_statement(&mut qb, first, drawee_id, "bill_drawee_id = ");
        let payer_id = bill_payer_id.as_ref().map(|id| id.to_string());
        let first = add_filter_statement(&mut qb, first, payer_id, "bill_payer_id = ");
        let holder_id = bill_holder_id.as_ref().map(|id| id.to_string());
        let first = add_filter_statement(&mut qb, first, holder_id, "bill_holder_id = ");
        let currency_unit = bill_currency_unit.as_ref().map(|cu| cu.to_string());
        add_filter_statement(&mut qb, first, currency_unit, "bill_unit = ");
        if let Some(sort) = sort {
            match sort {
                service::SortOrder::BillMaturityDateAsc => {
                    qb.push(" ORDER BY maturity_date ASC");
                }
                service::SortOrder::BillMaturityDateDesc => {
                    qb.push(" ORDER BY maturity_date DESC");
                }
                service::SortOrder::SubmittedAsc => {
                    qb.push(" ORDER BY submitted ASC");
                }
                service::SortOrder::SubmittedDesc => {
                    qb.push(" ORDER BY submitted DESC");
                }
                service::SortOrder::AmountAsc => {
                    qb.push(" ORDER BY bill_sum ASC");
                }
                service::SortOrder::AmountDesc => {
                    qb.push(" ORDER BY bill_sum DESC");
                }
            }
        }
        let rows = qb
            .build_query_as::<LightQuoteRow>()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| Error::QuotesRepository(anyhow!(e)))?;
        rows.into_iter()
            .map(|r| {
                Ok(quotes::LightQuote {
                    id: r.qid,
                    status: quotes::StatusDiscriminants::from_str(&r.status)
                        .map_err(|e| Error::QuotesRepository(anyhow!(e)))?,
                    sum: amount::Amount {
                        amount: u64::try_from(r.bill_sum).expect("bill_sum always positive"),
                        unit: ecash::CurrencyUnit::from_str(&r.bill_unit)
                            .map_err(|e| Error::QuotesRepository(anyhow!(e)))?,
                    },
                    maturity_date: r.maturity_date,
                })
            })
            .collect()
    }

    async fn search_by_bill(&self, bill: &BillId, endorser: &NodeId) -> Result<Vec<quotes::Quote>> {
        let bill_id = bill.to_string();
        let endorser_id = endorser.to_string();
        let results = sqlx::query_as!(
            QuoteRow,
            r#"
            SELECT qid, status, submitted, maturity_date, bill_id, bill_sum, bill_unit,
                   bill_drawee_id, bill_drawer_id, bill_payer_id, bill_holder_id, blob as "blob: Json<QuoteBlob>"
            FROM quote_quotes
            WHERE bill_id = $1 AND bill_holder_id = $2
            ORDER BY submitted DESC
            "#,
            bill_id,
            endorser_id
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| Error::QuotesRepository(anyhow!(e)))?;
        results.into_iter().map(quote_from_row).collect()
    }

    async fn store(&self, quote: quotes::Quote) -> Result<()> {
        let row = quote_to_row(quote);
        let blob = row.blob.0;
        let json_blob =
            serde_json::to_value(&blob).map_err(|e| Error::QuotesRepository(anyhow!(e)))?;
        let result = sqlx::query!(
            r#"
            INSERT INTO quote_quotes (qid, status, submitted, maturity_date, bill_id, bill_sum,
                                bill_unit, bill_drawee_id, bill_drawer_id, bill_payer_id,
                                bill_holder_id, blob)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
            ON CONFLICT (qid) DO NOTHING
            "#,
            row.qid,
            row.status,
            row.submitted,
            row.maturity_date,
            row.bill_id,
            row.bill_sum,
            row.bill_unit,
            row.bill_drawee_id,
            row.bill_drawer_id,
            row.bill_payer_id,
            row.bill_holder_id,
            json_blob,
        )
        .execute(&self.pool)
        .await
        .map_err(|e| Error::QuotesRepository(anyhow!(e)))?;
        if result.rows_affected() == 0 {
            return Err(Error::QuotesRepository(anyhow!(
                "quote already exists: {}",
                row.qid
            )));
        }
        Ok(())
    }
}

#[derive(sqlx::FromRow)]
struct LightQuoteRow {
    qid: Uuid,
    status: String,
    bill_sum: i64,
    bill_unit: String,
    maturity_date: time::Date,
}
