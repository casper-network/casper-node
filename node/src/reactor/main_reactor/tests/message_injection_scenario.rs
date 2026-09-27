use casper_types::{testing::TestRng, U512};

use crate::reactor::main_reactor::tests::{
    transaction_scenario::{
        asertions::{BalanceChange, PublicKeyBalanceChange, TransactionSuccessful},
        utils::TestScenarioBuilder,
    },
    transactions::CHARLIE_PUBLIC_KEY,
};

const TRANSFER_AMOUNT: u64 = 2_500_000_000;

/// Impersonates an active validator as a Zug round leader: the injector sends a signed block
/// proposal (with the leader's echo) for one of that validator's rounds, then answers the honest
/// node's follow-up fetch with a valid, correctly-signed transaction.
///
/// Everything about the proposed block and its transaction is legitimate (real leader key, real
/// chain name, funded initiator); the only unusual thing is that the proposal originates from the
/// injector rather than the (stopped) validator's own node. The honest node should therefore
/// fetch the transaction, accept it, finalize the block, and credit the recipient.
#[tokio::test]
async fn injected_consensus_proposal_with_valid_transaction_is_added_to_chain() {
    let mut rng = TestRng::new();
    let mut scenario = TestScenarioBuilder::new()
        .with_message_injection()
        .build(&mut rng)
        .await;
    scenario.setup().await.unwrap();

    let chain_name = scenario.chain_name();
    let hash = scenario
        .inject_transfer_proposal(&CHARLIE_PUBLIC_KEY, TRANSFER_AMOUNT, &chain_name)
        .await
        .unwrap();

    // The transaction executed successfully and credited the recipient with exactly the amount.
    scenario.assert(TransactionSuccessful::new(hash)).await;
    scenario
        .assert(PublicKeyBalanceChange::new(
            CHARLIE_PUBLIC_KEY.clone(),
            BalanceChange::Up(U512::from(TRANSFER_AMOUNT)),
            BalanceChange::Up(U512::from(TRANSFER_AMOUNT)),
        ))
        .await;
}

/// The foreign-chain counterpart: the injected proposal is well-formed and carries a validly
/// signed transaction, but that transaction's `chain_name` is for a different chain than the one
/// the network runs. When the honest node fetches the transaction to validate the proposal, its
/// transaction acceptor must reject it on the chain-name check, so the proposal cannot be
/// validated, the transaction never reaches a block, and no funds move.
#[tokio::test]
async fn injected_consensus_proposal_with_foreign_chain_transaction_is_rejected() {
    let mut rng = TestRng::new();
    let mut scenario = TestScenarioBuilder::new()
        .with_message_injection()
        .build(&mut rng)
        .await;
    scenario.setup().await.unwrap();

    let hash = scenario
        .inject_transfer_proposal(
            &CHARLIE_PUBLIC_KEY,
            TRANSFER_AMOUNT,
            "some-other-casper-chain",
        )
        .await
        .unwrap();

    // The acceptor rejected it on the chain-name check, so it never executed...
    assert!(
        scenario.transaction_was_rejected(&hash),
        "the honest node's transaction acceptor should have rejected the foreign-chain transaction",
    );
    assert!(
        !scenario.transaction_was_executed(&hash),
        "a rejected foreign-chain transaction must never be added to the chain",
    );
    // ...and, crucially, no funds moved.
    scenario
        .assert(PublicKeyBalanceChange::new(
            CHARLIE_PUBLIC_KEY.clone(),
            BalanceChange::Up(U512::zero()),
            BalanceChange::Up(U512::zero()),
        ))
        .await;
}
