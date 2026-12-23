// ----- standard library imports
use std::sync::Arc;
// ----- extra library imports
use anyhow::Result as AnyResult;
use async_trait::async_trait;
use bcr_common::core::mint::issued;
use bcr_wdc_utils::{routine::Routine, TStamp};
use uuid::Uuid;
// ----- local imports
use crate::{error::Result, onchain::MintStatus};

// ----- end imports

pub struct MintOpMonitor {
    pub srvc: Arc<crate::onchain::Service>,
}

impl MintOpMonitor {
    async fn check_pendings(&self) -> Result<()> {
        let pendings = self.srvc.repo.list_pending_mintops().await?;
        for pending in pendings {
            if let Err(error) = self.check_pending(pending).await {
                tracing::error!("mintop {pending} failed: {error}");
            }
        }
        Ok(())
    }

    async fn check_pending(&self, pending: Uuid) -> Result<()> {
        let op = self.srvc.repo.load_mintop(pending).await?;
        let MintStatus::Pending { blinds } = op.status else {
            tracing::warn!("mintop {pending} is not pending, skipping");
            return Ok(());
        };
        let settled = self
            .srvc
            .clowder_cl
            .verify_onchain_mint_payment(op.qid, op.kid, op.target, op.expiry)
            .await?;
        let Some(received) = settled else {
            tracing::debug!("mintop {pending} is not settled yet, skipping");
            return Ok(());
        };
        let issued: Vec<_> = issued(&blinds, |b| b.amount.to_u64(), received.to_sat())
            .into_iter()
            .cloned()
            .collect();
        let new = if issued.is_empty() {
            tracing::info!("mintop {pending} expired");
            MintStatus::Expired
        } else {
            tracing::info!("mintop {pending} received {received} of {}", op.target);
            let signatures = self.srvc.wdc.sign(issued).await?;
            self.srvc
                .clowder_cl
                .mint_onchain(op.qid, op.kid, signatures.clone())
                .await?;
            MintStatus::Paid { signatures }
        };
        self.srvc.repo.update_mintop_status(op.qid, new).await?;
        Ok(())
    }
}

#[async_trait]
impl Routine for MintOpMonitor {
    async fn run_task(&self, _now: TStamp) -> AnyResult<Option<std::time::Duration>> {
        self.check_pendings().await?;
        self.srvc.finish_mint_reclaims().await?;
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onchain::{
        MintOperation, MockClowderClient, MockRepository, MockWildcatClient, Service,
    };
    use bcr_common::{cashu, core, core_tests};
    use bcr_wdc_utils::signatures::test_utils as signatures_test;
    use std::str::FromStr;

    fn monitor(
        wdc: MockWildcatClient,
        repo: MockRepository,
        clowder: MockClowderClient,
    ) -> MintOpMonitor {
        MintOpMonitor {
            srvc: Arc::new(Service {
                wdc: Arc::new(wdc),
                repo: Arc::new(repo),
                clowder_cl: Arc::new(clowder),
                melt_quote_expiry: time::Duration::seconds(3600),
                mint_quote_expiry: time::Duration::seconds(3600),
                min_mint_threshold: bitcoin::Amount::ZERO,
                mint_reclaim_fee: bitcoin::Amount::ZERO,
                melt_fee_ppk: 10,
                min_feerate_sat_per_vb: 1.0,
                alpha_id: core::generate_random_keypair().public_key(),
                melts_in_flight: Default::default(),
            }),
        }
    }

    async fn check(settled: Option<u64>, signed: &'static [u64], updates: usize) {
        let mut wdc = MockWildcatClient::new();
        let mut repo = MockRepository::new();
        let mut clowder = MockClowderClient::new();
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let amounts = [1u64, 2, 4, 8].map(cashu::Amount::from);
        let blinds: Vec<_> = signatures_test::generate_blinds(keyset.id.into(), &amounts)
            .into_iter()
            .map(|b| cashu::BlindedMessage::from(b.0))
            .collect();
        let op = MintOperation {
            qid: uuid::Uuid::new_v4(),
            kid: keyset.id.into(),
            recipient: bitcoin::Address::from_str("1BwBExCU5qfkt1G7rqX8zDkKhhGe2p9Fdb").unwrap(),
            target: bitcoin::Amount::from_sat(5),
            expiry: time::OffsetDateTime::now_utc(),
            wallet_key: None,
            reclaim: None,
            status: MintStatus::Pending { blinds },
        };
        let (qid, target) = (op.qid, op.target);
        repo.expect_list_pending_mintops()
            .returning(move || Ok(vec![qid]));
        repo.expect_load_mintop().returning(move |_| Ok(op.clone()));
        clowder
            .expect_verify_onchain_mint_payment()
            .withf(move |_, _, payment_amount, _| *payment_amount == target)
            .returning(move |_, _, _, _| Ok(settled.map(bitcoin::Amount::from_sat)));
        wdc.expect_sign()
            .withf(move |blinds| {
                blinds
                    .iter()
                    .map(|b| b.amount.to_u64())
                    .eq(signed.iter().copied())
            })
            .times(usize::from(!signed.is_empty()))
            .returning(|_| Ok(vec![]));
        clowder
            .expect_mint_onchain()
            .times(usize::from(!signed.is_empty()))
            .returning(|_, _, signatures| Ok(signatures));
        repo.expect_update_mintop_status()
            .times(updates)
            .returning(|_, _| Ok(()));
        monitor(wdc, repo, clowder).check_pendings().await.unwrap();
    }

    #[tokio::test]
    async fn signs_the_blinds_the_received_amount_covers() {
        check(Some(10), &[2, 8], 1).await;
    }

    #[tokio::test]
    async fn a_quote_settled_below_its_target_is_signed_for_what_it_received() {
        check(Some(3), &[1, 2], 1).await;
        check(Some(0), &[], 1).await;
        check(None, &[], 0).await;
    }

    #[tokio::test]
    async fn a_failing_quote_does_not_hold_back_the_others() {
        let mut repo = MockRepository::new();
        let mut clowder = MockClowderClient::new();
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let (failing, expired) = (Uuid::new_v4(), Uuid::new_v4());
        repo.expect_list_pending_mintops()
            .returning(move || Ok(vec![failing, expired]));
        repo.expect_load_mintop().returning(move |qid| {
            Ok(MintOperation {
                qid,
                kid: keyset.id.into(),
                recipient: bitcoin::Address::from_str("1BwBExCU5qfkt1G7rqX8zDkKhhGe2p9Fdb")
                    .unwrap(),
                target: bitcoin::Amount::from_sat(5),
                expiry: time::OffsetDateTime::now_utc(),
                wallet_key: None,
                reclaim: None,
                status: MintStatus::Pending { blinds: vec![] },
            })
        });
        clowder
            .expect_verify_onchain_mint_payment()
            .times(2)
            .returning(move |qid, _, _, _| {
                if qid == failing {
                    Err(crate::error::Error::InvalidInput(String::from("failing")))
                } else {
                    Ok(Some(bitcoin::Amount::ZERO))
                }
            });
        repo.expect_update_mintop_status()
            .withf(move |qid, _| *qid == expired)
            .times(1)
            .returning(|_, _| Ok(()));

        monitor(MockWildcatClient::new(), repo, clowder)
            .check_pendings()
            .await
            .unwrap();
    }
}
