// ----- standard library imports
use std::collections::{HashMap, HashSet};
// ----- extra library imports
use bcr_common::{
    cashu,
    core::htlc::{exchange_htlc, htlc_lock},
    core::signature::unblind_ecash_signature,
    ecash,
};
use bcr_wdc_utils::keys as keys_utils;
use bitcoin::hashes::sha256::Hash as Sha256Hash;
// ----- local imports
use crate::{
    error::{Error, Result},
    foreign::{ClowderClient, ForeignClient, KeysClient},
    TStamp,
};

// ----- end imports

/// check that all proofs:
/// - are unspent
/// - have same keyset_id, same htlc hash, same locktime
/// - perform check_htlc_foreign_proof
pub async fn check_htlc_foreign_proofs(
    issuer: secp256k1::PublicKey,
    proofs: &[cashu::Proof],
    mintcl: &dyn ForeignClient,
    clwdcl: &dyn ClowderClient,
) -> Result<(Sha256Hash, u64)> {
    if proofs.is_empty() {
        return Err(Error::InvalidInput(String::from("no proofs")));
    }
    clwdcl.check_htlc_proofs(issuer, proofs.to_vec()).await?;

    let fingerprints: Vec<cashu::PublicKey> = proofs
        .iter()
        .map(|p| p.y())
        .collect::<std::result::Result<_, _>>()?;
    let states = mintcl.check_state(fingerprints).await?;
    let unspent = states
        .iter()
        .all(|s| matches!(s.state, cashu::nut07::State::Unspent));
    if !unspent {
        return Err(Error::InvalidInput(String::from(
            "One or more proofs are not unspent",
        )));
    }
    let (hash, conditions) = htlc_lock(&proofs[0])?;
    let locktime = conditions
        .locktime
        .ok_or(Error::InvalidInput(String::from("no HTLC time tag")))?;
    Ok((hash, locktime))
}

// bytes secret estimate for an online-exchange HTLC proof
const ONLINE_EXCHANGE_SECRET_SIZE: u64 = 450;

// Estimate the fee the foreign mint will charge to swap `num_proofs` HTLC proofs,
// so the user is charged for it up front instead of the mint absorbing it.
pub fn estimate_foreign_swap_fee(num_proofs: usize, fee_rate_ppk: u64) -> cashu::Amount {
    let fee = (num_proofs as u64 * ONLINE_EXCHANGE_SECRET_SIZE * fee_rate_ppk)
        .div_ceil(bcr_common::core::swap::FEE_RATE_PPK_MULTIPLIER);
    cashu::Amount::from(fee)
}

#[allow(clippy::too_many_arguments)]
/// `refund` is the issuing mint, the only party that may reclaim once the locktime
/// passes. Without it an expired HTLC is spendable by anyone with no preimage.
pub async fn generate_htlc_proofs(
    amount: cashu::Amount,
    locktime: u64,
    hash: Sha256Hash,
    pk: cashu::PublicKey,
    refund: cashu::PublicKey,
    keyset: &ecash::KeySet,
    keycl: &dyn KeysClient,
) -> Result<Vec<cashu::Proof>> {
    let spending_conds = exchange_htlc(hash, locktime, pk, refund)?;
    let premints = cashu::PreMintSecrets::with_conditions(
        keyset.id.into(),
        amount,
        &cashu::amount::SplitTarget::None,
        &spending_conds,
        &keys_utils::to_fee_and_amounts(keyset),
    )?;
    let blinds = premints.blinded_messages();
    let signatures = keycl.sign(&blinds).await?;
    let mut proofs = Vec::with_capacity(signatures.len());
    for (sig, pre) in signatures.into_iter().zip(premints.iter()) {
        let proof = unblind_ecash_signature(keyset, pre.clone(), sig)?;
        proofs.push(proof);
    }
    Ok(proofs)
}

#[allow(clippy::too_many_arguments)]
pub async fn generate_online_exchange_htlc_proofs(
    inputs: &[cashu::Proof],
    locktime: u64,
    hash: Sha256Hash,
    pk: cashu::PublicKey,
    refund: cashu::PublicKey,
    foreign_pk: secp256k1::PublicKey,
    clowder: &dyn ClowderClient,
    keycl: &dyn KeysClient,
) -> Result<Vec<cashu::Proof>> {
    // estimate fees for foreign swap of htlc proofs
    let mut foreign_kinfos: HashMap<cashu::Id, ecash::KeySetInfo> = HashMap::new();
    let mut max_fee_rate = 0;
    let mut totals: HashMap<cashu::Id, cashu::Amount> = HashMap::new();
    for p in inputs {
        if !foreign_kinfos.contains_key(&p.keyset_id) {
            let foreign_kinfo = clowder.get_keyset_info(&foreign_pk, &p.keyset_id).await?;
            foreign_kinfos.insert(foreign_kinfo.id.into(), foreign_kinfo);
        }
        let fee_rate = foreign_kinfos.get(&p.keyset_id).unwrap().input_fee_ppk;
        max_fee_rate = std::cmp::max(max_fee_rate, fee_rate);
        *totals.entry(p.keyset_id).or_insert(cashu::Amount::ZERO) += p.amount;
    }
    // the swap fee is netted across keysets, which only works within one unit
    let units: HashSet<_> = foreign_kinfos.values().map(|k| k.unit).collect();
    if units.len() > 1 {
        return Err(Error::InvalidInput(String::from(
            "inputs mix currency units",
        )));
    }
    let mut fee = estimate_foreign_swap_fee(inputs.len(), max_fee_rate);
    // update the total map discounting fees from older to newer keyset
    let mut foreign_kids = totals.keys().cloned().collect::<Vec<_>>();
    foreign_kids.sort_by_key(|k| {
        foreign_kinfos
            .get(k)
            .unwrap()
            .final_expiry
            .unwrap_or_default()
    });
    for foreign_kid in foreign_kids {
        if totals.get(&foreign_kid).unwrap() <= &fee {
            let amount = totals.remove(&foreign_kid);
            fee -= amount.unwrap_or_default();
        } else {
            *totals.get_mut(&foreign_kid).unwrap() -= fee;
            fee = cashu::Amount::ZERO;
            break;
        }
    }
    if fee > cashu::Amount::ZERO {
        return Err(Error::InvalidInput(format!(
            "inputs do not cover foreign swap fee {fee}"
        )));
    }
    let mut proofs = Vec::with_capacity(inputs.len());
    for (foreign_kid, amount) in totals {
        let foreign_kinfo = foreign_kinfos.get(&foreign_kid).unwrap();
        let Some(foreign_expiry) = foreign_kinfo.final_expiry else {
            return Err(Error::InvalidInput(String::from(
                "Foreign keyset has no expiration",
            )));
        };
        let foreign_date = TStamp::from_unix_timestamp(foreign_expiry as i64)
            .map_err(|_| Error::InvalidInput(String::from("foreign expiry date parse")))?
            .date();
        let keyset = keycl
            .get_keyset_with_expiration(foreign_date, foreign_kinfo.unit)
            .await?;
        let group =
            generate_htlc_proofs(amount, locktime, hash, pk, refund, &keyset, keycl).await?;
        proofs.extend(group);
    }
    Ok(proofs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcr_common::{core, core_tests};
    use bitcoin::hashes::Hash;

    #[test]
    fn generate_htlc_premints_have_unique_y_and_correct_hash() {
        let hash = Sha256Hash::hash(b"test_preimage");
        let kp = core::generate_random_keypair();
        let pk = cashu::PublicKey::from(kp.public_key());
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let amount = cashu::Amount::from(1023);
        let locktime = cashu::util::unix_time() + 3600;

        let refund = cashu::PublicKey::from(core::generate_random_keypair().public_key());
        let spending_conds = exchange_htlc(hash, locktime, pk, refund).unwrap();
        let premints = cashu::PreMintSecrets::with_conditions(
            keyset.id.into(),
            amount,
            &cashu::amount::SplitTarget::None,
            &spending_conds,
            &bcr_wdc_utils::keys::to_fee_and_amounts(&bcr_wdc_utils::keys::to_keyset(
                &keyset.clone(),
                None,
            )),
        )
        .unwrap();
        assert!(premints.len() == 10);
        let mut ys = HashSet::new();
        for pm in premints.iter() {
            let proof = cashu::Proof {
                keyset_id: keyset.id.into(),
                amount: pm.amount,
                secret: pm.secret.clone(),
                c: cashu::PublicKey::from(kp.public_key()), // dummy
                witness: None,
                dleq: None,
                p2pk_e: None,
            };
            let y = proof.y().unwrap();
            assert!(ys.insert(y), "duplicate Y found");
            // Verify HTLC hash
            let (extracted_hash, _) = htlc_lock(&proof).unwrap();
            assert_eq!(extracted_hash, hash);
        }
    }

    #[tokio::test]
    async fn online_exchange_refuses_inputs_of_mixed_units() {
        let (sat_info, sat_keyset) = core_tests::generate_random_ecash_keyset();
        let (usd_info, usd_keyset) = core_tests::generate_random_ecash_keyset();
        let expiry = cashu::util::unix_time() + 86400;
        let priced = |info: ecash::KeySetInfo, unit| ecash::KeySetInfo {
            unit,
            input_fee_ppk: 0,
            final_expiry: Some(expiry),
            ..info
        };
        let sat_info = priced(sat_info.into(), ecash::CurrencyUnit::sat());
        let usd_info = priced(usd_info.into(), ecash::CurrencyUnit::usd());
        let amounts = [cashu::Amount::from(8)];
        let inputs = [
            core_tests::generate_random_ecash_proofs(&sat_keyset, &amounts),
            core_tests::generate_random_ecash_proofs(&usd_keyset, &amounts),
        ]
        .concat();
        let mut clowder = crate::foreign::MockClowderClient::new();
        clowder.expect_get_keyset_info().returning(move |_, kid| {
            let info = if *kid == cashu::Id::from(sat_info.id) {
                &sat_info
            } else {
                &usd_info
            };
            Ok(info.clone())
        });
        let pk = core::generate_random_keypair().public_key();

        // no expectations: asking for a keyset or a signature panics
        let keys = crate::foreign::MockKeysClient::new();
        let res = generate_online_exchange_htlc_proofs(
            &inputs,
            cashu::util::unix_time() + 3600,
            Sha256Hash::hash(b"test_preimage"),
            pk.into(),
            pk.into(),
            pk,
            &clowder,
            &keys,
        )
        .await;

        assert!(matches!(res, Err(Error::InvalidInput(m)) if m.contains("mix currency units")));
    }

    #[test]
    fn htlc_secret_fits_fee_estimate() {
        // the foreign-swap fee estimate assumes secrets do not exceed ONLINE_EXCHANGE_SECRET_SIZE
        let hash = Sha256Hash::hash(b"test_preimage");
        let pk = cashu::PublicKey::from(core::generate_random_keypair().public_key());
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let locktime = cashu::util::unix_time() + 3600;
        let refund = cashu::PublicKey::from(core::generate_random_keypair().public_key());
        let spending_conds = exchange_htlc(hash, locktime, pk, refund).unwrap();
        let premints = cashu::PreMintSecrets::with_conditions(
            keyset.id.into(),
            cashu::Amount::from(1000),
            &cashu::amount::SplitTarget::None,
            &spending_conds,
            &bcr_wdc_utils::keys::to_fee_and_amounts(&bcr_wdc_utils::keys::to_keyset(
                &keyset.clone(),
                None,
            )),
        )
        .unwrap();
        let secret_size = premints.secrets.first().unwrap().secret.as_bytes().len() as u64;
        assert!(secret_size <= ONLINE_EXCHANGE_SECRET_SIZE);
    }
}
