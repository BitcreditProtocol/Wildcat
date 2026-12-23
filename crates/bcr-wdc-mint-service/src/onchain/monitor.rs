// ----- standard library imports
use std::sync::Arc;
// ----- extra library imports
use anyhow::Result as AnyResult;
use async_trait::async_trait;
use bcr_wdc_utils::{routine::Routine, TStamp};
// ----- local imports
use crate::{
    core,
    error::Result,
    onchain::{ClowderClient, MintStatus, WildcatCl, WildcatClient},
};

// ----- end imports

pub struct MintOpMonitor {
    pub srvc: Arc<crate::onchain::Service>,
    pub core: Arc<core::service::Service>,
    pub clowder: Arc<dyn ClowderClient>,
}

impl MintOpMonitor {
    async fn check_pendings(&self, wdc: &dyn WildcatClient, now: TStamp) -> Result<()> {
        let pendings = self.srvc.repo.list_pending_mintops(now).await?;
        for pending in pendings {
            let op = self.srvc.repo.load_mintop(pending).await?;
            let MintStatus::Pending { blinds } = op.status else {
                tracing::warn!("mintop {pending} is not pending, skipping");
                continue;
            };
            let received = self
                .clowder
                .verify_onchain_mint_payment(op.qid, op.kid, op.target, op.expiry)
                .await?;
            if received >= op.target {
                tracing::info!("mintop {pending} {received} >= {}", op.target);
                let signatures = wdc.sign(blinds).await?;
                let new = MintStatus::Paid {
                    signatures: signatures.clone(),
                };
                self.clowder
                    .mint_onchain(op.qid, op.kid, signatures)
                    .await?;
                self.srvc.repo.update_mintop_status(op.qid, new).await?;
            } else if op.expiry < now {
                // TODO: we should accept transactions included in the first block after expiry
                tracing::info!("mintop {pending} expired");
                let new = MintStatus::Expired;
                self.srvc.repo.update_mintop_status(op.qid, new).await?;
            }
        }
        Ok(())
    }
}

#[async_trait]
impl Routine for MintOpMonitor {
    async fn run_task(&self, now: TStamp) -> AnyResult<Option<std::time::Duration>> {
        let wdc = WildcatCl {
            core: self.core.clone(),
        };
        self.check_pendings(&wdc, now).await?;
        Ok(None)
    }
}
