// ----- standard library imports
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
// ----- extra library imports
use anyhow::anyhow;
use async_trait::async_trait;
use bcr_common::core::{BillId, NodeId};
use strum::IntoDiscriminant;
use uuid::Uuid;
// ----- local modules
// ----- local imports
use crate::{
    error::{Error, Result},
    persistence::Repository,
    quotes,
    service::{ListFilters, SortOrder},
};

#[allow(dead_code)]
#[derive(Default, Clone, Debug)]
pub struct QuotesIDMap {
    quotes: Arc<RwLock<HashMap<Uuid, quotes::Quote>>>,
}
#[async_trait]
impl Repository for QuotesIDMap {
    async fn search_by_bill(&self, bill: &BillId, endorser: &NodeId) -> Result<Vec<quotes::Quote>> {
        Ok(self
            .quotes
            .read()
            .unwrap()
            .iter()
            .filter(|(_, quote)| {
                let holder = &quote
                    .bill
                    .endorsees
                    .last()
                    .unwrap_or(&quote.bill.payee)
                    .node_id();
                quote.bill.id == *bill && holder == endorser
            })
            .map(|x| x.1.clone())
            .collect())
    }

    async fn store(&self, quote: quotes::Quote) -> Result<()> {
        self.quotes.write().unwrap().insert(quote.id, quote);
        Ok(())
    }
    async fn load(&self, id: uuid::Uuid) -> Result<Option<quotes::Quote>> {
        Ok(self.quotes.read().unwrap().get(&id).cloned())
    }

    async fn update_status_if_pending(&self, qid: uuid::Uuid, new: quotes::Status) -> Result<()> {
        let mut m = self.quotes.write().unwrap();
        let result = m.get_mut(&qid);
        if let Some(old) = result {
            if matches!(old.status, quotes::Status::Pending { .. }) {
                old.status = new;
                return Ok(());
            }
        }
        Err(Error::QuotesRepository(anyhow!(
            "quote {qid} not found or not pending"
        )))
    }

    async fn update_status_if_offered(&self, qid: uuid::Uuid, new: quotes::Status) -> Result<()> {
        let mut m = self.quotes.write().unwrap();
        let result = m.get_mut(&qid);
        if let Some(old) = result {
            if matches!(old.status, quotes::Status::Offered { .. }) {
                old.status = new;
                return Ok(());
            }
        }
        Err(Error::QuotesRepository(anyhow!(
            "quote {qid} not found or not offered"
        )))
    }

    async fn update_status_if_accepted(&self, qid: uuid::Uuid, new: quotes::Status) -> Result<()> {
        let mut m = self.quotes.write().unwrap();
        let result = m.get_mut(&qid);
        if let Some(old) = result {
            if matches!(old.status, quotes::Status::Accepted { .. }) {
                old.status = new;
                return Ok(());
            }
        }
        Err(Error::QuotesRepository(anyhow!(
            "quote {qid} not found or not accepted"
        )))
    }

    async fn update_status_if_failedebillvalidation(
        &self,
        qid: uuid::Uuid,
        new: quotes::Status,
    ) -> Result<()> {
        let mut m = self.quotes.write().unwrap();
        let result = m.get_mut(&qid);
        if let Some(old) = result {
            if matches!(old.status, quotes::Status::FailedEbillValidation { .. }) {
                old.status = new;
                return Ok(());
            }
        }
        Err(Error::QuotesRepository(anyhow!(
            "quote {qid} not found or not failedebillvalidation"
        )))
    }

    async fn list_light(
        &self,
        filters: ListFilters,
        sort: Option<SortOrder>,
    ) -> Result<Vec<quotes::LightQuote>> {
        let mut a: Vec<quotes::Quote> = self
            .quotes
            .read()
            .unwrap()
            .iter()
            .filter(|(_, quote)| {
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
                if let Some(bill_maturity_date_from) = bill_maturity_date_from {
                    if quote.bill.maturity_date < *bill_maturity_date_from {
                        return false;
                    }
                }
                if let Some(bill_maturity_date_to) = bill_maturity_date_to {
                    if quote.bill.maturity_date > *bill_maturity_date_to {
                        return false;
                    }
                }
                if let Some(status) = status {
                    if quote.status.discriminant() != *status {
                        return false;
                    }
                }
                if let Some(bill_id) = bill_id {
                    if quote.bill.id != *bill_id {
                        return false;
                    }
                }
                if let Some(bill_drawee_id) = bill_drawee_id {
                    if quote.bill.drawee.node_id != *bill_drawee_id {
                        return false;
                    }
                }
                if let Some(bill_drawer_id) = bill_drawer_id {
                    if quote.bill.drawer.node_id != *bill_drawer_id {
                        return false;
                    }
                }
                if let Some(bill_payer_id) = bill_payer_id {
                    if quote.bill.payee.node_id() != *bill_payer_id {
                        return false;
                    }
                }
                if let Some(bill_holder_id) = bill_holder_id {
                    let holder_id = &quote
                        .bill
                        .endorsees
                        .last()
                        .unwrap_or(&quote.bill.payee)
                        .node_id();
                    if *holder_id != *bill_holder_id {
                        return false;
                    }
                }
                if let Some(bill_currency_unit) = bill_currency_unit {
                    if quote.bill.sum.unit != *bill_currency_unit {
                        return false;
                    }
                }
                true
            })
            .map(|(_, quote)| quote.clone())
            .collect();
        if let Some(sort) = sort {
            let comparator = match sort {
                SortOrder::BillMaturityDateAsc => |q1: &quotes::Quote, q2: &quotes::Quote| {
                    q1.bill.maturity_date.cmp(&q2.bill.maturity_date)
                },
                SortOrder::BillMaturityDateDesc => |q1: &quotes::Quote, q2: &quotes::Quote| {
                    q2.bill.maturity_date.cmp(&q1.bill.maturity_date)
                },
                SortOrder::SubmittedAsc => {
                    |q1: &quotes::Quote, q2: &quotes::Quote| q1.submitted.cmp(&q2.submitted)
                }
                SortOrder::SubmittedDesc => {
                    |q1: &quotes::Quote, q2: &quotes::Quote| q2.submitted.cmp(&q1.submitted)
                }
                SortOrder::AmountAsc => |q1: &quotes::Quote, q2: &quotes::Quote| {
                    q1.bill
                        .sum
                        .amount
                        .partial_cmp(&q2.bill.sum.amount)
                        .unwrap_or_else(|| {
                            q1.bill
                                .sum
                                .unit
                                .to_string()
                                .cmp(&q2.bill.sum.unit.to_string())
                        })
                },
                SortOrder::AmountDesc => |q1: &quotes::Quote, q2: &quotes::Quote| {
                    q2.bill
                        .sum
                        .amount
                        .partial_cmp(&q1.bill.sum.amount)
                        .unwrap_or_else(|| {
                            q2.bill
                                .sum
                                .unit
                                .to_string()
                                .cmp(&q1.bill.sum.unit.to_string())
                        })
                },
            };
            a.sort_by(comparator);
        }
        let b = a
            .into_iter()
            .map(|quote| quotes::LightQuote {
                id: quote.id,
                status: quote.status.discriminant(),
                sum: quote.bill.sum,
                maturity_date: quote.bill.maturity_date,
            })
            .collect();
        Ok(b)
    }
}
