// ----- standard library imports
// ----- extra library imports
use async_trait::async_trait;
use bcr_common::{cashu, ecash};
use bcr_wdc_utils::keys as keys_utils;
use bitcoin::secp256k1::schnorr;
// ----- local imports
use crate::{error::Result, TStamp};
// ----- local modules
pub mod inmemory;
pub mod sqlx;

// ----- end imports

#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait Repository: Send + Sync {
    async fn keys_store(&self, keys: keys_utils::MintKeysEntry) -> Result<()>;
    async fn keys_info(&self, id: cashu::Id) -> Result<Option<ecash::MintKeySetInfo>>;
    async fn keys_load(&self, id: cashu::Id) -> Result<Option<ecash::MintKeySet>>;
    async fn keys_list_info(
        &self,
        currency: Option<ecash::CurrencyUnit>,
        min_expiration_tstamp: Option<u64>,
        max_expiration_tstamp: Option<u64>,
    ) -> Result<Vec<ecash::MintKeySetInfo>>;
    async fn keys_infos_for_expiration_date(
        &self,
        expire: u64,
    ) -> Result<Vec<ecash::MintKeySetInfo>>;
    /// WARNING: this method should do strict insert, all or nothing.
    async fn signatures_store(&self, signatures: Vec<StoredSignature>) -> Result<()>;
    async fn signature_load(
        &self,
        blind: &cashu::BlindedMessage,
    ) -> Result<Option<cashu::BlindSignature>>;
    /// Atomically completes the local state transition for an acknowledged swap.
    ///
    /// On success, the finalized commitment stays loadable through `swap_load`.
    async fn swap_finalize(
        &self,
        proofs: Vec<cashu::Proof>,
        signatures: Vec<StoredSignature>,
        fees: Vec<cashu::BlindSignature>,
        commitment: schnorr::Signature,
    ) -> Result<()>;
    async fn swap_load(&self, commitment: &schnorr::Signature) -> Result<Option<StoredCommitment>>;
    /// WARNING: this method should do strict insert. all or nothing
    async fn proofs_insert(&self, tokens: Vec<cashu::Proof>) -> Result<()>;
    async fn proofs_contains(&self, y: cashu::PublicKey) -> Result<Option<cashu::ProofState>>;
    async fn commitment_store(
        &self,
        inputs: Vec<cashu::PublicKey>,
        outputs: Vec<cashu::PublicKey>,
        expiration: TStamp,
        wallet_key: cashu::PublicKey,
        commitment: schnorr::Signature,
        fp_digest: [u8; 32],
        signed: SignatureOwner,
    ) -> Result<()>;
    async fn commitment_load(&self, signature: &schnorr::Signature) -> Result<StoredCommitment>;
    async fn commitment_contains_inputs(&self, inputs: &[cashu::PublicKey]) -> Result<bool>;
    async fn commitment_contains_outputs(&self, outputs: &[cashu::PublicKey]) -> Result<bool>;
    async fn commitment_delete(&self, commitment: schnorr::Signature) -> Result<()>;
    async fn commitment_clean_expired(&self, now: TStamp) -> Result<()>;
    async fn ys_store(&self, inputs: Vec<cashu::PublicKey>, deadline: TStamp) -> Result<()>;
    async fn ys_release(&self, inputs: Vec<cashu::PublicKey>, deadline: TStamp) -> Result<()>;
    async fn ys_contains(&self, inputs: &[cashu::PublicKey]) -> Result<Vec<bool>>;
    async fn ys_clean_expired(&self, now: TStamp) -> Result<()>;
    // no need to delete as inputs can only end up being burnt, and they will appear as spent in
    // ProofRepository, or they will be cleaned up after the deadline by clean_expired
}

#[derive(Clone, Debug)]
pub struct StoredSignature {
    pub y: cashu::PublicKey,
    pub signature: cashu::BlindSignature,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SignatureOwner {
    Unsigned,
    Alpha,
    Beta,
}

#[derive(Clone, Debug)]
pub struct StoredCommitment {
    pub inputs: Vec<cashu::PublicKey>,
    pub outputs: Vec<cashu::PublicKey>,
    pub expiration: TStamp,
    pub fp_digest: [u8; 32],
    pub signed: SignatureOwner,
    pub fees: Option<Vec<cashu::BlindSignature>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ebill, error::Error, onchain, vault};
    use bcr_common::{cashu::ProofsMethods, core, core_tests};
    use bcr_wdc_utils::signatures::test_utils as signatures_test;
    use bitcoin::{
        key::rand,
        secp256k1::{self as secp, schnorr},
    };
    use std::str::FromStr;
    use uuid::Uuid;

    fn random_cdk_pks(sz: usize) -> Vec<cashu::PublicKey> {
        std::iter::repeat_with(|| {
            cashu::PublicKey::from(bcr_common::core::generate_random_keypair().public_key())
        })
        .take(sz)
        .collect()
    }

    fn init_memmap_db() -> impl Repository {
        inmemory::Repository::default()
    }

    //////////////////////////////////////////////////////////////////// KeysRepository

    #[tokio::test]
    async fn test_keysrepo_info() {
        let db = init_memmap_db();
        keysrepo_info(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_keysrepo_info_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        keysrepo_info(db).await;
    }
    async fn keysrepo_info(db: impl Repository) {
        let (kinfo, keyset) = core_tests::generate_random_ecash_keyset();
        let entry = keys_utils::MintKeysEntry {
            id: kinfo.id,
            unit: kinfo.unit.clone(),
            active: kinfo.active,
            valid_from: kinfo.valid_from,
            derivation_path: kinfo.derivation_path.clone(),
            derivation_path_index: kinfo.derivation_path_index,
            amounts: kinfo.amounts.clone(),
            input_fee_ppk: kinfo.input_fee_ppk,
            final_expiry: kinfo.final_expiry,
            keys: keyset.keys,
        };
        db.keys_store(entry).await.unwrap();
        let rinfo = db.keys_info(kinfo.id.into()).await.unwrap().unwrap();
        assert_eq!(rinfo, kinfo);
    }

    #[tokio::test]
    async fn test_keysrepo_listinfo() {
        let db = init_memmap_db();
        keysrepo_list_info(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_keysrepo_listinfo_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        keysrepo_list_info(db).await;
    }
    async fn keysrepo_list_info(db: impl Repository) {
        let (mut info1, keyset1) = core_tests::generate_random_ecash_keyset();
        info1.unit = ecash::DEFAULT_CURRENCY_UNIT;
        info1.final_expiry = Some(10);
        let entry1 = keys_utils::MintKeysEntry {
            id: info1.id,
            unit: info1.unit,
            active: info1.active,
            valid_from: info1.valid_from,
            derivation_path: info1.derivation_path,
            derivation_path_index: info1.derivation_path_index,
            amounts: info1.amounts,
            input_fee_ppk: info1.input_fee_ppk,
            final_expiry: info1.final_expiry,
            keys: keyset1.keys,
        };
        db.keys_store(entry1).await.unwrap();
        let (mut info2, keyset2) = core_tests::generate_random_ecash_keyset();
        info2.unit = ecash::CurrencyUnit::new("usd").unwrap();
        info2.final_expiry = Some(20);
        let entry2 = keys_utils::MintKeysEntry {
            id: info2.id,
            unit: info2.unit,
            active: info2.active,
            valid_from: info2.valid_from,
            derivation_path: info2.derivation_path,
            derivation_path_index: info2.derivation_path_index,
            amounts: info2.amounts,
            input_fee_ppk: info2.input_fee_ppk,
            final_expiry: info2.final_expiry,
            keys: keyset2.keys,
        };
        db.keys_store(entry2).await.unwrap();
        let (mut info3, keyset3) = core_tests::generate_random_ecash_keyset();
        info3.unit = ecash::CurrencyUnit::new("usd").unwrap();
        info3.final_expiry = Some(30);
        let entry3 = keys_utils::MintKeysEntry {
            id: info3.id,
            unit: info3.unit,
            active: info3.active,
            valid_from: info3.valid_from,
            derivation_path: info3.derivation_path,
            derivation_path_index: info3.derivation_path_index,
            amounts: info3.amounts,
            input_fee_ppk: info3.input_fee_ppk,
            final_expiry: info3.final_expiry,
            keys: keyset3.keys,
        };
        db.keys_store(entry3).await.unwrap();

        let rinfos = db.keys_list_info(None, None, None).await.unwrap();
        assert_eq!(rinfos.len(), 3);

        let rinfos = db
            .keys_list_info(Some(ecash::DEFAULT_CURRENCY_UNIT), None, None)
            .await
            .unwrap();
        assert_eq!(rinfos.len(), 1);
        assert_eq!(rinfos[0].unit, ecash::DEFAULT_CURRENCY_UNIT);

        let rinfos = db
            .keys_list_info(
                Some(ecash::CurrencyUnit::new("usd").unwrap()),
                Some(15),
                Some(25),
            )
            .await
            .unwrap();
        assert_eq!(rinfos.len(), 1);
        assert_eq!(rinfos[0].final_expiry, Some(20));
        assert_eq!(rinfos[0].unit, ecash::CurrencyUnit::new("usd").unwrap());
    }

    #[tokio::test]
    async fn test_keysrepo_keyset() {
        let db = init_memmap_db();
        keysrepo_keyset_test(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_keysrepo_keyset_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        keysrepo_keyset_test(db).await;
    }
    async fn keysrepo_keyset_test(db: impl Repository) {
        let (kinfo, keyset) = core_tests::generate_random_ecash_keyset();
        let entry = keys_utils::MintKeysEntry {
            id: kinfo.id,
            unit: kinfo.unit,
            active: kinfo.active,
            valid_from: kinfo.valid_from,
            derivation_path: kinfo.derivation_path,
            derivation_path_index: kinfo.derivation_path_index,
            amounts: kinfo.amounts,
            input_fee_ppk: kinfo.input_fee_ppk,
            final_expiry: kinfo.final_expiry,
            keys: keyset.keys.clone(),
        };
        db.keys_store(entry.clone()).await.unwrap();
        let rkeys = db.keys_load(entry.id.into()).await.unwrap().unwrap();
        assert_eq!(rkeys, keyset);
    }

    #[tokio::test]
    async fn test_keysrepo_infos_for_expiration_date() {
        let db = init_memmap_db();
        keysrepo_infos_for_expiration_date_test(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_keysrepo_infos_for_expiration_date_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        keysrepo_infos_for_expiration_date_test(db).await;
    }
    async fn keysrepo_infos_for_expiration_date_test(db: impl Repository) {
        let (mut info0, keyset0) = core_tests::generate_random_ecash_keyset();
        info0.final_expiry = Some(30);
        let keys0 = keys_utils::MintKeysEntry {
            id: info0.id,
            unit: info0.unit,
            active: info0.active,
            valid_from: info0.valid_from,
            derivation_path: info0.derivation_path,
            derivation_path_index: info0.derivation_path_index,
            amounts: info0.amounts,
            input_fee_ppk: info0.input_fee_ppk,
            final_expiry: info0.final_expiry,
            keys: keyset0.keys,
        };
        db.keys_store(keys0).await.unwrap();
        let (mut info1, keyset1) = core_tests::generate_random_ecash_keyset();
        info1.final_expiry = Some(10);
        let keys1 = keys_utils::MintKeysEntry {
            id: info1.id,
            unit: info1.unit,
            active: info1.active,
            valid_from: info1.valid_from,
            derivation_path: info1.derivation_path,
            derivation_path_index: info1.derivation_path_index,
            amounts: info1.amounts,
            input_fee_ppk: info1.input_fee_ppk,
            final_expiry: info1.final_expiry,
            keys: keyset1.keys,
        };
        db.keys_store(keys1).await.unwrap();
        let res = db.keys_infos_for_expiration_date(10).await.unwrap();
        assert_eq!(res.len(), 2);
        assert_eq!(res[0].final_expiry, Some(10));
        assert_eq!(res[1].final_expiry, Some(30));
        let res = db.keys_infos_for_expiration_date(20).await.unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].final_expiry, Some(30));
    }

    //////////////////////////////////////////////////////////////////// SignaturesRepository

    #[tokio::test]
    async fn test_signsrepo_store() {
        let db = init_memmap_db();
        signsrepo_store(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_signsrepo_store_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        signsrepo_store(db).await;
    }
    async fn signsrepo_store(db: impl Repository) {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let amounts = [cashu::Amount::from(8u64)];
        let y = cashu::PublicKey::from(core::generate_random_keypair().public_key());
        let signature = signatures_test::generate_signatures(keyset.id.into(), &amounts)[0].clone();
        db.signatures_store(vec![StoredSignature { y, signature }])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_signsrepo_store_same_signature_twice() {
        let db = init_memmap_db();
        signsrepo_store_same_signature_twice(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_signsrepo_store_same_signature_twice_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        signsrepo_store_same_signature_twice(db).await;
    }
    async fn signsrepo_store_same_signature_twice(db: impl Repository) {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let amounts = [cashu::Amount::from(8u64)];
        let y = cashu::PublicKey::from(core::generate_random_keypair().public_key());
        let signature = signatures_test::generate_signatures(keyset.id.into(), &amounts)[0].clone();
        let stored = StoredSignature { y, signature };
        db.signatures_store(vec![stored.clone()]).await.unwrap();
        let res = db.signatures_store(vec![stored]).await;
        assert!(matches!(res, Err(Error::Conflict(_))));
    }

    #[tokio::test]
    async fn test_signsrepo_store_is_atomic() {
        let db = init_memmap_db();
        signsrepo_store_is_atomic(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_signsrepo_store_is_atomic_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        signsrepo_store_is_atomic(db).await;
    }
    async fn signsrepo_store_is_atomic(db: impl Repository) {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let amounts = [cashu::Amount::from(8u64), cashu::Amount::from(16u64)];
        let blinds: Vec<_> = signatures_test::generate_blinds(keyset.id.into(), &amounts)
            .into_iter()
            .map(|(blind, _, _)| blind)
            .collect();
        let signatures = signatures_test::generate_signatures(keyset.id.into(), &amounts);
        let fresh = StoredSignature {
            y: blinds[0].blinded_secret,
            signature: signatures[0].clone(),
        };
        let existing = StoredSignature {
            y: blinds[1].blinded_secret,
            signature: signatures[1].clone(),
        };
        db.signatures_store(vec![existing.clone()]).await.unwrap();
        let res = db.signatures_store(vec![fresh, existing]).await;
        assert!(matches!(res, Err(Error::Conflict(_))));
        let c_blinds: Vec<_> = blinds
            .into_iter()
            .map(cashu::BlindedMessage::from)
            .collect();
        let loaded = db.signature_load(&c_blinds[0]).await.unwrap();
        assert!(loaded.is_none());
    }

    /////////////////////////////////////////////////////////////////// ProofRepository
    #[tokio::test]
    async fn test_proofsrepo_insert() {
        let db = init_memmap_db();
        proofsrepo_insert(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_proofsrepo_insert_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        proofsrepo_insert(db).await;
    }
    async fn proofsrepo_insert(db: impl Repository) {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let proofs = core_tests::generate_random_ecash_proofs(
            &keyset,
            &[cashu::Amount::from(16_u64), cashu::Amount::from(8_u64)],
        );
        db.proofs_insert(proofs.clone()).await.unwrap();
        db.proofs_contains(proofs[0].y().unwrap())
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn test_proofsrepo_insert_double_spent_all() {
        let db = init_memmap_db();
        proofsrepo_insert_double_spent_all(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_proofsrepo_insert_double_spent_all_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        proofsrepo_insert_double_spent_all(db).await;
    }
    async fn proofsrepo_insert_double_spent_all(db: impl Repository) {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let proofs = core_tests::generate_random_ecash_proofs(
            &keyset,
            &[cashu::Amount::from(16_u64), cashu::Amount::from(8_u64)],
        );
        db.proofs_insert(proofs.clone()).await.unwrap();
        let res = db.proofs_insert(proofs).await;
        assert!(res.is_err());
        assert!(matches!(res.unwrap_err(), Error::Conflict(_)));
    }

    #[tokio::test]
    async fn test_proofsrepo_insert_double_spent_partial() {
        let db = init_memmap_db();
        proofsrepo_insert_double_spent_partial(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_proofsrepo_insert_double_spent_partial_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        proofsrepo_insert_double_spent_partial(db).await;
    }
    async fn proofsrepo_insert_double_spent_partial(db: impl Repository) {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let proofs = core_tests::generate_random_ecash_proofs(
            &keyset,
            &[
                cashu::Amount::from(16_u64),
                cashu::Amount::from(8_u64),
                cashu::Amount::from(4_u64),
            ],
        );
        db.proofs_insert(proofs[0..2].to_vec()).await.unwrap();
        let res = db.proofs_insert(proofs[1..].to_vec()).await;
        assert!(res.is_err());
        assert!(matches!(res.unwrap_err(), Error::Conflict(_)));
    }

    #[tokio::test]
    async fn test_proofsrepo_insert_double_spent_partial_still_valid() {
        let db = init_memmap_db();
        proofsrepo_insert_double_spent_partial_still_valid(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_proofsrepo_insert_double_spent_partial_still_valid_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        proofsrepo_insert_double_spent_partial_still_valid(db).await;
    }
    async fn proofsrepo_insert_double_spent_partial_still_valid(db: impl Repository) {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let proofs = core_tests::generate_random_ecash_proofs(
            &keyset,
            &[
                cashu::Amount::from(16_u64),
                cashu::Amount::from(8_u64),
                cashu::Amount::from(4_u64),
            ],
        );
        db.proofs_insert(proofs[0..2].to_vec()).await.unwrap();
        let res = db.proofs_insert(proofs[1..].to_vec()).await;
        assert!(res.is_err());
        db.proofs_insert(proofs[2..].to_vec()).await.unwrap();
    }

    #[tokio::test]
    async fn test_proofsrepo_insert_duplicate_in_batch() {
        let db = init_memmap_db();
        proofsrepo_insert_duplicate_in_batch(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_proofsrepo_insert_duplicate_in_batch_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        proofsrepo_insert_duplicate_in_batch(db).await;
    }
    async fn proofsrepo_insert_duplicate_in_batch(db: impl Repository) {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let proof =
            core_tests::generate_random_ecash_proofs(&keyset, &[cashu::Amount::from(16_u64)])
                .pop()
                .unwrap();
        let y = proof.y().unwrap();
        let result = db.proofs_insert(vec![proof.clone(), proof]).await;
        assert!(matches!(result, Err(Error::Conflict(_))));
        assert!(db.proofs_contains(y).await.unwrap().is_none());
    }

    /////////////////////////////////////////////////////////////////// CommitmentRepository

    fn random_wallet_key() -> cashu::PublicKey {
        let pk = secp::generate_keypair(&mut rand::thread_rng()).1;
        cashu::PublicKey::from(pk)
    }

    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_sqlx_proofs_insert_consumes_deadline_reservations(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let proofs = core_tests::generate_random_ecash_proofs(
            &keyset,
            &[cashu::Amount::from(16_u64), cashu::Amount::from(8_u64)],
        );
        let reserved_y = proofs[0].y().unwrap();
        let fresh_y = proofs[1].y().unwrap();
        let deadline = TStamp::from_unix_timestamp(100000).unwrap();
        db.ys_store(vec![reserved_y], deadline).await.unwrap();

        db.proofs_insert(proofs).await.unwrap();

        assert!(db.proofs_contains(reserved_y).await.unwrap().is_some());
        assert!(db.proofs_contains(fresh_y).await.unwrap().is_some());
        assert_eq!(
            db.ys_contains(&[reserved_y, fresh_y]).await.unwrap(),
            vec![false, false]
        );
        db.ys_clean_expired(TStamp::from_unix_timestamp(200000).unwrap())
            .await
            .unwrap();
        assert!(db.proofs_contains(reserved_y).await.unwrap().is_some());
    }

    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_sqlx_proofs_insert_consumes_commitment_reservations(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let proof =
            core_tests::generate_random_ecash_proofs(&keyset, &[cashu::Amount::from(16_u64)])
                .pop()
                .unwrap();
        let committed_y = proof.y().unwrap();
        let expiration = TStamp::from_unix_timestamp(100000).unwrap();
        let signature = signatures_test::random_schnorr_signature();
        db.commitment_store(
            vec![committed_y],
            random_cdk_pks(1),
            expiration,
            random_wallet_key(),
            signature,
            [0_u8; 32],
            SignatureOwner::Unsigned,
        )
        .await
        .unwrap();

        db.proofs_insert(vec![proof]).await.unwrap();

        assert!(db.proofs_contains(committed_y).await.unwrap().is_some());
        assert!(!db.commitment_contains_inputs(&[committed_y]).await.unwrap());
        db.commitment_delete(signature).await.unwrap();
        assert!(db.proofs_contains(committed_y).await.unwrap().is_some());
    }

    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_sqlx_proof_spend_wins_concurrent_reservation(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let proof =
            core_tests::generate_random_ecash_proofs(&keyset, &[cashu::Amount::from(16_u64)])
                .pop()
                .unwrap();
        let y = proof.y().unwrap();
        let deadline = TStamp::from_unix_timestamp(100000).unwrap();
        let reserve_db = db.clone();
        let spend_db = db.clone();

        let (reserve_result, spend_result) = tokio::join!(
            reserve_db.ys_store(vec![y], deadline),
            spend_db.proofs_insert(vec![proof]),
        );

        assert!(matches!(reserve_result, Ok(()) | Err(Error::Conflict(_))));
        assert!(spend_result.is_ok());
        assert!(db.proofs_contains(y).await.unwrap().is_some());
        assert_eq!(db.ys_contains(&[y]).await.unwrap(), vec![false]);
    }

    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_sqlx_commitment_store_rejects_spent_or_reserved_fingerprints(
        pool: ::sqlx::PgPool,
    ) {
        let db = sqlx::Repository::from_pool(pool);
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let proof =
            core_tests::generate_random_ecash_proofs(&keyset, &[cashu::Amount::from(16_u64)])
                .pop()
                .unwrap();
        let spent_y = proof.y().unwrap();
        let reserved_y = random_cdk_pks(1).pop().unwrap();
        let fresh_y = random_cdk_pks(1).pop().unwrap();
        let expiration = TStamp::from_unix_timestamp(100000).unwrap();
        db.proofs_insert(vec![proof]).await.unwrap();
        db.ys_store(vec![reserved_y], expiration + time::Duration::seconds(1))
            .await
            .unwrap();

        for unavailable_y in [spent_y, reserved_y] {
            let signature = signatures_test::random_schnorr_signature();
            let result = db
                .commitment_store(
                    vec![unavailable_y, fresh_y],
                    random_cdk_pks(1),
                    expiration,
                    random_wallet_key(),
                    signature,
                    [0_u8; 32],
                    SignatureOwner::Unsigned,
                )
                .await;

            assert!(matches!(result, Err(Error::Conflict(_))));
            assert!(matches!(
                db.commitment_load(&signature).await,
                Err(Error::ResourceNotFound(_))
            ));
            assert!(!db.commitment_contains_inputs(&[fresh_y]).await.unwrap());
        }
    }

    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_sqlx_commitment_store_claims_own_reservation(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        let reserved_y = random_cdk_pks(1).pop().unwrap();
        let fresh_y = random_cdk_pks(1).pop().unwrap();
        let expiration = TStamp::from_unix_timestamp(100000).unwrap();
        db.ys_store(vec![reserved_y], expiration).await.unwrap();

        db.commitment_store(
            vec![reserved_y, fresh_y],
            random_cdk_pks(1),
            expiration,
            random_wallet_key(),
            signatures_test::random_schnorr_signature(),
            [0_u8; 32],
            SignatureOwner::Unsigned,
        )
        .await
        .unwrap();

        assert!(db.commitment_contains_inputs(&[reserved_y]).await.unwrap());
        assert_eq!(db.ys_contains(&[reserved_y]).await.unwrap(), vec![false]);
    }

    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_sqlx_ys_store_rejects_spent_or_committed_fingerprints(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let proof =
            core_tests::generate_random_ecash_proofs(&keyset, &[cashu::Amount::from(16_u64)])
                .pop()
                .unwrap();
        let spent_y = proof.y().unwrap();
        let committed_y = random_cdk_pks(1).pop().unwrap();
        let fresh_y = random_cdk_pks(1).pop().unwrap();
        let deadline = TStamp::from_unix_timestamp(100000).unwrap();
        db.proofs_insert(vec![proof]).await.unwrap();
        db.commitment_store(
            vec![committed_y],
            random_cdk_pks(1),
            deadline,
            random_wallet_key(),
            signatures_test::random_schnorr_signature(),
            [0_u8; 32],
            SignatureOwner::Unsigned,
        )
        .await
        .unwrap();

        for unavailable_y in [spent_y, committed_y] {
            let result = db.ys_store(vec![unavailable_y, fresh_y], deadline).await;

            assert!(matches!(result, Err(Error::Conflict(_))));
            assert_eq!(
                db.ys_contains(&[unavailable_y, fresh_y]).await.unwrap(),
                vec![false, false]
            );
        }
    }

    #[tokio::test]
    async fn test_commitmentsrepo_store_duplicates() {
        let db = init_memmap_db();
        commitmentsrepo_store_duplicates(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_commitmentsrepo_store_duplicates_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        commitmentsrepo_store_duplicates(db).await;
    }
    async fn commitmentsrepo_store_duplicates(db: impl Repository) {
        let inputs = random_cdk_pks(5);
        let outputs = random_cdk_pks(3);
        let tstamp = TStamp::from_unix_timestamp(100000).unwrap();
        let signature = signatures_test::random_schnorr_signature();
        db.commitment_store(
            inputs.clone(),
            outputs.clone(),
            tstamp,
            random_wallet_key(),
            signature,
            [0u8; 32],
            SignatureOwner::Unsigned,
        )
        .await
        .unwrap();
        let mut duplicated_inputs = random_cdk_pks(3);
        duplicated_inputs.push(inputs[0]);
        let mut duplicated_outputs = random_cdk_pks(3);
        let signature = signatures_test::random_schnorr_signature();
        let res = db
            .commitment_store(
                duplicated_inputs,
                outputs.clone(),
                tstamp,
                random_wallet_key(),
                signature,
                [0u8; 32],
                SignatureOwner::Unsigned,
            )
            .await;
        assert!(res.is_err());
        duplicated_outputs.push(outputs[0]);
        let signature = signatures_test::random_schnorr_signature();
        let res = db
            .commitment_store(
                inputs,
                duplicated_outputs,
                tstamp,
                random_wallet_key(),
                signature,
                [0u8; 32],
                SignatureOwner::Unsigned,
            )
            .await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn test_commitmentsrepo_contains_inputs() {
        let db = init_memmap_db();
        commitmentsrepo_contains_inputs(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_commitmentsrepo_contains_inputs_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        commitmentsrepo_contains_inputs(db).await;
    }
    async fn commitmentsrepo_contains_inputs(db: impl Repository) {
        let inputs = random_cdk_pks(5);
        let outputs = random_cdk_pks(3);
        let tstamp = TStamp::from_unix_timestamp(100000).unwrap();
        let signature = signatures_test::random_schnorr_signature();
        db.commitment_store(
            inputs.clone(),
            outputs.clone(),
            tstamp,
            random_wallet_key(),
            signature,
            [0u8; 32],
            SignatureOwner::Unsigned,
        )
        .await
        .unwrap();
        let mut tester = random_cdk_pks(2);
        let result = db.commitment_contains_inputs(&tester).await;
        assert!(!result.unwrap());
        tester.push(inputs[0]);
        let result = db.commitment_contains_inputs(&tester).await;
        assert!(result.unwrap());
        let result = db.commitment_contains_inputs(&inputs).await;
        assert!(result.unwrap());
        let result = db.commitment_contains_inputs(&outputs).await;
        assert!(!result.unwrap());
    }

    #[tokio::test]
    async fn test_commitmentsrepo_contains_outputs() {
        let db = init_memmap_db();
        commitmentsrepo_contains_outputs(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_commitmentsrepo_contains_outputs_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        commitmentsrepo_contains_outputs(db).await;
    }
    async fn commitmentsrepo_contains_outputs(db: impl Repository) {
        let inputs = random_cdk_pks(5);
        let outputs = random_cdk_pks(3);
        let tstamp = TStamp::from_unix_timestamp(100000).unwrap();
        let signature = signatures_test::random_schnorr_signature();
        db.commitment_store(
            inputs.clone(),
            outputs.clone(),
            tstamp,
            random_wallet_key(),
            signature,
            [0u8; 32],
            SignatureOwner::Unsigned,
        )
        .await
        .unwrap();
        let mut tester = random_cdk_pks(2);
        let result = db.commitment_contains_outputs(&tester).await;
        assert!(!result.unwrap());
        tester.push(outputs[0]);
        let result = db.commitment_contains_outputs(&tester).await;
        assert!(result.unwrap());
        let result = db.commitment_contains_outputs(&outputs).await;
        assert!(result.unwrap());
        let result = db.commitment_contains_outputs(&inputs).await;
        assert!(!result.unwrap());
    }

    #[tokio::test]
    async fn test_commitmentsrepo_load() {
        let db = init_memmap_db();
        commitmentsrepo_load(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_commitmentsrepo_load_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        commitmentsrepo_load(db).await;
    }
    async fn commitmentsrepo_load(db: impl Repository) {
        let mut inputs = random_cdk_pks(5);
        let mut outputs = random_cdk_pks(3);
        let tstamp = TStamp::from_unix_timestamp(100000).unwrap();
        let signature = signatures_test::random_schnorr_signature();
        let fp_digest = [7u8; 32];
        db.commitment_store(
            inputs.clone(),
            outputs.clone(),
            tstamp,
            random_wallet_key(),
            signature,
            fp_digest,
            SignatureOwner::Beta,
        )
        .await
        .unwrap();
        let mut result = db.commitment_load(&signature).await.unwrap();
        result.inputs.sort();
        inputs.sort();
        assert_eq!(result.inputs, inputs);
        result.outputs.sort();
        outputs.sort();
        assert_eq!(result.outputs, outputs);
        assert_eq!(result.expiration, tstamp);
        assert_eq!(result.fp_digest, fp_digest);
        assert_eq!(result.signed, SignatureOwner::Beta);
    }

    #[tokio::test]
    async fn test_commitmentsrepo_store_duplicate_signature() {
        let db = init_memmap_db();
        commitmentsrepo_store_duplicate_signature(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_commitmentsrepo_store_duplicate_signature_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        commitmentsrepo_store_duplicate_signature(db).await;
    }
    async fn commitmentsrepo_store_duplicate_signature(db: impl Repository) {
        let tstamp = TStamp::from_unix_timestamp(100000).unwrap();
        let signature = signatures_test::random_schnorr_signature();
        db.commitment_store(
            random_cdk_pks(5),
            random_cdk_pks(3),
            tstamp,
            random_wallet_key(),
            signature,
            [0u8; 32],
            SignatureOwner::Unsigned,
        )
        .await
        .unwrap();
        let result = db
            .commitment_store(
                random_cdk_pks(5),
                random_cdk_pks(3),
                tstamp,
                random_wallet_key(),
                signature,
                [1u8; 32],
                SignatureOwner::Alpha,
            )
            .await;
        assert!(matches!(result, Err(Error::Conflict(_))));
    }

    #[tokio::test]
    async fn test_commitmentsrepo_delete_releases_inputs_outputs() {
        let db = init_memmap_db();
        commitmentsrepo_delete_releases_inputs_outputs(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_commitmentsrepo_delete_releases_inputs_outputs_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        commitmentsrepo_delete_releases_inputs_outputs(db).await;
    }
    async fn commitmentsrepo_delete_releases_inputs_outputs(db: impl Repository) {
        let inputs = random_cdk_pks(5);
        let outputs = random_cdk_pks(3);
        let tstamp = TStamp::from_unix_timestamp(100000).unwrap();
        let signature = signatures_test::random_schnorr_signature();
        db.commitment_store(
            inputs.clone(),
            outputs.clone(),
            tstamp,
            random_wallet_key(),
            signature,
            [0u8; 32],
            SignatureOwner::Unsigned,
        )
        .await
        .unwrap();
        db.commitment_delete(signature).await.unwrap();
        assert!(!db.commitment_contains_inputs(&inputs).await.unwrap());
        assert!(!db.commitment_contains_outputs(&outputs).await.unwrap());
        db.commitment_store(
            inputs,
            outputs,
            tstamp,
            random_wallet_key(),
            signatures_test::random_schnorr_signature(),
            [0u8; 32],
            SignatureOwner::Unsigned,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn test_commitmentsrepo_clean_expired() {
        let db = init_memmap_db();
        commitmentsrepo_clean_expired(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_commitmentsrepo_clean_expired_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        commitmentsrepo_clean_expired(db).await;
    }
    async fn commitmentsrepo_clean_expired(db: impl Repository) {
        let past_inputs = random_cdk_pks(5);
        let past_outputs = random_cdk_pks(3);
        let future_inputs = random_cdk_pks(5);
        let future_outputs = random_cdk_pks(3);
        let past = TStamp::from_unix_timestamp(100000).unwrap();
        let future = TStamp::from_unix_timestamp(200000).unwrap();
        db.commitment_store(
            past_inputs.clone(),
            past_outputs.clone(),
            past,
            random_wallet_key(),
            signatures_test::random_schnorr_signature(),
            [0u8; 32],
            SignatureOwner::Unsigned,
        )
        .await
        .unwrap();
        db.commitment_store(
            future_inputs.clone(),
            future_outputs.clone(),
            future,
            random_wallet_key(),
            signatures_test::random_schnorr_signature(),
            [0u8; 32],
            SignatureOwner::Unsigned,
        )
        .await
        .unwrap();
        db.commitment_clean_expired(TStamp::from_unix_timestamp(150000).unwrap())
            .await
            .unwrap();
        assert!(!db.commitment_contains_inputs(&past_inputs).await.unwrap());
        assert!(!db.commitment_contains_outputs(&past_outputs).await.unwrap());
        assert!(db.commitment_contains_inputs(&future_inputs).await.unwrap());
        assert!(db
            .commitment_contains_outputs(&future_outputs)
            .await
            .unwrap());
    }

    /////////////////////////////////////////////////////////////////// ReservedYsRepository

    #[tokio::test]
    async fn test_reservedysrepo_contains() {
        let db = init_memmap_db();
        reservedysrepo_contains(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_reservedysrepo_contains_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        reservedysrepo_contains(db).await;
    }
    async fn reservedysrepo_contains(db: impl Repository) {
        let inputs = random_cdk_pks(5);
        let tstamp = TStamp::from_unix_timestamp(100000).unwrap();
        db.ys_store(inputs.clone(), tstamp).await.unwrap();
        let mut tester = random_cdk_pks(2);
        let result = db.ys_contains(&tester).await.unwrap();
        assert!(result.iter().all(|r| !r));
        tester.push(inputs[0]);
        let result = db.ys_contains(&tester).await.unwrap();
        assert!(result[0..2].iter().all(|r| !r));
        assert!(result[2]);
    }

    #[tokio::test]
    async fn test_reservedysrepo_clean_expired() {
        let db = init_memmap_db();
        reservedysrepo_clean_expired(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_reservedysrepo_clean_expired_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        reservedysrepo_clean_expired(db).await;
    }
    async fn reservedysrepo_clean_expired(db: impl Repository) {
        let inputs = random_cdk_pks(5);
        let past = TStamp::from_unix_timestamp(100000).unwrap();
        let future = TStamp::from_unix_timestamp(200000).unwrap();
        db.ys_store(inputs.clone(), past).await.unwrap();
        db.ys_clean_expired(TStamp::from_unix_timestamp(150000).unwrap())
            .await
            .unwrap();
        let result = db.ys_contains(&inputs).await.unwrap();
        assert!(result.iter().all(|r| !r));
        db.ys_store(inputs.clone(), future).await.unwrap();
        db.ys_clean_expired(TStamp::from_unix_timestamp(150000).unwrap())
            .await
            .unwrap();
        let result = db.ys_contains(&inputs).await.unwrap();
        assert!(result.iter().all(|r| *r));
    }

    #[tokio::test]
    async fn test_reservedysrepo_store_conflict() {
        let db = init_memmap_db();
        reservedysrepo_store_conflict(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_reservedysrepo_store_conflict_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        reservedysrepo_store_conflict(db).await;
    }
    async fn reservedysrepo_store_conflict(db: impl Repository) {
        let inputs = random_cdk_pks(2);
        let fresh_input = random_cdk_pks(1).pop().unwrap();
        let tstamp = TStamp::from_unix_timestamp(100000).unwrap();
        db.ys_store(inputs.clone(), tstamp).await.unwrap();
        let result = db.ys_store(vec![inputs[0], fresh_input], tstamp).await;
        assert!(matches!(result, Err(Error::Conflict(_))));
        let result = db
            .ys_contains(&[inputs[0], inputs[1], fresh_input])
            .await
            .unwrap();
        assert_eq!(result, vec![true, true, false]);
    }

    #[tokio::test]
    async fn test_reservedysrepo_store_duplicate_batch() {
        let db = init_memmap_db();
        reservedysrepo_store_duplicate_batch(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_reservedysrepo_store_duplicate_batch_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        reservedysrepo_store_duplicate_batch(db).await;
    }
    async fn reservedysrepo_store_duplicate_batch(db: impl Repository) {
        let input = random_cdk_pks(1).pop().unwrap();
        let tstamp = TStamp::from_unix_timestamp(100000).unwrap();
        let result = db.ys_store(vec![input, input], tstamp).await;
        assert!(matches!(result, Err(Error::Conflict(_))));
        let result = db.ys_contains(&[input]).await.unwrap();
        assert_eq!(result, vec![false]);
    }

    #[tokio::test]
    async fn test_reservedysrepo_store_after_clean_expired() {
        let db = init_memmap_db();
        reservedysrepo_store_after_clean_expired(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_reservedysrepo_store_after_clean_expired_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        reservedysrepo_store_after_clean_expired(db).await;
    }
    async fn reservedysrepo_store_after_clean_expired(db: impl Repository) {
        let input = random_cdk_pks(1).pop().unwrap();
        let past = TStamp::from_unix_timestamp(100000).unwrap();
        let future = TStamp::from_unix_timestamp(200000).unwrap();
        db.ys_store(vec![input], past).await.unwrap();
        let result = db.ys_store(vec![input], future).await;
        assert!(matches!(result, Err(Error::Conflict(_))));
        db.ys_clean_expired(TStamp::from_unix_timestamp(150000).unwrap())
            .await
            .unwrap();
        db.ys_store(vec![input], future).await.unwrap();
        let result = db.ys_contains(&[input]).await.unwrap();
        assert_eq!(result, vec![true]);
    }

    #[tokio::test]
    async fn test_reservedysrepo_release() {
        let db = init_memmap_db();
        reservedysrepo_release(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_reservedysrepo_release_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool);
        reservedysrepo_release(db).await;
    }
    async fn reservedysrepo_release(db: impl Repository) {
        let inputs = random_cdk_pks(2);
        let own = TStamp::from_unix_timestamp(100000).unwrap();
        let other = TStamp::from_unix_timestamp(200000).unwrap();
        db.ys_store(vec![inputs[0]], own).await.unwrap();
        db.ys_store(vec![inputs[1]], other).await.unwrap();
        db.ys_release(inputs.clone(), own).await.unwrap();
        let result = db.ys_contains(&inputs).await.unwrap();
        assert_eq!(result, vec![false, true]);
    }

    fn swap_finalization_fixture(
        amounts: &[cashu::Amount],
    ) -> (
        Vec<cashu::Proof>,
        Vec<cashu::BlindedMessage>,
        Vec<StoredSignature>,
        schnorr::Signature,
    ) {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, amounts);
        let blinds: Vec<cashu::BlindedMessage> =
            signatures_test::generate_blinds(keyset.id.into(), amounts)
                .into_iter()
                .map(|b| b.0)
                .map(cashu::BlindedMessage::from)
                .collect();
        let signatures = blinds
            .iter()
            .map(|b| {
                let signature = bcr_common::core::signature::sign_ecash(&keyset, b).unwrap();
                StoredSignature {
                    y: b.blinded_secret,
                    signature,
                }
            })
            .collect();
        let commitment = schnorr::Signature::from_slice(&[42u8; 64]).unwrap();
        (proofs, blinds, signatures, commitment)
    }

    async fn store_swap_commitment(
        db: &impl Repository,
        proofs: Vec<cashu::Proof>,
        blinds: Vec<cashu::BlindedMessage>,
        commitment: schnorr::Signature,
    ) {
        let ys = proofs.ys().unwrap();
        let bs = blinds.iter().map(|b| b.blinded_secret).collect();
        let kp = core::generate_random_keypair();
        db.commitment_store(
            ys,
            bs,
            time::OffsetDateTime::now_utc() + time::Duration::minutes(1),
            kp.public_key().into(),
            commitment,
            [0u8; 32],
            SignatureOwner::Unsigned,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn test_swap_finalize_is_atomic() {
        swap_finalize_is_atomic(init_memmap_db()).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_swap_finalize_is_atomic_sqlx(pool: ::sqlx::PgPool) {
        swap_finalize_is_atomic(sqlx::Repository::from_pool(pool)).await;
    }
    async fn swap_finalize_is_atomic(db: impl Repository) {
        let (proofs, blinds, stored_signatures, commitment) =
            swap_finalization_fixture(&[cashu::Amount::from(16_u64)]);
        store_swap_commitment(&db, proofs.clone(), blinds.clone(), commitment).await;
        db.swap_finalize(
            proofs.clone(),
            stored_signatures.clone(),
            vec![],
            commitment,
        )
        .await
        .unwrap();
        let result = db
            .proofs_contains(proofs.first().unwrap().y().unwrap())
            .await
            .unwrap();
        assert!(result.is_some());
        let result = db.signature_load(&blinds[0]).await.unwrap();
        let expected = Some(stored_signatures[0].signature.clone());
        assert_eq!(result, expected);
        let result = db.commitment_load(&commitment).await;
        assert!(matches!(result, Err(Error::ResourceNotFound(_))));
    }

    #[tokio::test]
    async fn test_swap_load_returns_finalized_swap() {
        swap_load_returns_finalized_swap(init_memmap_db()).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_swap_load_returns_finalized_swap_sqlx(pool: ::sqlx::PgPool) {
        swap_load_returns_finalized_swap(sqlx::Repository::from_pool(pool)).await;
    }
    async fn swap_load_returns_finalized_swap(db: impl Repository) {
        let (proofs, blinds, stored_signatures, commitment) =
            swap_finalization_fixture(&[cashu::Amount::from(16_u64)]);
        assert!(db.swap_load(&commitment).await.unwrap().is_none());
        store_swap_commitment(&db, proofs.clone(), blinds.clone(), commitment).await;
        assert!(db.swap_load(&commitment).await.unwrap().is_none());
        db.swap_finalize(proofs.clone(), stored_signatures, vec![], commitment)
            .await
            .unwrap();
        let swap = db.swap_load(&commitment).await.unwrap().unwrap();
        assert_eq!(swap.fp_digest, [0u8; 32]);
        assert_eq!(swap.signed, SignatureOwner::Unsigned);
        assert_eq!(swap.fees, Some(vec![]));
        assert_eq!(swap.outputs.len(), blinds.len());
        assert_eq!(swap.inputs.len(), proofs.len());
        assert!(blinds
            .iter()
            .all(|b| swap.outputs.contains(&b.blinded_secret)));
    }

    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_migrate_legacy_swaps_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::Repository::from_pool(pool.clone());
        let (proofs, blinds, stored_signatures, commitment) =
            swap_finalization_fixture(&[cashu::Amount::from(16_u64)]);
        store_swap_commitment(&db, proofs.clone(), blinds.clone(), commitment).await;
        db.swap_finalize(proofs, stored_signatures, vec![], commitment)
            .await
            .unwrap();
        let expected = db.swap_load(&commitment).await.unwrap().unwrap();
        // strip the version envelope: the shape core-service writes
        ::sqlx::query("UPDATE core_swaps SET blob = blob->'data'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(db.swap_load(&commitment).await.is_err());

        assert_eq!(db.migrate_legacy_swaps().await.unwrap(), 1);
        assert_eq!(db.migrate_legacy_swaps().await.unwrap(), 0);
        let swap = db.swap_load(&commitment).await.unwrap().unwrap();
        assert_eq!(swap.inputs, expected.inputs);
        assert_eq!(swap.outputs, expected.outputs);
        assert_eq!(swap.expiration, expected.expiration);
        assert_eq!(swap.fp_digest, expected.fp_digest);
        assert_eq!(swap.signed, expected.signed);
    }

    #[tokio::test]
    async fn test_swap_finalize_rolls_back_on_spent_proof() {
        swap_finalize_rolls_back_on_spent_proof(init_memmap_db()).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_swap_finalize_rolls_back_on_spent_proof_sqlx(pool: ::sqlx::PgPool) {
        swap_finalize_rolls_back_on_spent_proof(sqlx::Repository::from_pool(pool)).await;
    }
    async fn swap_finalize_rolls_back_on_spent_proof(db: impl Repository) {
        let (proofs, blinds, stored_signatures, commitment) =
            swap_finalization_fixture(&[cashu::Amount::from(16_u64)]);
        store_swap_commitment(&db, proofs.clone(), blinds.clone(), commitment).await;
        db.proofs_insert(proofs.clone()).await.unwrap();
        let result = db
            .swap_finalize(
                proofs.clone(),
                stored_signatures.clone(),
                vec![],
                commitment,
            )
            .await;
        assert!(result.is_err());
        let result = db.signature_load(&blinds[0]).await.unwrap();
        assert_eq!(result, None);
        let result = db.commitment_load(&commitment).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_swap_finalize_rolls_back_on_existing_signature() {
        swap_finalize_rolls_back_on_existing_signature(init_memmap_db()).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_swap_finalize_rolls_back_on_existing_signature_sqlx(pool: ::sqlx::PgPool) {
        swap_finalize_rolls_back_on_existing_signature(sqlx::Repository::from_pool(pool)).await;
    }
    async fn swap_finalize_rolls_back_on_existing_signature(db: impl Repository) {
        let (proofs, blinds, stored_signatures, commitment) =
            swap_finalization_fixture(&[cashu::Amount::from(16_u64)]);
        store_swap_commitment(&db, proofs.clone(), blinds.clone(), commitment).await;
        db.signatures_store(vec![stored_signatures[0].clone()])
            .await
            .unwrap();
        let result = db
            .swap_finalize(proofs.clone(), stored_signatures, vec![], commitment)
            .await;
        assert!(result.is_err());
        let result = db.proofs_contains(proofs[0].y().unwrap()).await.unwrap();
        assert!(result.is_none());
        let result = db.commitment_load(&commitment).await;
        assert!(result.is_ok());
    }

    //////////////////////////////////////////////////////////////////// vault::Repository
    fn init_inmemory_vault_db() -> impl vault::Repository {
        inmemory::VaultMap::default()
    }

    fn generate_test_proofs(n: usize) -> Vec<cashu::Proof> {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let amounts = vec![cashu::Amount::from(8u64); n];
        core_tests::generate_random_ecash_proofs(&keyset, &amounts)
    }

    #[tokio::test]
    async fn test_vault_store_load_proofs() {
        let db = init_inmemory_vault_db();
        vault_store_load_proofs(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_vault_store_load_proofs_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::DBVault::from_pool(pool);
        vault_store_load_proofs(db).await;
    }
    async fn vault_store_load_proofs(db: impl vault::Repository) {
        let proofs = generate_test_proofs(3);
        let ys: Vec<cashu::PublicKey> = proofs.iter().map(|p| p.y().unwrap()).collect();
        db.store_proofs(proofs.clone()).await.unwrap();
        let loaded = db.load_proofs(vec![]).await.unwrap();
        assert!(loaded.is_empty());
        let loaded = db.load_proofs(ys).await.unwrap();
        assert_eq!(loaded.len(), 3);
        for proof in &proofs {
            assert!(loaded.contains(proof));
        }
    }

    #[tokio::test]
    async fn test_vault_load_proofs_partial() {
        let db = init_inmemory_vault_db();
        vault_load_proofs_partial(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_vault_load_proofs_partial_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::DBVault::from_pool(pool);
        vault_load_proofs_partial(db).await;
    }
    async fn vault_load_proofs_partial(db: impl vault::Repository) {
        let proofs = generate_test_proofs(3);
        let ys: Vec<cashu::PublicKey> = proofs.iter().map(|p| p.y().unwrap()).collect();
        db.store_proofs(proofs.clone()).await.unwrap();
        let mut all_ys = ys.clone();
        let extra_y = cashu::PublicKey::from(core::generate_random_keypair().public_key());
        all_ys.push(extra_y);
        let loaded = db.load_proofs(all_ys).await.unwrap();
        assert_eq!(loaded.len(), 3);
    }

    #[tokio::test]
    async fn test_vault_list_ys() {
        let db = init_inmemory_vault_db();
        vault_list_ys(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_vault_list_ys_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::DBVault::from_pool(pool);
        vault_list_ys(db).await;
    }
    async fn vault_list_ys(db: impl vault::Repository) {
        let ys = db.list_ys().await.unwrap();
        assert!(ys.is_empty());
        let proofs = generate_test_proofs(2);
        db.store_proofs(proofs.clone()).await.unwrap();
        let ys = db.list_ys().await.unwrap();
        assert_eq!(ys.len(), 2);
        for proof in &proofs {
            assert!(ys.contains(&proof.y().unwrap()));
        }
    }

    #[tokio::test]
    async fn test_vault_delete_proofs() {
        let db = init_inmemory_vault_db();
        vault_delete_proofs(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_vault_delete_proofs_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::DBVault::from_pool(pool);
        vault_delete_proofs(db).await;
    }
    async fn vault_delete_proofs(db: impl vault::Repository) {
        let proofs = generate_test_proofs(3);
        let ys: Vec<cashu::PublicKey> = proofs.iter().map(|p| p.y().unwrap()).collect();
        db.store_proofs(proofs.clone()).await.unwrap();
        let to_delete = &ys[..2];
        db.delete_proofs(to_delete).await.unwrap();
        let remaining_ys = db.list_ys().await.unwrap();
        assert_eq!(remaining_ys.len(), 1);
        assert!(remaining_ys.contains(&ys[2]));
    }

    //////////////////////////////////////////////////////////////////// ebill::Repository
    fn init_inmemory_ebill_db() -> impl ebill::Repository {
        inmemory::EbillMintOpMap::default()
    }

    #[tokio::test]
    async fn test_ebill_mint_store() {
        let db = init_inmemory_ebill_db();
        ebill_mint_store(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_ebill_mint_store_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::DBEbill::from_pool(pool);
        ebill_mint_store(db).await;
    }
    async fn ebill_mint_store(db: impl ebill::Repository) {
        let keys = core_tests::generate_random_ecash_keyset();
        let kid = keys.0.id;
        let kp = core::generate_random_keypair();
        let op = ebill::MintOperation {
            uid: Uuid::new_v4(),
            kid: kid.into(),
            pub_key: kp.public_key().into(),
            target: 0,
            minted: 0,
            bill_id: bcr_common::core_tests::random_bill_id(),
            fee: 0,
        };
        db.mint_store(op).await.unwrap();
    }

    #[tokio::test]
    async fn test_ebill_mint_store_twice() {
        let db = init_inmemory_ebill_db();
        ebill_mint_store_twice(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_ebill_mint_store_twice_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::DBEbill::from_pool(pool);
        ebill_mint_store_twice(db).await;
    }
    async fn ebill_mint_store_twice(db: impl ebill::Repository) {
        let keys = core_tests::generate_random_ecash_keyset();
        let kid = keys.0.id;
        let kp = core::generate_random_keypair();
        let op = ebill::MintOperation {
            uid: Uuid::new_v4(),
            kid: kid.into(),
            pub_key: kp.public_key().into(),
            target: 0,
            minted: 0,
            bill_id: bcr_common::core_tests::random_bill_id(),
            fee: 0,
        };
        db.mint_store(op.clone()).await.unwrap();
        let res = db.mint_store(op).await;
        assert!(matches!(res, Err(Error::Conflict(_))));
    }

    #[tokio::test]
    async fn test_ebill_mint_store_bill_conflict() {
        let db = init_inmemory_ebill_db();
        ebill_mint_store_bill_conflict(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_ebill_mint_store_bill_conflict_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::DBEbill::from_pool(pool);
        ebill_mint_store_bill_conflict(db).await;
    }
    async fn ebill_mint_store_bill_conflict(db: impl ebill::Repository) {
        let keys = core_tests::generate_random_ecash_keyset();
        let kid = keys.0.id;
        let kp = core::generate_random_keypair();
        let op = ebill::MintOperation {
            uid: Uuid::new_v4(),
            kid: kid.into(),
            pub_key: kp.public_key().into(),
            target: 64,
            minted: 0,
            bill_id: bcr_common::core_tests::random_bill_id(),
            fee: 0,
        };
        db.mint_store(op.clone()).await.unwrap();
        let other = ebill::MintOperation {
            uid: Uuid::new_v4(),
            ..op
        };
        let res = db.mint_store(other).await;
        assert!(matches!(res, Err(Error::Conflict(_))));
    }

    #[tokio::test]
    async fn test_ebill_mint_lookup_by_bill() {
        let db = init_inmemory_ebill_db();
        ebill_mint_lookup_by_bill(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_ebill_mint_lookup_by_bill_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::DBEbill::from_pool(pool);
        ebill_mint_lookup_by_bill(db).await;
    }
    async fn ebill_mint_lookup_by_bill(db: impl ebill::Repository) {
        let keys = core_tests::generate_random_ecash_keyset();
        let kid = keys.0.id;
        let kp = core::generate_random_keypair();
        let op = ebill::MintOperation {
            uid: Uuid::new_v4(),
            kid: kid.into(),
            pub_key: kp.public_key().into(),
            target: 64,
            minted: 0,
            bill_id: bcr_common::core_tests::random_bill_id(),
            fee: 0,
        };
        let absent = db.mint_lookup_by_bill(op.bill_id.clone()).await.unwrap();
        assert!(absent.is_none());
        db.mint_store(op.clone()).await.unwrap();
        let found = db.mint_lookup_by_bill(op.bill_id.clone()).await.unwrap();
        assert_eq!(found, Some(op));
        let other = db
            .mint_lookup_by_bill(bcr_common::core_tests::random_bill_id())
            .await
            .unwrap();
        assert!(other.is_none());
    }

    #[tokio::test]
    async fn test_ebill_mint_load() {
        let db = init_inmemory_ebill_db();
        ebill_mint_load(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_ebill_mint_load_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::DBEbill::from_pool(pool);
        ebill_mint_load(db).await;
    }
    async fn ebill_mint_load(db: impl ebill::Repository) {
        let keys = core_tests::generate_random_ecash_keyset();
        let kid = keys.0.id;
        let kp = core::generate_random_keypair();
        let op = ebill::MintOperation {
            uid: Uuid::new_v4(),
            kid: kid.into(),
            pub_key: kp.public_key().into(),
            target: 0,
            minted: 0,
            bill_id: bcr_common::core_tests::random_bill_id(),
            fee: 0,
        };
        db.mint_store(op.clone()).await.unwrap();
        let res = db.mint_load(op.uid).await.unwrap();
        assert_eq!(res.kid, kid.into());
        assert_eq!(res.pub_key, kp.public_key().into());
    }

    #[tokio::test]
    async fn test_ebill_mint_update_field() {
        let db = init_inmemory_ebill_db();
        ebill_mint_update_field(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_ebill_mint_update_field_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::DBEbill::from_pool(pool);
        ebill_mint_update_field(db).await;
    }
    async fn ebill_mint_update_field(db: impl ebill::Repository) {
        let keys = core_tests::generate_random_ecash_keyset();
        let kid = keys.0.id;
        let kp = core::generate_random_keypair();
        let op = ebill::MintOperation {
            uid: Uuid::new_v4(),
            kid: kid.into(),
            pub_key: kp.public_key().into(),
            target: 0,
            minted: 0,
            bill_id: bcr_common::core_tests::random_bill_id(),
            fee: 0,
        };
        db.mint_store(op.clone()).await.unwrap();
        db.mint_update_field(op.uid, 0, 100u64).await.unwrap();
        let res = db.mint_load(op.uid).await.unwrap();
        assert_eq!(res.kid, kid.into());
        assert_eq!(res.minted, 100u64);
    }

    #[tokio::test]
    async fn test_ebill_mint_list() {
        let db = init_inmemory_ebill_db();
        ebill_mint_list(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_ebill_mint_list_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::DBEbill::from_pool(pool);
        ebill_mint_list(db).await;
    }
    async fn ebill_mint_list(db: impl ebill::Repository) {
        let keys = core_tests::generate_random_ecash_keyset();
        let kid = keys.0.id;
        let kp = core::generate_random_keypair();
        let op1 = ebill::MintOperation {
            uid: Uuid::new_v4(),
            kid: kid.into(),
            pub_key: kp.public_key().into(),
            target: 0,
            minted: 0,
            bill_id: bcr_common::core_tests::random_bill_id(),
            fee: 0,
        };
        db.mint_store(op1.clone()).await.unwrap();
        let op2 = ebill::MintOperation {
            uid: Uuid::new_v4(),
            kid: kid.into(),
            pub_key: kp.public_key().into(),
            target: 0,
            minted: 0,
            bill_id: bcr_common::core_tests::random_bill_id(),
            fee: 0,
        };
        db.mint_store(op2.clone()).await.unwrap();
        let res = db.mint_list(kid.into()).await.unwrap();
        assert_eq!(res.len(), 2);
        let rids: Vec<_> = res.iter().map(|op| op.uid).collect();
        assert!(rids.contains(&op1.uid));
        assert!(rids.contains(&op2.uid));
    }

    //////////////////////////////////////////////////////////////////// onchain::Repository
    fn init_inmemory_onchain_db() -> impl onchain::Repository {
        inmemory::OnChainMap::default()
    }

    #[tokio::test]
    async fn test_onchain_update_mintop_status() {
        let db = init_inmemory_onchain_db();
        onchain_update_mintop_status(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_onchain_update_mintop_status_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::DBOnChain::from_pool(pool);
        onchain_update_mintop_status(db).await;
    }
    async fn onchain_update_mintop_status(db: impl onchain::Repository) {
        let keys = core_tests::generate_random_ecash_keyset();
        let kid = keys.0.id;
        let amounts = vec![cashu::Amount::from(100u64)];
        let blinds = signatures_test::generate_blinds(kid.into(), &amounts)
            .into_iter()
            .map(|(blind, _, _)| blind)
            .map(cashu::BlindedMessage::from)
            .collect();
        let op = onchain::MintOperation {
            qid: Uuid::new_v4(),
            kid: kid.into(),
            target: bitcoin::Amount::ZERO,
            recipient: bitcoin::Address::from_str("n28b7b8HZcrBqeabbjwGRbo8q9JLcusYFC").unwrap(),
            expiry: time::OffsetDateTime::now_utc() + time::Duration::hours(1),
            status: onchain::MintStatus::Pending { blinds },
        };
        db.store_mintop(op.clone()).await.unwrap();
        let mut signatures = core_tests::generate_ecash_signatures(&keys.1, &amounts);
        signatures[0].dleq = Some(cashu::BlindSignatureDleq {
            e: cashu::SecretKey::generate(),
            s: cashu::SecretKey::generate(),
        });
        let status = onchain::MintStatus::Paid {
            signatures: signatures.clone(),
        };
        db.update_mintop_status(op.qid, status).await.unwrap();
        let res = db.load_mintop(op.qid).await.unwrap();
        let onchain::MintStatus::Paid { signatures: loaded } = res.status else {
            panic!("expected Paid status");
        };
        assert_eq!(loaded, signatures);
    }

    #[tokio::test]
    async fn test_onchain_list_pending_mintops() {
        let db = init_inmemory_onchain_db();
        onchain_list_pending_mintops(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_onchain_list_pending_mintops_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::DBOnChain::from_pool(pool);
        onchain_list_pending_mintops(db).await;
    }
    async fn onchain_list_pending_mintops(db: impl onchain::Repository) {
        let keys = core_tests::generate_random_ecash_keyset();
        let kid = keys.0.id;
        let amounts = vec![cashu::Amount::from(100u64)];
        let now = time::OffsetDateTime::now_utc();
        let blinds = signatures_test::generate_blinds(kid.into(), &amounts)
            .into_iter()
            .map(|(blind, _, _)| blind)
            .map(cashu::BlindedMessage::from)
            .collect();
        let op = onchain::MintOperation {
            qid: Uuid::new_v4(),
            kid: kid.into(),
            target: bitcoin::Amount::ZERO,
            recipient: bitcoin::Address::from_str("n28b7b8HZcrBqeabbjwGRbo8q9JLcusYFC").unwrap(),
            expiry: now + time::Duration::hours(1),
            status: onchain::MintStatus::Pending { blinds },
        };
        db.store_mintop(op.clone()).await.unwrap();
        let pending = db.list_pending_mintops(now).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0], op.qid);
    }

    #[tokio::test]
    async fn test_onchain_list_pending_meltops_roundtrip() {
        let db = init_inmemory_onchain_db();
        onchain_list_pending_meltops_roundtrip(db).await;
    }
    #[::sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires DATABASE_URL with CREATEDB permission"]
    async fn test_onchain_list_pending_meltops_roundtrip_sqlx(pool: ::sqlx::PgPool) {
        let db = sqlx::DBOnChain::from_pool(pool);
        onchain_list_pending_meltops_roundtrip(db).await;
    }
    async fn onchain_list_pending_meltops_roundtrip(db: impl onchain::Repository) {
        let qid = Uuid::new_v4();
        let input_ys = vec![
            cashu::PublicKey::from(core::generate_random_keypair().public_key()),
            cashu::PublicKey::from(core::generate_random_keypair().public_key()),
        ];
        let wallet_key = cashu::PublicKey::from(core::generate_random_keypair().public_key());
        let commitment = signatures_test::random_schnorr_signature();
        let now = time::OffsetDateTime::now_utc();
        let meltop = onchain::MeltOperation {
            qid,
            target: bitcoin::Amount::from_sat(1000),
            available: 2000,
            fees: 10,
            address: String::from("n28b7b8HZcrBqeabbjwGRbo8q9JLcusYFC"),
            wallet_key,
            commitment,
            expiry: now + time::Duration::hours(1),
            fp_digest: [7u8; 32],
            input_ys,
            status: onchain::MeltStatus::Pending,
        };
        db.store_meltop(meltop, now).await.unwrap();
        let pending = db.list_pending_meltops(now).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0], qid);
        let loaded = db.load_meltop(qid).await.unwrap();
        assert_eq!(loaded.fp_digest, [7u8; 32]);
    }
}
