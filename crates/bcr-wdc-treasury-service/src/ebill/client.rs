// ----- standard library imports
use std::sync::Arc;
// ----- extra library imports
use async_trait::async_trait;
use bcr_common::{
    cashu,
    client::{
        admin::clowder::Client as ClowderRestClient, clowder::ClowderNatsClient,
        core::Client as CoreClient, ebill::Client as EbillClient,
    },
    clowder::taproot,
    core::{self, amount, BillId},
    ecash,
    wire::{bill as wire_bill, clowder as wire_clowder},
};
use bitcoin::hashes::Hash;
use uuid::Uuid;
// ----- local imports
use crate::{
    ebill,
    error::{Error, Result},
    vault, TStamp,
};

// ----- end imports

pub struct ClwdrCl {
    pub rest: Arc<ClowderRestClient>,
    pub nats: Arc<ClowderNatsClient>,
}

#[async_trait]
impl ebill::ClowderClient for ClwdrCl {
    async fn register_ebill(
        &self,
        bid: BillId,
        amount: u64,
        unit: ecash::CurrencyUnit,
    ) -> Result<()> {
        let request = wire_clowder::RegisterEbillRequest {
            bill_id: bid,
            amount,
            unit: Some(cashu::CurrencyUnit::from(unit)),
        };
        let response = wire_clowder::RegisterEbillResponse {};
        let _resp = self.nats.register_ebill(request, response).await?;
        Ok(())
    }

    async fn minting_ebill(
        &self,
        keyset_id: cashu::Id,
        quote_id: Uuid,
        amount: u64,
        bill_id: core::BillId,
        signatures: Vec<cashu::BlindSignature>,
    ) -> Result<Vec<cashu::BlindSignature>> {
        let request = wire_clowder::MintEbillRequest {
            keyset_id,
            amount,
            bill_id,
            quote_id,
        };
        let response = wire_clowder::MintEbillResponse { signatures };
        let res = self.nats.mint_bill(request, response).await?;
        Ok(res.signatures)
    }

    async fn request_to_pay_ebill(
        &self,
        bid: BillId,
        payment_address: bitcoin::Address,
        block_id: u64,
        previous_block_hash: bitcoin::hashes::sha256::Hash,
        amount: bitcoin::Amount,
    ) -> Result<()> {
        let req = wire_clowder::RequestToPayEbillRequest {
            bill_id: bid,
            payment_address: payment_address.into_unchecked(),
            block_id,
            previous_block_hash,
            amount,
        };
        let resp = wire_clowder::RequestToPayEbillResponse {};
        let _resp = self.nats.request_to_pay_bill(req, resp).await?;
        Ok(())
    }

    async fn request_onchain_ebill_address(
        &self,
        bid: BillId,
        block_id: u64,
        previous_block_hash: bitcoin::hashes::sha256::Hash,
    ) -> Result<bitcoin::Address> {
        let info = self.rest.get_info().await?;
        let network = info.network;
        let frost_agg_key = info.multisig_agg_xonly;
        let derived_address = taproot::derive_ebill_mint_req_to_pay_address(
            &frost_agg_key,
            &bid,
            block_id,
            previous_block_hash.as_byte_array(),
            network,
        )
        .map_err(|e| Error::Internal(e.to_string()))?;
        Ok(derived_address)
    }
}

pub struct WildcatCl {
    pub core: Arc<CoreClient>,
    pub ebill: Box<EbillClient>,
}

#[async_trait]
impl ebill::WildcatClient for WildcatCl {
    async fn info(&self, kid: cashu::Id) -> Result<ecash::KeySetInfo> {
        let kinfo = self.core.keyset_info(kid).await?;
        Ok(kinfo)
    }

    async fn keys(&self, kid: cashu::Id) -> Result<ecash::KeySet> {
        let keyset = self.core.keys(kid).await?;
        Ok(keyset)
    }

    async fn sign(&self, c_blinds: &[cashu::BlindedMessage]) -> Result<Vec<cashu::BlindSignature>> {
        let blinds = c_blinds
            .iter()
            .cloned()
            .map(ecash::BlindedMessage::try_from)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let res = self.core.sign(&blinds).await?;
        Ok(res.into_iter().map(From::from).collect())
    }

    async fn burn(&self, c_proofs: Vec<cashu::Proof>) -> Result<()> {
        let proofs = c_proofs
            .into_iter()
            .map(ecash::Proof::try_from)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        self.core.burn(proofs).await?;
        Ok(())
    }

    async fn recover(&self, c_proofs: Vec<cashu::Proof>) -> Result<()> {
        let proofs = c_proofs
            .into_iter()
            .map(ecash::Proof::try_from)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        self.core.recover(proofs).await?;
        Ok(())
    }

    async fn prepare_request_to_pay(
        &self,
        bid: core::BillId,
    ) -> Result<(u64, bitcoin::hashes::sha256::Hash)> {
        let request = wire_bill::PrepareRequestToPayBitcreditBillPayload { bill_id: bid };
        let resp: wire_bill::PrepareRequestToPayBitcreditBillResponse =
            self.ebill.prepare_request_to_pay_bill(&request).await?;

        Ok((resp.block_id, resp.previous_block_hash))
    }

    async fn request_to_pay(
        &self,
        bill_id: core::BillId,
        deadline: TStamp,
        exchange_rate: amount::ExchangeRate,
        payment_address: bitcoin::Address,
    ) -> Result<secp256k1::SecretKey> {
        let request = wire_bill::RequestToPayBitcreditBillPayload {
            bill_id,
            deadline,
            exchange_rate,
            payment_address: payment_address.into_unchecked(),
        };
        let resp: wire_bill::RequestToPayBitcreditBillResponse =
            self.ebill.request_to_pay_bill(&request).await?;
        Ok(resp.bill_private_key)
    }

    async fn is_bill_paid(&self, bill_id: core::BillId) -> Result<bool> {
        let status = self.ebill.get_payment_status(bill_id).await?;
        Ok(status.payment_status.paid)
    }

    async fn get_bill_amount(&self, bill_id: core::BillId) -> Result<amount::Amount> {
        let bill = self.ebill.get_bill(&bill_id).await?;
        Ok(bill.data.amount)
    }
}

pub struct VaultSrvc {
    pub vault: Arc<vault::Service>,
}

#[async_trait]
impl ebill::VaultService for VaultSrvc {
    async fn store_proofs(&self, proofs: Vec<cashu::Proof>) -> Result<()> {
        self.vault.store_proofs(proofs).await
    }
}
