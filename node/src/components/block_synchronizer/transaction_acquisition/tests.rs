use std::collections::{BTreeMap, VecDeque};

use assert_matches::assert_matches;
use rand::Rng;

use casper_storage::block_store::types::{
    has_subjective_expiration, ApprovalsHashes, BlockExtensions,
};
use casper_types::{
    global_state::TrieMerkleProof, testing::TestRng, AccessRights, BlockHash, CLValue,
    EvmTransaction, StoredValue, TestBlockBuilder, Transaction, URef,
};

use super::*;

fn gen_test_transactions(rng: &mut TestRng) -> BTreeMap<TransactionHash, Transaction> {
    let num_txns = rng.gen_range(2..15);
    (0..num_txns)
        .map(|_| {
            let transaction = Transaction::random(rng);
            (transaction.hash(), transaction)
        })
        .collect()
}

fn gen_approvals_hashes<'a, I: Iterator<Item = &'a Transaction> + Clone>(
    rng: &mut TestRng,
    transactions_iter: I,
) -> ApprovalsHashes {
    let era = rng.gen_range(0..6);
    let block = TestBlockBuilder::new()
        .era(era)
        .height(era * 10 + rng.gen_range(0..10))
        .transactions(transactions_iter.clone())
        .build(rng);

    let approvals_hashes = transactions_iter
        .map(|transaction| transaction.compute_id().approvals_hash())
        .collect();
    ApprovalsHashes::new(*block.hash(), approvals_hashes, dummy_merkle_proof())
}

fn dummy_merkle_proof() -> TrieMerkleProof<casper_types::Key, StoredValue> {
    TrieMerkleProof::new(
        URef::new([255; 32], AccessRights::NONE).into(),
        StoredValue::CLValue(CLValue::from_t(()).unwrap()),
        VecDeque::new(),
    )
}

/// Returns block extensions holding a subjective expiration for each transaction among
/// `transactions` which has one.
fn gen_block_extensions<'a, I: Iterator<Item = &'a Transaction>>(
    block_hash: BlockHash,
    transactions: I,
) -> BlockExtensions {
    let canonical_expirations = transactions
        .map(Transaction::hash)
        .filter(has_subjective_expiration)
        .map(|transaction_hash| {
            (
                transaction_hash,
                (
                    casper_types::Timestamp::from(1_000),
                    casper_types::TimeDiff::from_seconds(17),
                ),
            )
        })
        .collect();
    BlockExtensions::new(block_hash, canonical_expirations, dummy_merkle_proof())
}

/// An EVM transaction with a random input, so that each call yields a distinct hash. Its
/// signature is irrelevant here.
fn gen_evm_transaction(rng: &mut TestRng) -> Transaction {
    Transaction::Evm(Box::new(EvmTransaction::new_unsigned_call(
        1,
        casper_types::evm::Address::new([1; 20]),
        Some(casper_types::evm::Address::new([2; 20])),
        casper_types::U256::zero(),
        rng.gen::<[u8; 8]>().to_vec(),
        21_000,
        1,
    )))
}

fn get_transaction_id(transaction: &Transaction) -> TransactionId {
    transaction.compute_id()
}

#[test]
fn dont_apply_approvals_hashes_when_acquiring_by_id() {
    let mut rng = TestRng::new();
    let test_transactions = gen_test_transactions(&mut rng);
    let approvals_hashes = gen_approvals_hashes(&mut rng, test_transactions.values());

    let mut txn_acquisition = TransactionAcquisition::ById(Acquisition::new(
        test_transactions.values().map(get_transaction_id).collect(),
        false,
    ));

    assert_matches!(
        txn_acquisition.apply_approvals_hashes(&approvals_hashes),
        Err(Error::AcquisitionByIdNotPossible)
    );
    assert_matches!(
        txn_acquisition.next_needed_transaction().unwrap(),
        TransactionIdentifier::ById(id) if test_transactions.contains_key(&id.transaction_hash())
    );
}

#[test]
fn apply_approvals_on_acquisition_by_hash_creates_correct_ids() {
    let mut rng = TestRng::new();
    let test_transactions = gen_test_transactions(&mut rng);
    let mut txn_acquisition =
        TransactionAcquisition::new_by_hash(test_transactions.keys().copied().collect(), false);

    // Generate the ApprovalsHashes for all test transactions except the last one
    let approvals_hashes = gen_approvals_hashes(
        &mut rng,
        test_transactions.values().take(test_transactions.len() - 1),
    );

    assert_matches!(
        txn_acquisition.next_needed_transaction().unwrap(),
        TransactionIdentifier::ByHash(hash) if test_transactions.contains_key(&hash)
    );
    if txn_acquisition.needs_block_extensions() {
        txn_acquisition
            .apply_block_extensions(&gen_block_extensions(
                *approvals_hashes.block_hash(),
                test_transactions.values(),
            ))
            .unwrap();
    }
    assert!(txn_acquisition
        .apply_approvals_hashes(&approvals_hashes)
        .is_ok());

    // Now acquisition is done by id
    assert_matches!(
        txn_acquisition.next_needed_transaction().unwrap(),
        TransactionIdentifier::ById(id) if test_transactions.contains_key(&id.transaction_hash())
    );

    // Apply the transactions
    for transaction in test_transactions.values().take(test_transactions.len() - 1) {
        let acceptance = txn_acquisition.apply_transaction(get_transaction_id(transaction));
        assert_matches!(acceptance, Some(Acceptance::NeededIt));
    }

    // The last transaction was excluded from acquisition when we applied the approvals hashes so it
    // should not be needed
    assert!(!txn_acquisition.needs_transaction());

    // Try to apply the last transaction; it should not be accepted
    let last_transaction = test_transactions.values().last().unwrap();
    let last_txn_acceptance =
        txn_acquisition.apply_transaction(get_transaction_id(last_transaction));
    assert_matches!(last_txn_acceptance, None);
}

#[test]
fn apply_approvals_hashes_after_having_already_applied_transactions() {
    let mut rng = TestRng::new();
    let test_transactions = gen_test_transactions(&mut rng);
    let mut txn_acquisition =
        TransactionAcquisition::new_by_hash(test_transactions.keys().copied().collect(), false);
    let (_, first_txn) = test_transactions.first_key_value().unwrap();

    let approvals_hashes = gen_approvals_hashes(&mut rng, test_transactions.values());

    // Apply a valid transaction that was not applied before. This should succeed.
    let acceptance = txn_acquisition.apply_transaction(get_transaction_id(first_txn));
    assert_matches!(acceptance, Some(Acceptance::NeededIt));

    // Apply approvals hashes. This should fail since we have already acquired transactions by hash.
    assert_matches!(
        txn_acquisition.apply_approvals_hashes(&approvals_hashes),
        Err(Error::EncounteredNonVacantTransactionState)
    );
}

#[test]
fn partially_applied_txns_on_acquisition_by_hash_should_need_missing_txns() {
    let mut rng = TestRng::new();
    let test_transactions = gen_test_transactions(&mut rng);
    let mut txn_acquisition =
        TransactionAcquisition::new_by_hash(test_transactions.keys().copied().collect(), false);

    assert_matches!(
        txn_acquisition.next_needed_transaction().unwrap(),
        TransactionIdentifier::ByHash(hash) if test_transactions.contains_key(&hash)
    );

    // Apply all the transactions except for the last one
    for transaction in test_transactions.values().take(test_transactions.len() - 1) {
        let acceptance = txn_acquisition.apply_transaction(get_transaction_id(transaction));
        assert_matches!(acceptance, Some(Acceptance::NeededIt));
    }

    // Last transaction should be needed now
    let last_txn = test_transactions.iter().last().unwrap().1;
    assert_matches!(
        txn_acquisition.next_needed_transaction().unwrap(),
        TransactionIdentifier::ByHash(hash) if last_txn.hash() == hash
    );

    // Apply the last transaction and check the acceptance
    let last_txn_acceptance = txn_acquisition.apply_transaction(get_transaction_id(last_txn));
    assert_matches!(last_txn_acceptance, Some(Acceptance::NeededIt));

    // Try to add the last transaction again to check the acceptance
    let already_registered_acceptance =
        txn_acquisition.apply_transaction(get_transaction_id(last_txn));
    assert_matches!(already_registered_acceptance, Some(Acceptance::HadIt));
}

#[test]
fn apply_unregistered_transaction_returns_no_acceptance() {
    let mut rng = TestRng::new();
    let test_transactions = gen_test_transactions(&mut rng);
    let mut txn_acquisition =
        TransactionAcquisition::new_by_hash(test_transactions.keys().copied().collect(), false);

    let unregistered_transaction = Transaction::random(&mut rng);
    let unregistered_txn_acceptance =
        txn_acquisition.apply_transaction(get_transaction_id(&unregistered_transaction));

    // An unregistered transaction should not be accepted
    assert!(unregistered_txn_acceptance.is_none());
    let first_transaction = test_transactions.iter().next().unwrap().1;
    assert_matches!(
        txn_acquisition.next_needed_transaction().unwrap(),
        TransactionIdentifier::ByHash(hash) if first_transaction.hash() == hash
    );
}

#[test]
fn should_need_block_extensions_before_approvals_hashes_only_if_block_has_evm_transactions() {
    let mut rng = TestRng::new();
    let deploy = Transaction::Deploy(casper_types::Deploy::random(&mut rng));
    let evm_transaction = gen_evm_transaction(&mut rng);

    let acquisition = TransactionAcquisition::new_by_hash(vec![deploy.hash()], false);
    assert!(!acquisition.needs_block_extensions());

    let mut acquisition =
        TransactionAcquisition::new_by_hash(vec![deploy.hash(), evm_transaction.hash()], false);
    assert!(acquisition.needs_block_extensions());
    let transactions = [deploy.clone(), evm_transaction.clone()];
    acquisition
        .apply_block_extensions(&gen_block_extensions(
            BlockHash::random(&mut rng),
            transactions.iter(),
        ))
        .unwrap();
    assert!(!acquisition.needs_block_extensions());

    let acquisition =
        TransactionAcquisition::ById(Acquisition::new(vec![evm_transaction.compute_id()], false));
    assert!(!acquisition.needs_block_extensions());
}

#[test]
fn should_not_apply_approvals_hashes_to_evm_transactions_without_block_extensions() {
    let mut rng = TestRng::new();
    let evm_transaction = gen_evm_transaction(&mut rng);
    let mut acquisition = TransactionAcquisition::new_by_hash(vec![evm_transaction.hash()], false);
    let approvals_hashes = gen_approvals_hashes(&mut rng, std::iter::once(&evm_transaction));

    assert_eq!(
        acquisition.apply_approvals_hashes(&approvals_hashes),
        Err(Error::MissingBlockExtensions)
    );
}

#[test]
fn should_fetch_evm_transactions_by_content_id_once_block_extensions_are_applied() {
    let mut rng = TestRng::new();
    let evm_transaction = gen_evm_transaction(&mut rng);
    let mut acquisition = TransactionAcquisition::new_by_hash(vec![evm_transaction.hash()], false);
    let approvals_hashes = gen_approvals_hashes(&mut rng, std::iter::once(&evm_transaction));

    acquisition
        .apply_block_extensions(&gen_block_extensions(
            *approvals_hashes.block_hash(),
            std::iter::once(&evm_transaction),
        ))
        .unwrap();
    acquisition
        .apply_approvals_hashes(&approvals_hashes)
        .unwrap();

    assert_eq!(
        acquisition.next_needed_transaction(),
        Some(TransactionIdentifier::ById(evm_transaction.compute_id()))
    );
}
