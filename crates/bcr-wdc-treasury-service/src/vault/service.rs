// ----- standard library imports
use std::collections::{HashMap, HashSet};
// ----- extra library imports
use bcr_common::{
    cashu::{self, ProofsMethods},
    core::{signature::unblind_ecash_signature, swap::wallet as swap_wallet, NodeId},
};
use bcr_wdc_utils::keys as keys_utils;
// ----- local imports
use crate::{
    error::Result,
    vault::{Repository, WildcatClient},
    TStamp,
};

// ----- end imports

/// below this many mergeable proofs the vault does not merge: every merge spends proofs whose
/// replacements exist only in memory until stored, so merges are kept rare
const MERGE_THRESHOLD: usize = 16;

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

    /// swaps `proofs` into fewer, larger ones and replaces them in the vault.
    /// Returns the proofs the vault holds afterwards. The swap fee core charges reaches the vault
    /// through `store_proofs`, it is not among them
    async fn merge(&self, proofs: Vec<cashu::Proof>, now: TStamp) -> Result<Vec<cashu::Proof>> {
        // the beta attestation needs the DLEQ proof, proofs stored without it cannot be swapped
        let (inputs, mut kept): (Vec<cashu::Proof>, Vec<cashu::Proof>) =
            proofs.into_iter().partition(|p| p.dleq.is_some());
        if inputs.len() < MERGE_THRESHOLD {
            kept.extend(inputs);
            return Ok(kept);
        }
        let kids: HashSet<cashu::Id> = inputs.iter().map(|p| p.keyset_id).collect();
        let mut kinfos = HashMap::with_capacity(kids.len());
        let mut keysets = HashMap::with_capacity(kids.len());
        for kid in kids {
            kinfos.insert(kid, self.wdc_cl.keyset_info(kid).await?);
            keysets.insert(kid, self.wdc_cl.keys(kid).await?);
        }
        let plan = swap_wallet::prepare_swap(&inputs, &kinfos)?;
        let mut premints = Vec::with_capacity(plan.len());
        for (kid, amount) in plan {
            let keyset = keysets.get(&kid).expect("plan keysets come from inputs");
            let premint = cashu::PreMintSecrets::random(
                kid,
                amount,
                &cashu::amount::SplitTarget::None,
                &keys_utils::to_fee_and_amounts(keyset),
            )?;
            premints.push(premint);
        }
        let outputs: Vec<cashu::BlindedMessage> =
            premints.iter().flat_map(|p| p.blinded_messages()).collect();
        if outputs.len() >= inputs.len() {
            // nothing to gain, e.g. the vault holds many keysets each with few proofs
            kept.extend(inputs);
            return Ok(kept);
        }
        let secrets: Vec<cashu::PreMint> = premints.into_iter().flat_map(|p| p.secrets).collect();
        tracing::info!(
            "vault merging {} proofs into {}",
            inputs.len(),
            outputs.len()
        );
        let input_ys = inputs.ys()?;
        let signatures = self.wdc_cl.swap(inputs, outputs, now).await?;
        let mut merged = Vec::with_capacity(signatures.len());
        for (signature, premint) in signatures.into_iter().zip(secrets) {
            let amount = signature.amount;
            let keyset = keysets
                .get(&signature.keyset_id)
                .expect("output keysets come from inputs");
            match unblind_ecash_signature(keyset, premint, signature) {
                Ok(proof) => merged.push(proof),
                Err(e) => tracing::error!("vault merge unblind failed, lost {amount}: {e}"),
            }
        }
        self.repo.store_proofs(merged.clone()).await?;
        self.repo.delete_proofs(&input_ys).await?;
        kept.extend(merged);
        Ok(kept)
    }

    pub async fn generate_token(&self, now: TStamp) -> Result<bcr_common::wallet::Token> {
        let _locked = self.mergelock.lock().await;
        let (unspent_ys, other_ys) = self.clean_local().await?;
        // core refuses to swap proofs that are not unspent, so only those are merged
        let unspent = self.repo.load_proofs(unspent_ys).await?;
        let mut proofs = self.merge(unspent, now).await?;
        if !other_ys.is_empty() {
            proofs.extend(self.repo.load_proofs(other_ys).await?);
        }
        let proofs: bcr_common::ecash::Proofs = proofs.into_iter().map(Into::into).collect();
        let memo = format!("Treasury token generated at {now}");
        let token =
            bcr_common::wallet::BitcrTokenV5::new(self.mint_id.clone(), self.wdc_cl.unit(), proofs)
                .with_mint_url(self.my_url.to_string())
                .with_memo(memo);
        Ok(token.into())
    }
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

    /// a mint that knows `keyset` and signs whatever the swap asks for
    fn signing_wdc_cl(
        keyset_info: ecash::MintKeySetInfo,
        keyset: ecash::MintKeySet,
    ) -> MockWildcatClient {
        let mut wdc_cl = MockWildcatClient::new();
        wdc_cl.expect_check_spent().returning(unspent_states);
        wdc_cl
            .expect_keyset_info()
            .returning(move |_| Ok(ecash::KeySetInfo::from(keyset_info.clone())));
        let pub_keyset = core::keys::to_keyset(&keyset, None);
        wdc_cl
            .expect_keys()
            .returning(move |_| Ok(pub_keyset.clone()));
        wdc_cl
            .expect_swap()
            .times(1)
            .returning(move |inputs, outputs, _| {
                // the beta attestation inside the swap needs the DLEQ proofs
                assert!(inputs.iter().all(|p| p.dleq.is_some()));
                Ok(outputs
                    .iter()
                    .map(|blind| core::signature::sign_ecash(&keyset, blind).unwrap())
                    .collect())
            });
        wdc_cl
    }

    fn vault_service(repo: VaultMap, mut wdc_cl: MockWildcatClient) -> Service {
        wdc_cl
            .expect_unit()
            .returning(|| cashu::CurrencyUnit::Custom(String::from("crsat")));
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
        let wdc_cl = signing_wdc_cl(keyset_info.clone(), keyset.clone());
        let service = vault_service(repo.clone(), wdc_cl);
        service
            .store_proofs(issue_proofs(&keyset, &[1; MERGE_THRESHOLD]))
            .await
            .unwrap();

        let token = service
            .generate_token(time::OffsetDateTime::now_utc())
            .await
            .unwrap();

        assert_eq!(vault_amounts(&repo).await, vec![16]);
        assert_eq!(token_amounts(&token, keyset_info), vec![16]);
        let ys = repo.list_ys().await.unwrap();
        let merged = repo.load_proofs(ys).await.unwrap();
        assert!(merged[0].dleq.is_some(), "merged proofs stay mergeable");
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
            .generate_token(time::OffsetDateTime::now_utc())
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
        let wdc_cl = signing_wdc_cl(keyset_info.clone(), keyset.clone());
        let service = vault_service(repo.clone(), wdc_cl);
        service
            .store_proofs(issue_proofs(&keyset, &[1; MERGE_THRESHOLD]))
            .await
            .unwrap();

        let token = service
            .generate_token(time::OffsetDateTime::now_utc())
            .await
            .unwrap();

        assert_eq!(vault_amounts(&repo).await, vec![16, 16]);
        assert_eq!(token_amounts(&token, keyset_info), vec![16, 16]);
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
        let unit = cashu::CurrencyUnit::Custom(String::from("crsat"));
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
        let loaded = proofs.clone();
        repo.expect_load_proofs()
            .times(1)
            .returning(move |_| Ok(loaded.clone()));
        let expected_unit = unit.clone();
        wdc_cl
            .expect_unit()
            .returning(move || expected_unit.clone());
        let service = Service {
            repo: Box::new(repo),
            wdc_cl: Box::new(wdc_cl),
            my_url: cashu::MintUrl::from_str("http://localhost:4343").unwrap(),
            mint_id: mint_id.clone(),
            mergelock: Default::default(),
        };
        let now = time::OffsetDateTime::now_utc();
        let token = service.generate_token(now).await.unwrap();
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
}
