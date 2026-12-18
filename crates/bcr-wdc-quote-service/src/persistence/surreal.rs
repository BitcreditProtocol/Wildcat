// ----- standard library imports
// ----- extra library imports
use anyhow::anyhow;
use async_trait::async_trait;
use bcr_common::{
    core::{amount, BillId, NodeId},
    ecash,
};
use bcr_wdc_utils::surreal;
use surrealdb::Result as SurrealResult;
use surrealdb::{engine::any::Any, Surreal};
use uuid::Uuid;
// ----- local imports
use crate::{
    error::{Error, Result},
    persistence::{self, DbBillInfo, Repository},
    quotes,
    service::{ListFilters, SortOrder},
    TStamp,
};

// ----- end imports

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct QuoteDBEntry {
    qid: surrealdb::Uuid, // can't be `id`, reserved word in surreal
    bill: DbBillInfo,
    #[serde(with = "time::serde::rfc3339")]
    submitted: TStamp,
    status: quotes::Status,
}

fn quote_from_dbentry(dbq: QuoteDBEntry) -> Result<quotes::Quote> {
    let QuoteDBEntry {
        qid,
        bill,
        submitted,
        status,
    } = dbq;
    Ok(quotes::Quote {
        id: qid,
        bill: quotes::BillInfo::try_from(bill)?,
        submitted,
        status,
    })
}

impl From<quotes::Quote> for QuoteDBEntry {
    fn from(quote: quotes::Quote) -> Self {
        Self {
            qid: quote.id,
            bill: DbBillInfo::from(quote.bill),
            submitted: quote.submitted,
            status: quote.status,
        }
    }
}

#[derive(Debug, Clone, serde::Deserialize)]
struct LightQuoteDBEntry {
    qid: uuid::Uuid,
    status: quotes::StatusDiscriminants,
    sum: u64,
    /// records written before multi-currency support carry no unit: they are sat
    #[serde(default)]
    unit: Option<ecash::CurrencyUnit>,
    #[serde(with = "persistence::db_date")]
    maturity_date: time::Date,
    #[allow(dead_code)]
    #[serde(with = "time::serde::rfc3339")]
    submitted: TStamp,
}
impl From<LightQuoteDBEntry> for quotes::LightQuote {
    fn from(dbq: LightQuoteDBEntry) -> Self {
        Self {
            id: dbq.qid,
            status: dbq.status,
            sum: amount::Amount {
                amount: dbq.sum,
                unit: dbq.unit.unwrap_or_default(),
            },
            maturity_date: dbq.maturity_date,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DBQuotes {
    db: Surreal<surrealdb::engine::any::Any>,
}

macro_rules! add_filter_statement {
    ($query:ident, $first:ident, $filter:expr, $statement:expr) => {
        if $filter.is_some() {
            if $first {
                $first = false;
                $query += " WHERE ";
            } else {
                $query += " AND ";
            }
            $query += $statement;
        }
    };
}

impl DBQuotes {
    const TABLE: &'static str = "quotes";

    pub async fn new(cfg: surreal::DBConnConfig) -> SurrealResult<Self> {
        let db_connection = Surreal::<Any>::init();
        db_connection.connect(cfg.connection).await?;
        db_connection.use_ns(cfg.namespace).await?;
        db_connection.use_db(cfg.database).await?;
        Ok(Self { db: db_connection })
    }

    async fn load(&self, qid: Uuid) -> SurrealResult<Option<QuoteDBEntry>> {
        let rid = surrealdb::RecordId::from_table_key(Self::TABLE, qid);
        self.db.select(rid).await
    }

    async fn store(&self, quote: QuoteDBEntry) -> SurrealResult<Option<QuoteDBEntry>> {
        let rid = surrealdb::RecordId::from_table_key(Self::TABLE, quote.qid);
        self.db.insert(rid).content(quote).await
    }

    async fn light_list(
        &self,
        filters: ListFilters,
        sort: Option<SortOrder>,
    ) -> SurrealResult<Vec<LightQuoteDBEntry>> {
        let mut statement = String::from(
            "SELECT qid, status.status as status, bill.sum AS sum, bill.unit AS unit, bill.maturity_date as maturity_date, submitted FROM type::table($table)",
        );

        let ListFilters {
            bill_maturity_date_from,
            bill_maturity_date_to,
            status,
            bill_id,
            bill_drawee_id,
            bill_drawer_id,
            bill_payer_id,
            bill_holder_id,
            bill_currency_unit,
        } = &filters;

        let mut first = true;

        add_filter_statement!(
            statement,
            first,
            bill_maturity_date_from,
            "bill.maturity_date >= $bill_maturity_date_from"
        );
        add_filter_statement!(
            statement,
            first,
            bill_maturity_date_to,
            "bill.maturity_date <= $bill_maturity_date_to"
        );
        let status = status;
        add_filter_statement!(statement, first, status, "status.status == $status");
        add_filter_statement!(statement, first, bill_id, "bill.id == $bill_id");
        add_filter_statement!(
            statement,
            first,
            bill_drawee_id,
            "bill.drawee.node_id == $bill_drawee_id"
        );
        add_filter_statement!(
            statement,
            first,
            bill_drawer_id,
            "bill.drawer.node_id == $bill_drawer_id"
        );
        add_filter_statement!(
            statement,
            first,
            bill_payer_id,
            "(bill.payee.Ident.node_id == $bill_payer_id OR bill.payee.Anon.node_id == $bill_payer_id)"
        );
        add_filter_statement!(
                statement,
                first,
                bill_holder_id,
                "(bill.current_holder.Ident.node_id == $bill_holder_id OR bill.current_holder.Anon.node_id == $bill_holder_id)"
            );
        #[allow(unused_assignments)]
        {
            add_filter_statement!(
                statement,
                first,
                bill_currency_unit,
                "(bill.unit == $bill_currency_unit OR (bill.unit IS NULL AND $bill_currency_unit == 'sat'))"
            );
        }
        if let Some(sort) = sort {
            statement += match sort {
                SortOrder::BillMaturityDateAsc => " ORDER BY maturity_date ASC",
                SortOrder::BillMaturityDateDesc => " ORDER BY maturity_date DESC",
                SortOrder::SubmittedAsc => " ORDER BY submitted ASC",
                SortOrder::SubmittedDesc => " ORDER BY submitted DESC",
                SortOrder::AmountAsc => " ORDER BY sum ASC",
                SortOrder::AmountDesc => " ORDER BY sum DESC",
            };
        }
        let query = self
            .db
            .query(statement)
            .bind(("table", Self::TABLE))
            .bind(filters);

        query.await?.take(0)
    }

    async fn search_by_bill(
        &self,
        bill: &BillId,
        endorser: &NodeId,
    ) -> SurrealResult<Vec<QuoteDBEntry>> {
        let results: Vec<QuoteDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table) WHERE bill.id == $bill AND (bill.current_holder.Anon.node_id == $endorser OR bill.current_holder.Ident.node_id == $endorser) ORDER BY submitted DESC")
            .bind(("table", Self::TABLE))
            .bind(("bill", bill.to_string()))
            .bind(("endorser", endorser.to_string()))
            .await?
            .take(0)?;
        Ok(results)
    }
}

#[async_trait]
impl Repository for DBQuotes {
    async fn load(&self, qid: uuid::Uuid) -> Result<Option<quotes::Quote>> {
        let res = self
            .load(qid)
            .await
            .map_err(|e| Error::QuotesRepository(anyhow!(e)))?
            .map(quote_from_dbentry)
            .transpose()?;
        Ok(res)
    }

    async fn update_status_if_pending(&self, qid: uuid::Uuid, new: quotes::Status) -> Result<()> {
        let recordid = surrealdb::RecordId::from_table_key(Self::TABLE, qid);
        let before: Option<QuoteDBEntry> = self
            .db
            .query("UPDATE $rid SET status = $new WHERE status.status == $status RETURN BEFORE ")
            .bind(("rid", recordid))
            .bind(("new", new))
            .bind(("status", quotes::StatusDiscriminants::Pending))
            .await
            .map_err(|e| Error::QuotesRepository(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::QuotesRepository(anyhow!(e)))?;
        match before {
            Some(QuoteDBEntry {
                status: quotes::Status::Pending { .. },
                ..
            }) => Ok(()),
            Some(_) => Err(Error::QuotesRepository(anyhow!("Quote not pending"))),
            None => Err(Error::QuotesRepository(anyhow!(
                "Quote not found or not pending"
            ))),
        }
    }

    async fn update_status_if_offered(&self, qid: uuid::Uuid, new: quotes::Status) -> Result<()> {
        let recordid = surrealdb::RecordId::from_table_key(Self::TABLE, qid);
        let before: Option<QuoteDBEntry> = self
            .db
            .query("UPDATE $rid SET status = $new WHERE status.status == $status RETURN BEFORE")
            .bind(("rid", recordid))
            .bind(("new", new))
            .bind(("status", quotes::StatusDiscriminants::Offered))
            .await
            .map_err(|e| Error::QuotesRepository(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::QuotesRepository(anyhow!(e)))?;
        match before {
            Some(QuoteDBEntry {
                status: quotes::Status::Offered { .. },
                ..
            }) => Ok(()),
            Some(_) => Err(Error::QuotesRepository(anyhow!("Quote not offered"))),
            None => Err(Error::QuotesRepository(anyhow!(
                "Quote not found or not offered"
            ))),
        }
    }

    async fn update_status_if_accepted(&self, qid: uuid::Uuid, new: quotes::Status) -> Result<()> {
        let recordid = surrealdb::RecordId::from_table_key(Self::TABLE, qid);
        let before: Option<QuoteDBEntry> = self
            .db
            .query("UPDATE $rid SET status = $new WHERE status.status == $status RETURN BEFORE")
            .bind(("rid", recordid))
            .bind(("new", new))
            .bind(("status", quotes::StatusDiscriminants::Accepted))
            .await
            .map_err(|e| Error::QuotesRepository(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::QuotesRepository(anyhow!(e)))?;
        match before {
            Some(QuoteDBEntry {
                status: quotes::Status::Accepted { .. },
                ..
            }) => Ok(()),
            Some(_) => Err(Error::QuotesRepository(anyhow!("Quote not accepted"))),
            None => Err(Error::QuotesRepository(anyhow!(
                "Quote not found or not accepted"
            ))),
        }
    }
    async fn update_status_if_failedebillvalidation(
        &self,
        qid: uuid::Uuid,
        new: quotes::Status,
    ) -> Result<()> {
        let recordid = surrealdb::RecordId::from_table_key(Self::TABLE, qid);
        let before: Option<QuoteDBEntry> = self
            .db
            .query("UPDATE $rid SET status = $new WHERE status.status == $status RETURN BEFORE")
            .bind(("rid", recordid))
            .bind(("new", new))
            .bind(("status", quotes::StatusDiscriminants::FailedEbillValidation))
            .await
            .map_err(|e| Error::QuotesRepository(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::QuotesRepository(anyhow!(e)))?;
        match before {
            Some(QuoteDBEntry {
                status: quotes::Status::FailedEbillValidation { .. },
                ..
            }) => Ok(()),
            Some(_) => Err(Error::QuotesRepository(anyhow!(
                "Quote not failedebillvalidation"
            ))),
            None => Err(Error::QuotesRepository(anyhow!(
                "Quote not found or not failedebillvalidation"
            ))),
        }
    }

    async fn list_light(
        &self,
        filters: ListFilters,
        sort: Option<SortOrder>,
    ) -> Result<Vec<quotes::LightQuote>> {
        let db_result = self
            .light_list(filters, sort)
            .await
            .map_err(|e| Error::QuotesRepository(anyhow!(e)))?;
        let response = db_result
            .into_iter()
            .map(std::convert::Into::into)
            .collect();
        Ok(response)
    }

    async fn search_by_bill(&self, bill: &BillId, endorser: &NodeId) -> Result<Vec<quotes::Quote>> {
        let res = self
            .search_by_bill(bill, endorser)
            .await
            .map_err(|e| Error::QuotesRepository(anyhow!(e)))?
            .into_iter()
            .map(quote_from_dbentry)
            .collect::<Result<Vec<_>>>()?;
        Ok(res)
    }

    async fn store(&self, quote: quotes::Quote) -> Result<()> {
        self.store(quote.into())
            .await
            .map_err(|e| Error::QuotesRepository(anyhow!(e)))?;
        Ok(())
    }
}

////////////////////////////////////////////////////////////////////////// Migrations DB
/// The whole quote DB is migrated to PostgreSQL at once: a single record marks it.
const MIGRATIONS_TABLE: &str = "migrations";
const MIGRATION_KEY: &str = "quote";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct MigrationDBEntry {
    id: surrealdb::RecordId,
    #[serde(with = "time::serde::rfc3339")]
    migrated_at: TStamp,
}

impl DBQuotes {
    pub async fn is_migrated(&self) -> Result<bool> {
        let rid = surrealdb::RecordId::from_table_key(MIGRATIONS_TABLE, MIGRATION_KEY);
        let entry: Option<MigrationDBEntry> = self
            .db
            .select(rid)
            .await
            .map_err(|e| Error::QuotesRepository(anyhow!(e)))?;
        Ok(entry.is_some())
    }

    pub async fn mark_migrated(&self) -> Result<()> {
        let rid = surrealdb::RecordId::from_table_key(MIGRATIONS_TABLE, MIGRATION_KEY);
        let entry = MigrationDBEntry {
            id: rid.clone(),
            migrated_at: time::OffsetDateTime::now_utc(),
        };
        let _: Option<MigrationDBEntry> = self
            .db
            .upsert(rid)
            .content(entry)
            .await
            .map_err(|e| Error::QuotesRepository(anyhow!(e)))?;
        Ok(())
    }

    pub async fn count_quotes(&self) -> Result<usize> {
        #[derive(serde::Deserialize)]
        struct Count {
            count: usize,
        }
        let count: Option<Count> = self
            .db
            .query("SELECT count() FROM type::table($table) GROUP ALL")
            .bind(("table", Self::TABLE))
            .await
            .map_err(|e| Error::QuotesRepository(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::QuotesRepository(anyhow!(e)))?;
        Ok(count.map_or(0, |c| c.count))
    }

    /// Reads `limit` quotes starting from `start`, in record-id order so that
    /// consecutive batches neither skip nor repeat a quote.
    pub async fn dump_quotes(&self, start: usize, limit: usize) -> Result<Vec<quotes::Quote>> {
        let entries: Vec<QuoteDBEntry> = self
            .db
            .query("SELECT * FROM type::table($table) ORDER BY id LIMIT $limit START $start")
            .bind(("table", Self::TABLE))
            .bind(("limit", limit))
            .bind(("start", start))
            .await
            .map_err(|e| Error::QuotesRepository(anyhow!(e)))?
            .take(0)
            .map_err(|e| Error::QuotesRepository(anyhow!(e)))?;
        entries.into_iter().map(quote_from_dbentry).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn init_db() -> DBQuotes {
        DBQuotes::new(surreal::DBConnConfig {
            connection: "mem://".to_string(),
            namespace: "test".to_string(),
            database: "test".to_string(),
        })
        .await
        .unwrap()
    }

    /// records written before multi-currency support carry no `bill.unit`: they are sat
    #[tokio::test]
    async fn records_without_unit_read_as_sat() {
        let db = init_db().await;
        let mut bill = quotes::BillInfo::random();
        bill.sum.amount = 4_200;
        let quote = quotes::Quote {
            id: Uuid::new_v4(),
            bill,
            submitted: TStamp::UNIX_EPOCH,
            status: quotes::Status::Denied {
                tstamp: TStamp::UNIX_EPOCH,
            },
        };
        Repository::store(&db, quote.clone()).await.unwrap();
        db.db
            .query("UPDATE type::table($table) UNSET bill.unit")
            .bind(("table", DBQuotes::TABLE))
            .await
            .unwrap()
            .check()
            .unwrap();

        let loaded = Repository::load(&db, quote.id).await.unwrap().unwrap();
        assert_eq!(loaded.bill.sum.amount, 4_200);
        assert_eq!(loaded.bill.sum.unit, ecash::DEFAULT_CURRENCY_UNIT);
        let lights = Repository::list_light(&db, ListFilters::default(), None)
            .await
            .unwrap();
        assert_eq!(lights.len(), 1);
        assert_eq!(lights[0].sum.unit, ecash::DEFAULT_CURRENCY_UNIT);
    }

    #[tokio::test]
    async fn mark_migrated_sets_the_marker() {
        let db = init_db().await;
        assert!(!db.is_migrated().await.unwrap());

        db.mark_migrated().await.unwrap();
        assert!(db.is_migrated().await.unwrap());
    }
}
