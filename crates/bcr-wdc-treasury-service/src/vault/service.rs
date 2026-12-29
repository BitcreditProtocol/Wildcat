// ----- standard library imports
use std::collections::{HashMap, HashSet};
// ----- extra library imports
use bcr_common::{
    cashu::{self, ProofsMethods},
    client::admin::treasury::SUError,
    core::{
        maturity::is_matured, mint::issued, signature::unblind_ecash_signature,
        swap::wallet as swap_wallet, NodeId,
    },
    ecash,
};
use bcr_wdc_utils::keys as keys_utils;
// ----- local imports
use crate::{
    error::{Error, Result},
    vault::{Balance, Repository, WildcatClient},
    TStamp,
};

// ----- end imports

/// the vault merges only while it holds more unspent proofs than this, and never sends more than
/// this many inputs in one swap, so the swap request stays small enough for the client
const MERGE_THRESHOLD: usize = 32;

pub struct Service {
    pub repo: Box<dyn Repository>,
    pub wdc_cl: Box<dyn WildcatClient>,
    pub my_url: cashu::MintUrl,
    pub mint_id: NodeId,
    /// serializes token generation, so two concurrent merges never swap the same proofs
    pub mergelock: tokio::sync::Mutex<()>,
}

impl Service {
    /// drops the spent proofs and returns the ys of the others: the unspent ones and the
    /// ones in any other state (e.g. reserved by a pending swap)
    async fn clean_local(&self) -> Result<(Vec<cashu::PublicKey>, Vec<cashu::PublicKey>)> {
        let ys = self.repo.list_ys().await?;
        let states = self.wdc_cl.check_spent(ys).await?;
        let (spent, unspent): (Vec<_>, Vec<_>) = states
            .into_iter()
            .partition(|s| matches!(s.state, cashu::State::Spent));
        let spent_ys: Vec<_> = spent.into_iter().map(|s| s.y).collect();
        self.repo.delete_proofs(&spent_ys).await?;
        let (unspent, others): (Vec<_>, Vec<_>) = unspent
            .into_iter()
            .partition(|s| matches!(s.state, cashu::State::Unspent));
        let unspent_ys: Vec<_> = unspent.into_iter().map(|s| s.y).collect();
        let other_ys: Vec<_> = others.into_iter().map(|s| s.y).collect();
        Ok((unspent_ys, other_ys))
    }

    pub async fn store_proofs(&self, proofs: Vec<cashu::Proof>) -> Result<()> {
        let ys = proofs.ys()?;
        let states = self.wdc_cl.check_spent(ys).await?;
        let filtered: Vec<cashu::Proof> = proofs
            .into_iter()
            .zip(states)
            .filter_map(|(p, s)| {
                if matches!(s.state, cashu::State::Spent) {
                    None
                } else {
                    Some(p)
                }
            })
            .collect();
        self.repo.store_proofs(filtered).await?;
        Ok(())
    }

    /// the stored proofs among `ys` that are in `unit`, and the infos of their keysets
    async fn load_unit(
        &self,
        ys: Vec<cashu::PublicKey>,
        unit: ecash::CurrencyUnit,
    ) -> Result<(Vec<cashu::Proof>, HashMap<cashu::Id, ecash::KeySetInfo>)> {
        let mut proofs = self.repo.load_proofs(ys).await?;
        let kids: HashSet<cashu::Id> = proofs.iter().map(|p| p.keyset_id).collect();
        let mut kinfos = HashMap::with_capacity(kids.len());
        for kid in kids {
            let kinfo = self.wdc_cl.keyset_info(kid).await?;
            if kinfo.unit == unit {
                kinfos.insert(kid, kinfo);
            }
        }
        proofs.retain(|p| kinfos.contains_key(&p.keyset_id));
        Ok((proofs, kinfos))
    }

    /// while the vault holds more than `MERGE_THRESHOLD` unspent proofs, swaps the
    /// `MERGE_THRESHOLD` smallest ones into fewer, larger ones and replaces them in the vault.
    /// Stops as soon as the smallest proofs cannot be reduced.
    /// Returns the unspent proofs afterwards. The swap fee core charges reaches the vault
    /// through `store_proofs`, it is not among them
    async fn merge(
        &self,
        _locked: &tokio::sync::MutexGuard<'_, ()>,
        unspent_ys: Vec<cashu::PublicKey>,
        unit: ecash::CurrencyUnit,
        now: TStamp,
    ) -> Result<Vec<cashu::Proof>> {
        let (unspent, kinfos) = self.load_unit(unspent_ys, unit).await?;
        // the beta attestation needs the DLEQ proof, proofs stored without it cannot be swapped
        let (mut swappable, kept): (Vec<cashu::Proof>, Vec<cashu::Proof>) =
            unspent.into_iter().partition(|p| p.dleq.is_some());
        if swappable.len() <= MERGE_THRESHOLD {
            swappable.extend(kept);
            return Ok(swappable);
        }
        let kids: HashSet<cashu::Id> = swappable.iter().map(|p| p.keyset_id).collect();
        let mut keysets = HashMap::with_capacity(kids.len());
        for kid in kids {
            keysets.insert(kid, self.wdc_cl.keys(kid).await?);
        }
        while swappable.len() > MERGE_THRESHOLD {
            // smallest proofs first, grouped by keyset: merged ones move towards the back and
            // leave room for the small proofs of the other keysets
            swappable.sort_by_key(|p| (p.amount, p.keyset_id));
            let rest = swappable.split_off(MERGE_THRESHOLD);
            let chunk = std::mem::replace(&mut swappable, rest);
            let plan = swap_wallet::prepare_swap(&chunk, &kinfos)?;
            let secrets = premint(plan, &keysets)?;
            if secrets.len() >= chunk.len() {
                // the smallest proofs cannot be reduced, the bigger ones even less so
                swappable.extend(chunk);
                break;
            }
            tracing::info!(
                "vault merging {} proofs into {}",
                chunk.len(),
                secrets.len()
            );
            let merged = self.swap(chunk, secrets, &keysets, now).await?;
            swappable.extend(merged);
        }
        swappable.extend(kept);
        Ok(swappable)
    }

    async fn swap(
        &self,
        inputs: Vec<cashu::Proof>,
        secrets: Vec<cashu::PreMint>,
        keysets: &HashMap<cashu::Id, ecash::KeySet>,
        now: TStamp,
    ) -> Result<Vec<cashu::Proof>> {
        let input_ys = inputs.ys()?;
        let outputs = secrets.iter().map(|s| s.blinded_message.clone()).collect();
        let signatures = self.wdc_cl.swap(inputs, outputs, now).await?;
        let mut swapped = Vec::with_capacity(signatures.len());
        for (signature, premint) in signatures.into_iter().zip(secrets) {
            let amount = signature.amount;
            let keyset = keysets
                .get(&signature.keyset_id)
                .expect("output keysets come from inputs");
            match unblind_ecash_signature(keyset, premint, signature) {
                Ok(proof) => swapped.push(proof),
                Err(e) => tracing::error!("vault swap unblind failed, lost {amount}: {e}"),
            }
        }
        self.repo.store_proofs(swapped.clone()).await?;
        self.repo.delete_proofs(&input_ys).await?;
        Ok(swapped)
    }

    pub async fn balance(&self, now: TStamp) -> Result<Balance> {
        let (unspent_ys, reserved_ys) = self.clean_local().await?;
        let unspent = self.repo.load_proofs(unspent_ys).await?;
        let reserved = self.repo.load_proofs(reserved_ys).await?;
        let kids: HashSet<_> = unspent
            .iter()
            .chain(&reserved)
            .map(|p| p.keyset_id)
            .collect();
        let now = now.unix_timestamp().max(0) as u64;
        let mut debit_kids = HashSet::new();
        for kid in kids {
            if is_matured(self.wdc_cl.keyset_info(kid).await?.final_expiry, now) {
                debit_kids.insert(kid);
            }
        }
        let mut balance = Balance::default();
        for proof in &unspent {
            if debit_kids.contains(&proof.keyset_id) {
                balance.debit += proof.amount;
            } else {
                balance.credit += proof.amount;
            }
        }
        for proof in &reserved {
            if debit_kids.contains(&proof.keyset_id) {
                balance.debit_reserved += proof.amount;
            } else {
                balance.credit += proof.amount;
            }
        }
        Ok(balance)
    }

    pub async fn remove_proofs(&self, proofs: &[cashu::Proof]) -> Result<()> {
        let mut ys = Vec::with_capacity(proofs.len());
        for proof in proofs {
            ys.push(proof.y()?);
        }
        self.repo.delete_proofs(&ys).await
    }

    pub async fn reserve_debit(
        &self,
        amount: cashu::Amount,
        now: TStamp,
        deadline: TStamp,
    ) -> Result<Vec<cashu::Proof>> {
        let locked = self.mergelock.lock().await;
        let (unspent_ys, _) = self.clean_local().await?;
        let mut debit = self
            .merge(&locked, unspent_ys, ecash::DEFAULT_CURRENCY_UNIT, now)
            .await?;
        let mut kinfos = HashMap::new();
        let mut keysets = HashMap::new();
        for kid in debit.iter().map(|p| p.keyset_id).collect::<HashSet<_>>() {
            kinfos.insert(kid, self.wdc_cl.keyset_info(kid).await?);
            keysets.insert(kid, self.wdc_cl.keys(kid).await?);
        }
        let unix_now = now.unix_timestamp().max(0) as u64;
        debit.retain(|p| {
            let kinfo = &kinfos[&p.keyset_id];
            p.dleq.is_some()
                && kinfo.unit == ecash::DEFAULT_CURRENCY_UNIT
                && is_matured(kinfo.final_expiry, unix_now)
        });
        debit.sort_by_key(|p| p.amount);
        let mut picked = pick(&debit, amount);
        if total(&picked) != amount {
            let plan =
                swap_wallet::prepare_melt(&debit, &kinfos, amount, now).map_err(|e| match e {
                    swap_wallet::Error::InsufficientBalance(held, needed) => {
                        tracing::warn!("treasury holds {held} in debit, needs {needed}");
                        Error::ServiceUnavailable(SUError::MeltOpSuspended(String::from(
                            "insufficient treasury debit, try again later",
                        )))
                    }
                    e => e.into(),
                })?;
            let inputs: Vec<cashu::Proof> = match plan {
                swap_wallet::PaymentPlan::Ready { inputs } => inputs,
                swap_wallet::PaymentPlan::NeedSwap { inputs, .. } => inputs,
            }
            .into_iter()
            .cloned()
            .collect();
            let mut missing = amount;
            let mut outputs = Vec::new();
            for (kid, available) in swap_wallet::prepare_swap(&inputs, &kinfos)? {
                let target = available.min(missing);
                missing -= target;
                outputs.push((kid, target));
                outputs.push((kid, available - target));
            }
            let secrets = premint(outputs, &keysets)?;
            let swapped = self.swap(inputs, secrets, &keysets, now).await?;
            picked = pick(&swapped, amount);
            if total(&picked) != amount {
                return Err(Error::Internal(format!(
                    "vault swap did not yield {amount} in debit"
                )));
            }
        }
        self.wdc_cl.reserve(picked.ys()?, deadline).await?;
        Ok(picked)
    }

    /// a token holds a single unit: the fees collected in any other unit stay in the vault
    pub async fn generate_token(
        &self,
        unit: ecash::CurrencyUnit,
        now: TStamp,
    ) -> Result<bcr_common::wallet::Token> {
        let locked = self.mergelock.lock().await;
        let (unspent_ys, other_ys) = self.clean_local().await?;
        // core refuses to swap proofs that are not unspent, so only those are merged
        let mut c_proofs = self.merge(&locked, unspent_ys, unit, now).await?;
        if !other_ys.is_empty() {
            c_proofs.extend(self.load_unit(other_ys, unit).await?.0);
        }
        let proofs: Vec<_> = c_proofs
            .into_iter()
            .map(bcr_common::ecash::Proof::try_from)
            .collect::<std::result::Result<_, _>>()?;
        let memo = format!("Treasury token generated at {now}");
        let token =
            bcr_common::wallet::BitcrTokenV5::new(self.mint_id.clone(), unit.into(), proofs)
                .with_mint_url(self.my_url.to_string())
                .with_memo(memo);
        Ok(token.into())
    }
}

fn premint(
    plan: impl IntoIterator<Item = (cashu::Id, cashu::Amount)>,
    keysets: &HashMap<cashu::Id, ecash::KeySet>,
) -> Result<Vec<cashu::PreMint>> {
    let mut secrets = Vec::new();
    for (kid, amount) in plan {
        let keyset = keysets.get(&kid).expect("plan keysets come from inputs");
        let premint = cashu::PreMintSecrets::random(
            kid,
            amount,
            &cashu::amount::SplitTarget::None,
            &keys_utils::to_fee_and_amounts(keyset),
        )?;
        secrets.extend(premint.secrets);
    }
    Ok(secrets)
}

fn pick(proofs: &[cashu::Proof], amount: cashu::Amount) -> Vec<cashu::Proof> {
    issued(proofs, |p| p.amount.to_u64(), amount.to_u64())
        .into_iter()
        .cloned()
        .collect()
}

fn total(proofs: &[cashu::Proof]) -> cashu::Amount {
    proofs
        .iter()
        .fold(cashu::Amount::ZERO, |total, p| total + p.amount)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        persistence::inmemory::VaultMap,
        vault::{MockRepository, MockWildcatClient},
    };
    use bcr_common::{core, core_tests, ecash, wallet::Token};
    use std::str::FromStr;

    fn unspent_states(ys: Vec<cashu::PublicKey>) -> Result<Vec<cashu::ProofState>> {
        Ok(ys
            .into_iter()
            .map(|y| cashu::ProofState {
                y,
                state: cashu::State::Unspent,
                witness: None,
            })
            .collect())
    }

    /// proofs as the mint issues them, carrying their DLEQ proof
    fn issue_proofs(keyset: &ecash::MintKeySet, amounts: &[u64]) -> Vec<cashu::Proof> {
        let kid = cashu::Id::from(keyset.id);
        let pub_keyset = core::keys::to_keyset(keyset, None);
        amounts
            .iter()
            .map(|amount| {
                let premint = cashu::PreMintSecrets::random(
                    kid,
                    cashu::Amount::from(*amount),
                    &cashu::amount::SplitTarget::None,
                    &keys_utils::to_fee_and_amounts(&pub_keyset),
                )
                .unwrap();
                let secret = premint.secrets.into_iter().next().unwrap();
                let signature =
                    core::signature::sign_ecash(keyset, &secret.blinded_message).unwrap();
                unblind_ecash_signature(&pub_keyset, secret, signature).unwrap()
            })
            .collect()
    }

    /// a mint that knows `keyset`, signs whatever the `swaps` swaps ask for and reports `reserved`
    /// as reserved, every other proof as unspent
    fn signing_wdc_cl(
        keyset_info: ecash::MintKeySetInfo,
        keyset: ecash::MintKeySet,
        swaps: usize,
        reserved: Vec<cashu::PublicKey>,
    ) -> MockWildcatClient {
        multi_signing_wdc_cl(vec![(keyset_info, keyset)], swaps, reserved, |_| {})
    }

    /// as `signing_wdc_cl`, for several keysets; `check_inputs` inspects the inputs of each swap
    fn multi_signing_wdc_cl(
        keysets: Vec<(ecash::MintKeySetInfo, ecash::MintKeySet)>,
        swaps: usize,
        reserved: Vec<cashu::PublicKey>,
        check_inputs: impl Fn(&[cashu::Proof]) + Send + 'static,
    ) -> MockWildcatClient {
        let infos: HashMap<cashu::Id, ecash::MintKeySetInfo> = keysets
            .iter()
            .map(|(info, keyset)| (cashu::Id::from(keyset.id), info.clone()))
            .collect();
        let keysets: HashMap<cashu::Id, ecash::MintKeySet> = keysets
            .into_iter()
            .map(|(_, keyset)| (cashu::Id::from(keyset.id), keyset))
            .collect();
        let pub_keysets: HashMap<cashu::Id, ecash::KeySet> = keysets
            .iter()
            .map(|(kid, keyset)| (*kid, core::keys::to_keyset(keyset, None)))
            .collect();
        let mut wdc_cl = MockWildcatClient::new();
        wdc_cl.expect_check_spent().returning(move |ys| {
            let mut states = unspent_states(ys)?;
            for state in states.iter_mut().filter(|s| reserved.contains(&s.y)) {
                state.state = cashu::State::Reserved;
            }
            Ok(states)
        });
        wdc_cl
            .expect_keyset_info()
            .returning(move |kid| Ok(ecash::KeySetInfo::from(infos[&kid].clone())));
        wdc_cl
            .expect_keys()
            .returning(move |kid| Ok(pub_keysets[&kid].clone()));
        wdc_cl
            .expect_swap()
            .times(swaps)
            .returning(move |inputs, outputs, _| {
                // the beta attestation inside the swap needs the DLEQ proofs
                assert!(inputs.iter().all(|p| p.dleq.is_some()));
                assert!(inputs.len() <= MERGE_THRESHOLD, "swap request too large");
                check_inputs(&inputs);
                Ok(outputs
                    .iter()
                    .map(|blind| {
                        core::signature::sign_ecash(&keysets[&blind.keyset_id], blind).unwrap()
                    })
                    .collect())
            });
        wdc_cl
    }

    fn vault_service(repo: VaultMap, wdc_cl: MockWildcatClient) -> Service {
        Service {
            repo: Box::new(repo),
            wdc_cl: Box::new(wdc_cl),
            my_url: cashu::MintUrl::from_str("http://localhost:4343").unwrap(),
            mint_id: core_tests::random_node_id(),
            mergelock: Default::default(),
        }
    }

    async fn vault_amounts(repo: &VaultMap) -> Vec<u64> {
        let ys = repo.list_ys().await.unwrap();
        let mut amounts: Vec<u64> = repo
            .load_proofs(ys)
            .await
            .unwrap()
            .into_iter()
            .map(|p| u64::from(p.amount))
            .collect();
        amounts.sort();
        amounts
    }

    fn token_amounts(token: &Token, keyset_info: ecash::MintKeySetInfo) -> Vec<u64> {
        let mut amounts: Vec<u64> = token
            .proofs(&[ecash::KeySetInfo::from(keyset_info)])
            .unwrap()
            .into_iter()
            .map(|p| p.amount)
            .collect();
        amounts.sort();
        amounts
    }

    /// the token is generated from the merged proofs, which replace the
    /// accumulated ones in the vault
    #[tokio::test]
    async fn generate_token_merges_the_vault_proofs() {
        let (keyset_info, keyset) = core_tests::generate_random_ecash_keyset();
        let repo = VaultMap::default();
        let wdc_cl = signing_wdc_cl(keyset_info.clone(), keyset.clone(), 1, Vec::new());
        let service = vault_service(repo.clone(), wdc_cl);
        service
            .store_proofs(issue_proofs(&keyset, &[1; MERGE_THRESHOLD + 1]))
            .await
            .unwrap();

        let token = service
            .generate_token(
                ecash::DEFAULT_CURRENCY_UNIT,
                time::OffsetDateTime::now_utc(),
            )
            .await
            .unwrap();

        assert_eq!(vault_amounts(&repo).await, vec![1, 32]);
        assert_eq!(token_amounts(&token, keyset_info), vec![1, 32]);
        let ys = repo.list_ys().await.unwrap();
        let merged = repo.load_proofs(ys).await.unwrap();
        assert!(
            merged.iter().all(|p| p.dleq.is_some()),
            "merged proofs stay mergeable"
        );
    }

    /// below the threshold the vault is exported as it is
    #[tokio::test]
    async fn merge_skipped_below_the_threshold() {
        let (keyset_info, keyset) = core_tests::generate_random_ecash_keyset();
        let repo = VaultMap::default();
        let mut wdc_cl = MockWildcatClient::new();
        wdc_cl.expect_check_spent().returning(unspent_states);
        let info = keyset_info.clone();
        wdc_cl
            .expect_keyset_info()
            .returning(move |_| Ok(ecash::KeySetInfo::from(info.clone())));
        let pub_keyset = core::keys::to_keyset(&keyset, None);
        wdc_cl
            .expect_keys()
            .returning(move |_| Ok(pub_keyset.clone()));
        // no swap expectation: nothing is merged
        let service = vault_service(repo.clone(), wdc_cl);
        service
            .store_proofs(issue_proofs(&keyset, &[1, 2, 4]))
            .await
            .unwrap();

        let token = service
            .generate_token(
                ecash::DEFAULT_CURRENCY_UNIT,
                time::OffsetDateTime::now_utc(),
            )
            .await
            .unwrap();

        assert_eq!(vault_amounts(&repo).await, vec![1, 2, 4]);
        assert_eq!(token_amounts(&token, keyset_info), vec![1, 2, 4]);
    }

    /// proofs without DLEQ cannot be attested, so they stay in the vault untouched
    #[tokio::test]
    async fn merge_leaves_out_proofs_without_dleq() {
        let (keyset_info, keyset) = core_tests::generate_random_ecash_keyset();
        let repo = VaultMap::default();
        let no_dleq =
            core_tests::generate_random_ecash_proofs(&keyset, &[cashu::Amount::from(16_u64)]);
        repo.store_proofs(no_dleq).await.unwrap();
        let wdc_cl = signing_wdc_cl(keyset_info.clone(), keyset.clone(), 1, Vec::new());
        let service = vault_service(repo.clone(), wdc_cl);
        service
            .store_proofs(issue_proofs(&keyset, &[1; MERGE_THRESHOLD + 1]))
            .await
            .unwrap();

        let token = service
            .generate_token(
                ecash::DEFAULT_CURRENCY_UNIT,
                time::OffsetDateTime::now_utc(),
            )
            .await
            .unwrap();

        assert_eq!(vault_amounts(&repo).await, vec![1, 16, 32]);
        assert_eq!(token_amounts(&token, keyset_info), vec![1, 16, 32]);
    }

    /// each unit is exported on its own: merged, reserved and untouched proofs alike
    #[tokio::test]
    async fn generate_token_exports_a_single_unit() {
        let (sat_info, sat_keyset) = core_tests::generate_random_ecash_keyset();
        let (mut usd_info, usd_keyset) = core_tests::generate_random_ecash_keyset();
        usd_info.unit = ecash::CurrencyUnit::usd();
        let repo = VaultMap::default();
        let reserved = issue_proofs(&usd_keyset, &[64]);
        let wdc_cl = multi_signing_wdc_cl(
            vec![
                (sat_info.clone(), sat_keyset.clone()),
                (usd_info.clone(), usd_keyset.clone()),
            ],
            1,
            reserved.ys().unwrap(),
            |_| {},
        );
        let service = vault_service(repo.clone(), wdc_cl);
        let sats = issue_proofs(&sat_keyset, &[2, 8]);
        let cents = issue_proofs(&usd_keyset, &[1; MERGE_THRESHOLD + 1]);
        for proofs in [sats, cents, reserved] {
            service.store_proofs(proofs).await.unwrap();
        }

        for (info, expected) in [(sat_info, vec![2, 8]), (usd_info, vec![1, 32, 64])] {
            let token = service
                .generate_token(info.unit, time::OffsetDateTime::now_utc())
                .await
                .unwrap();

            assert_eq!(token.unit(), Some(info.unit.into()));
            assert_eq!(token_amounts(&token, info), expected);
        }
        assert_eq!(vault_amounts(&repo).await, vec![1, 2, 8, 32, 64]);
    }

    /// the vault never sends more than `MERGE_THRESHOLD` inputs in one swap
    #[tokio::test]
    async fn merge_swaps_in_bounded_chunks() {
        let (keyset_info, keyset) = core_tests::generate_random_ecash_keyset();
        let repo = VaultMap::default();
        let wdc_cl = signing_wdc_cl(keyset_info.clone(), keyset.clone(), 2, Vec::new());
        let service = vault_service(repo.clone(), wdc_cl);
        service
            .store_proofs(issue_proofs(&keyset, &[1; 2 * MERGE_THRESHOLD + 2]))
            .await
            .unwrap();

        let token = service
            .generate_token(
                ecash::DEFAULT_CURRENCY_UNIT,
                time::OffsetDateTime::now_utc(),
            )
            .await
            .unwrap();

        assert_eq!(vault_amounts(&repo).await, vec![1, 1, 32, 32]);
        assert_eq!(token_amounts(&token, keyset_info), vec![1, 1, 32, 32]);
    }

    /// reserved proofs are not swapped, and appear in the token exactly once
    #[tokio::test]
    async fn generate_token_exports_reserved_proofs_once() {
        let (keyset_info, keyset) = core_tests::generate_random_ecash_keyset();
        let reserved = issue_proofs(&keyset, &[64]);
        let reserved_ys = reserved.ys().unwrap();
        for swaps in [0, 1] {
            let repo = VaultMap::default();
            let wdc_cl = signing_wdc_cl(
                keyset_info.clone(),
                keyset.clone(),
                swaps,
                reserved_ys.clone(),
            );
            let service = vault_service(repo.clone(), wdc_cl);
            service.store_proofs(reserved.clone()).await.unwrap();
            // above the threshold the unspent proofs are merged, below they are not
            let unspent = if swaps == 0 { 2 } else { MERGE_THRESHOLD + 1 };
            service
                .store_proofs(issue_proofs(&keyset, &vec![1; unspent]))
                .await
                .unwrap();

            let token = service
                .generate_token(
                    ecash::DEFAULT_CURRENCY_UNIT,
                    time::OffsetDateTime::now_utc(),
                )
                .await
                .unwrap();

            let amounts = token_amounts(&token, keyset_info.clone());
            assert_eq!(
                amounts.iter().filter(|a| **a == 64).count(),
                1,
                "{amounts:?}"
            );
            assert_eq!(amounts, vault_amounts(&repo).await);
        }
    }

    /// the smallest proofs are merged first, whatever their keyset
    #[tokio::test]
    async fn merge_picks_the_smallest_proofs_across_keysets() {
        let (info_a, keyset_a) = core_tests::generate_random_ecash_keyset();
        let (info_b, keyset_b) = core_tests::generate_random_ecash_keyset();
        let repo = VaultMap::default();
        let wdc_cl = multi_signing_wdc_cl(
            vec![(info_a, keyset_a.clone()), (info_b, keyset_b.clone())],
            1,
            Vec::new(),
            |inputs| {
                assert!(inputs.iter().all(|p| p.amount == cashu::Amount::ONE));
                let kids: HashSet<cashu::Id> = inputs.iter().map(|p| p.keyset_id).collect();
                assert_eq!(kids.len(), 2, "the 1s of both keysets are picked");
            },
        );
        let service = vault_service(repo.clone(), wdc_cl);
        let mut amounts = vec![1; 20];
        amounts.push(512);
        service
            .store_proofs(issue_proofs(&keyset_a, &amounts))
            .await
            .unwrap();
        service
            .store_proofs(issue_proofs(&keyset_b, &amounts))
            .await
            .unwrap();

        service
            .generate_token(
                ecash::DEFAULT_CURRENCY_UNIT,
                time::OffsetDateTime::now_utc(),
            )
            .await
            .unwrap();

        // 32 of the 40 1s are merged into 2 proofs per keyset, 8 1s are left
        let amounts = vault_amounts(&repo).await;
        assert_eq!(amounts.len(), 8 + 4 + 2, "{amounts:?}");
        assert_eq!(amounts.iter().sum::<u64>(), 2 * (20 + 512));
    }

    /// when the smallest proofs cannot be reduced the merge stops, instead of swapping for nothing
    #[tokio::test]
    async fn merge_stops_when_a_chunk_cannot_shrink() {
        let (keyset_info, keyset) = core_tests::generate_random_ecash_keyset();
        let repo = VaultMap::default();
        // 512 is the largest denomination of the test keysets: no swap expectation
        let wdc_cl = signing_wdc_cl(keyset_info.clone(), keyset.clone(), 0, Vec::new());
        let service = vault_service(repo.clone(), wdc_cl);
        service
            .store_proofs(issue_proofs(&keyset, &[512; MERGE_THRESHOLD + 1]))
            .await
            .unwrap();

        let token = service
            .generate_token(
                ecash::DEFAULT_CURRENCY_UNIT,
                time::OffsetDateTime::now_utc(),
            )
            .await
            .unwrap();

        assert_eq!(vault_amounts(&repo).await, vec![512; MERGE_THRESHOLD + 1]);
        assert_eq!(
            token_amounts(&token, keyset_info),
            vec![512; MERGE_THRESHOLD + 1]
        );
    }

    /// The exported fee token is a V5 token that carries this mint's identity, and
    /// every proof the vault held survives the round trip through it
    #[tokio::test]
    async fn generate_token_round_trips_the_unspent_proofs() {
        let (keyset_info, keyset) = core_tests::generate_random_ecash_keyset();
        let proofs = core_tests::generate_random_ecash_proofs(
            &keyset,
            &[cashu::Amount::from(1_u64), cashu::Amount::from(8_u64)],
        );
        let mint_id = NodeId::new(
            core::generate_random_keypair().public_key(),
            bitcoin::Network::Regtest,
        );
        let unit = cashu::CurrencyUnit::Sat;
        let mut repo = MockRepository::new();
        let mut wdc_cl = MockWildcatClient::new();
        let ys = proofs.ys().unwrap();
        repo.expect_list_ys()
            .times(1)
            .returning(move || Ok(ys.clone()));
        wdc_cl.expect_check_spent().times(1).returning(|ys| {
            Ok(ys
                .into_iter()
                .map(|y| cashu::ProofState {
                    y,
                    state: cashu::State::Unspent,
                    witness: None,
                })
                .collect())
        });
        repo.expect_delete_proofs().times(1).returning(|_| Ok(()));
        let info = keyset_info.clone();
        wdc_cl
            .expect_keyset_info()
            .returning(move |_| Ok(ecash::KeySetInfo::from(info.clone())));
        let loaded = proofs.clone();
        repo.expect_load_proofs()
            .times(1)
            .returning(move |_| Ok(loaded.clone()));
        let service = Service {
            repo: Box::new(repo),
            wdc_cl: Box::new(wdc_cl),
            my_url: cashu::MintUrl::from_str("http://localhost:4343").unwrap(),
            mint_id: mint_id.clone(),
            mergelock: Default::default(),
        };
        let now = time::OffsetDateTime::now_utc();
        let token = service
            .generate_token(ecash::DEFAULT_CURRENCY_UNIT, now)
            .await
            .unwrap();
        let encoded = token.to_string();
        assert!(encoded.starts_with("bitcrrC"), "{encoded}");
        assert_eq!(Token::from_str(&encoded).unwrap(), token);
        assert_eq!(token.mint_id(), Some(&mint_id));
        assert_eq!(token.network(), Some(bitcoin::Network::Regtest));
        assert_eq!(token.unit(), Some(unit));
        assert_eq!(
            token.mint_url().unwrap().to_string(),
            "http://localhost:4343"
        );
        assert_eq!(
            token.memo().as_deref(),
            Some(format!("Treasury token generated at {now}").as_str())
        );
        assert_eq!(token.value().unwrap(), cashu::Amount::from(9_u64));
        let mut recovered: Vec<cashu::Proof> = token
            .proofs(&[bcr_common::ecash::KeySetInfo::from(keyset_info)])
            .unwrap()
            .into_iter()
            .map(Into::into)
            .collect();
        let mut expected = proofs;
        recovered.sort_by(|a, b| a.secret.cmp(&b.secret));
        expected.sort_by(|a, b| a.secret.cmp(&b.secret));
        assert_eq!(recovered, expected);
    }

    fn debit_and_credit() -> [(ecash::MintKeySetInfo, ecash::MintKeySet); 2] {
        let debit = core_tests::generate_random_ecash_keyset();
        let mut credit = core_tests::generate_random_ecash_keyset();
        let expiry = time::OffsetDateTime::now_utc() + time::Duration::days(30);
        credit.0.final_expiry = Some(expiry.unix_timestamp() as u64);
        [debit, credit]
    }

    #[tokio::test]
    async fn reserve_debit_takes_the_exact_amount_and_swaps_only_when_it_has_to() {
        let now = time::OffsetDateTime::now_utc();
        for (held, amount, swaps, left) in [
            (vec![8, 4, 4, 1], 12, 0, vec![1, 4]),
            (vec![8, 8], 5, 1, vec![1, 2, 8]),
        ] {
            let [debit, credit] = debit_and_credit();
            let kid = cashu::Id::from(debit.1.id);
            let repo = VaultMap::default();
            let proofs = [
                issue_proofs(&debit.1, &held),
                issue_proofs(&credit.1, &[16]),
            ]
            .concat();
            repo.store_proofs(proofs).await.unwrap();
            let mut wdc_cl = multi_signing_wdc_cl(vec![debit, credit], swaps, Vec::new(), |_| {});
            wdc_cl
                .expect_reserve()
                .times(1)
                .withf(move |_, deadline| *deadline == now)
                .returning(|_, _| Ok(()));
            let service = vault_service(repo.clone(), wdc_cl);

            let picked = service
                .reserve_debit(cashu::Amount::from(amount), now, now)
                .await
                .unwrap();

            assert_eq!(total(&picked), cashu::Amount::from(amount));
            assert!(picked
                .iter()
                .all(|p| p.keyset_id == kid && p.dleq.is_some()));
            service.remove_proofs(&picked).await.unwrap();
            assert_eq!(vault_amounts(&repo).await, [left, vec![16]].concat());
        }
    }

    #[tokio::test]
    async fn reserve_debit_never_falls_back_to_credit_or_reserved_debit() {
        let now = time::OffsetDateTime::now_utc();
        let [debit, credit] = debit_and_credit();
        let taken = issue_proofs(&debit.1, &[8]);
        let repo = VaultMap::default();
        let proofs = [issue_proofs(&debit.1, &[4]), issue_proofs(&credit.1, &[16])].concat();
        repo.store_proofs([proofs, taken.clone()].concat())
            .await
            .unwrap();
        let reserved = taken.ys().unwrap();
        let mut wdc_cl = multi_signing_wdc_cl(vec![debit, credit], 0, reserved, |_| {});
        wdc_cl.expect_reserve().never();
        let service = vault_service(repo, wdc_cl);

        let err = service
            .reserve_debit(cashu::Amount::from(5u64), now, now)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            Error::ServiceUnavailable(SUError::MeltOpSuspended(_))
        ));

        let balance = service.balance(now).await.unwrap();
        let expected = Balance {
            debit: cashu::Amount::from(4u64),
            debit_reserved: cashu::Amount::from(8u64),
            credit: cashu::Amount::from(16u64),
        };
        assert_eq!(balance, expected);
    }
}
