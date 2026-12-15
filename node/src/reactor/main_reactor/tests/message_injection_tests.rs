use crate::{
    reactor::main_reactor::tests::{
        configs_override::ConfigsOverride, fixture::TestFixture, initial_stakes::InitialStakes,
    },
    testing::message_injector::MessageInjector,
    types::transaction::transaction_v1_builder::TransactionV1Builder,
};
use casper_types::{
    bytesrepr::{Bytes, ToBytes},
    BlockHash, Deploy, Digest, ExecutableDeployItem, InitiatorAddr, PricingMode, PublicKey,
    RuntimeArgs, SecretKey, TimeDiff, Timestamp, Transaction, TransactionArgs,
    TransactionEntryPoint, TransactionHash, TransactionScheduling, TransactionTarget, URef,
    DEFAULT_MAX_PAYMENT_MOTES, U512,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    str::FromStr,
    sync::Arc,
    time::Duration,
};

/// A valid transaction injected via gossip is accepted, stored, and executed.
#[tokio::test]
async fn gossip_injected_transaction_is_executed() {
    let mut fixture = TestFixture::new(
        InitialStakes::AllEqual {
            count: 2,
            stake: 100,
        },
        Some(
            ConfigsOverride::default()
                .with_minimum_era_height(5)
                .with_chain_name("gossip-injection-test".to_string()),
        ),
    )
    .await;

    let chainspec = Arc::clone(&fixture.chainspec);
    let chain_name = chainspec.network_config.name.clone();

    let alice_secret = Arc::clone(&fixture.node_contexts[0].secret_key);
    let bob_public = PublicKey::from(fixture.node_contexts[1].secret_key.as_ref());
    let p2p_addr = p2p_addr_of_node_zero(&fixture);

    let transaction = make_transfer(&chain_name, &alice_secret, bob_public, 2_500_000_000);
    let txn_hash = transaction.hash();

    // Wait for initial block finalization before injecting.
    fixture
        .run_until_block_height(1, Duration::from_secs(30))
        .await;
    let block_hash = tip_block_hash(&fixture);

    tokio::spawn(async move {
        let mut injector = MessageInjector::connect(p2p_addr, &chainspec).await;
        injector.gossip_transaction(transaction, block_hash).await;
    });

    fixture
        .run_until_executed_transaction(&txn_hash, Duration::from_secs(60))
        .await;
}

/// A transaction injected via gossip to one node propagates to the rest of the network and
/// is executed even though only one node received it directly.
#[tokio::test]
async fn gossip_injected_transaction_propagates_across_network() {
    let mut fixture = TestFixture::new(
        InitialStakes::AllEqual {
            count: 3,
            stake: 100,
        },
        Some(
            ConfigsOverride::default()
                .with_minimum_era_height(5)
                .with_chain_name("gossip-propagation-test".to_string()),
        ),
    )
    .await;

    let chainspec = Arc::clone(&fixture.chainspec);
    let chain_name = chainspec.network_config.name.clone();

    let alice_secret = Arc::clone(&fixture.node_contexts[0].secret_key);
    let bob_public = PublicKey::from(fixture.node_contexts[1].secret_key.as_ref());
    // Inject only into node 0; the other two nodes must receive it via gossip.
    let p2p_addr = p2p_addr_of_node_zero(&fixture);

    let transaction = make_transfer(&chain_name, &alice_secret, bob_public, 2_500_000_000);
    let txn_hash = transaction.hash();

    fixture
        .run_until_block_height(1, Duration::from_secs(30))
        .await;
    let block_hash = tip_block_hash(&fixture);

    tokio::spawn(async move {
        let mut injector = MessageInjector::connect(p2p_addr, &chainspec).await;
        injector.gossip_transaction(transaction, block_hash).await;
    });

    fixture
        .run_until_executed_transaction(&txn_hash, Duration::from_secs(60))
        .await;
}

/// Multiple transactions injected in sequence are all executed.
#[tokio::test]
async fn multiple_gossip_injected_transactions_are_all_executed() {
    let mut fixture = TestFixture::new(
        InitialStakes::AllEqual {
            count: 2,
            stake: 100,
        },
        Some(
            ConfigsOverride::default()
                .with_minimum_era_height(8)
                .with_chain_name("gossip-multi-injection-test".to_string()),
        ),
    )
    .await;

    let chainspec = Arc::clone(&fixture.chainspec);
    let chain_name = chainspec.network_config.name.clone();

    let alice_secret = Arc::clone(&fixture.node_contexts[0].secret_key);
    let bob_public = PublicKey::from(fixture.node_contexts[1].secret_key.as_ref());
    let p2p_addr = p2p_addr_of_node_zero(&fixture);

    let transactions: Vec<Transaction> = (0..3)
        .map(|i| {
            make_transfer(
                &chain_name,
                &alice_secret,
                bob_public.clone(),
                2_500_000_000 + 1_000_000 * i,
            )
        })
        .collect();
    let hashes: Vec<TransactionHash> = transactions.iter().map(|t| t.hash()).collect();

    fixture
        .run_until_block_height(1, Duration::from_secs(30))
        .await;
    let block_hash = tip_block_hash(&fixture);

    tokio::spawn(async move {
        let mut injector = MessageInjector::connect(p2p_addr, &chainspec).await;
        for transaction in transactions {
            injector.gossip_transaction(transaction, block_hash).await;
            // Small pause between injections so the gossip ID and item messages
            // don't interleave across transactions.
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    });

    for txn_hash in &hashes {
        fixture
            .run_until_executed_transaction(txn_hash, Duration::from_secs(60))
            .await;
    }
}

/// A second gossip injector opened on the same node while the first is still
/// connected is also able to deliver a transaction.
#[tokio::test]
async fn concurrent_message_injectors_both_succeed() {
    let mut fixture = TestFixture::new(
        InitialStakes::AllEqual {
            count: 2,
            stake: 100,
        },
        Some(
            ConfigsOverride::default()
                .with_minimum_era_height(5)
                .with_chain_name("gossip-concurrent-test".to_string()),
        ),
    )
    .await;

    let chainspec = Arc::clone(&fixture.chainspec);
    let chain_name = chainspec.network_config.name.clone();

    let alice_secret = Arc::clone(&fixture.node_contexts[0].secret_key);
    let bob_secret = Arc::clone(&fixture.node_contexts[1].secret_key);
    let bob_public = PublicKey::from(bob_secret.as_ref());
    let alice_public = PublicKey::from(alice_secret.as_ref());
    let p2p_addr = p2p_addr_of_node_zero(&fixture);

    let txn_a = make_transfer(
        &chain_name,
        &alice_secret,
        bob_public.clone(),
        2_500_000_000,
    );
    let txn_b = make_transfer(&chain_name, &bob_secret, alice_public, 2_500_000_000);
    let hash_a = txn_a.hash();
    let hash_b = txn_b.hash();

    fixture
        .run_until_block_height(1, Duration::from_secs(30))
        .await;
    let block_hash = tip_block_hash(&fixture);

    let chainspec_b = Arc::clone(&chainspec);
    tokio::spawn(async move {
        let mut injector_a = MessageInjector::connect(p2p_addr, &chainspec).await;
        injector_a.gossip_transaction(txn_a, block_hash).await;
    });
    tokio::spawn(async move {
        let mut injector_b = MessageInjector::connect(p2p_addr, &chainspec_b).await;
        injector_b.gossip_transaction(txn_b, block_hash).await;
    });

    fixture
        .run_until_executed_transaction(&hash_a, Duration::from_secs(60))
        .await;
    fixture
        .run_until_executed_transaction(&hash_b, Duration::from_secs(60))
        .await;
}

#[tokio::test]
async fn injected_system_transaction_is_not_executed() {
    let mut fixture = TestFixture::new(
        InitialStakes::AllEqual {
            count: 2,
            stake: 100,
        },
        Some(
            ConfigsOverride::default()
                .with_minimum_era_height(5)
                .with_chain_name("gossip-injection-test".to_string()),
        ),
    )
    .await;

    let chainspec = Arc::clone(&fixture.chainspec);
    let chain_name = chainspec.network_config.name.clone();

    let alice_secret = Arc::clone(&fixture.node_contexts[0].secret_key);
    let bob_public = PublicKey::from(fixture.node_contexts[1].secret_key.as_ref());
    let p2p_addr = p2p_addr_of_node_zero(&fixture);

    let transaction = make_transfer_with_initiator_addr(
        &chain_name,
        &alice_secret,
        bob_public,
        2_500_000_000,
        InitiatorAddr::PublicKey(PublicKey::System),
    );
    let txn_hash = transaction.hash();

    fixture
        .run_until_block_height(1, Duration::from_secs(30))
        .await;
    let block_hash = tip_block_hash(&fixture);

    tokio::spawn(async move {
        let mut injector = MessageInjector::connect(p2p_addr, &chainspec).await;
        injector.gossip_transaction(transaction, block_hash).await;
    });

    fixture
        .run_until_block_height(4, Duration::from_secs(30))
        .await;
    // The transaction should not have been executed
    assert!(fixture
        .maybe_transaction_execution_result(&txn_hash)
        .is_none())
}

/// Regression for CVE: Remote Node/Chain Halt via Unbounded CLType Deserialization Recursion.
///
/// A peer sends `GetResponse { tag: LegacyDeploy, serialized_item }` where `serialized_item`
/// contains a `Deploy` with 200,000-deep nested `CLType::Option` in its runtime args.
/// The bincode implementation used for deserializing this message would panic on stack overflow.
#[tokio::test]
async fn bincode_deep_cltype_legacy_deploy_should_not_crash_node() {
    let mut fixture = TestFixture::new(
        InitialStakes::AllEqual {
            count: 2,
            stake: 100,
        },
        Some(
            ConfigsOverride::default()
                .with_minimum_era_height(5)
                .with_chain_name("bincode-attack-test".to_string()),
        ),
    )
    .await;

    let chainspec = Arc::clone(&fixture.chainspec);
    let p2p_addr = p2p_addr_of_node_zero(&fixture);
    let fut = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let mut injector = MessageInjector::connect(p2p_addr, &chainspec).await;
        injector
            .send_legacy_deploy_get_response_with_deep_cltype()
            .await
    });

    // Keep the fixture alive so the node is up when the attack packet arrives.
    // The process should not abort - albeit it should not process the legacy deploy
    fixture
        .run_until_consensus_in_era(casper_types::EraId::new(5), Duration::from_secs(120))
        .await;
    let hash = fut.await.unwrap();
    assert!(fixture
        .maybe_transaction_execution_result(&TransactionHash::Deploy(hash))
        .is_none());
}

/// Regression test that shows a previous vector of attack on the node. In that attak vector
/// gossiping a legacy `Deploy` with a payment amount larger than `u64::MAX` could crash a node.
#[tokio::test]
async fn gossip_injected_deploy_with_oversized_payment_amount_does_not_crash_node() {
    let mut fixture = TestFixture::new(
        InitialStakes::AllEqual {
            count: 2,
            stake: 100,
        },
        Some(
            ConfigsOverride::default()
                .with_minimum_era_height(5)
                .with_chain_name("oversized-payment-amount-test".to_string()),
        ),
    )
    .await;

    let chainspec = Arc::clone(&fixture.chainspec);
    let chain_name = chainspec.network_config.name.clone();

    let alice_secret = Arc::clone(&fixture.node_contexts[0].secret_key);
    let bob_public = PublicKey::from(fixture.node_contexts[1].secret_key.as_ref());
    let p2p_addr = p2p_addr_of_node_zero(&fixture);

    let malicious_deploy = make_deploy_with_oversized_payment_amount(&chain_name, &alice_secret);
    let follow_up_transfer = make_transfer(&chain_name, &alice_secret, bob_public, 2_500_000_000);
    let follow_up_hash = follow_up_transfer.hash();

    // Wait for initial block finalization before injecting.
    fixture
        .run_until_block_height(1, Duration::from_secs(30))
        .await;
    let block_hash = tip_block_hash(&fixture);

    tokio::spawn(async move {
        let mut injector = MessageInjector::connect(p2p_addr, &chainspec).await;
        injector
            .gossip_transaction(malicious_deploy, block_hash)
            .await;
        injector
            .gossip_transaction(follow_up_transfer, block_hash)
            .await;
    });

    // If the malicious deploy had crashed the reactor, this would never resolve.
    fixture
        .run_until_executed_transaction(&follow_up_hash, Duration::from_secs(60))
        .await;
}

/// Regression test - passing a bytesrepr args in transaction_args and injecting it as if it was a
/// fetched transaction used to trickle all the way down to the execution engine and translate into
/// a fatal! that would kill the node. Currently the flow forces a TransactionAcceptor run which
/// will reject the proposal.
#[tokio::test]
async fn injected_proposed_transaction_with_bytesrepr_args_does_not_halt_node() {
    let mut fixture = TestFixture::new(
        InitialStakes::AllEqual {
            count: 2,
            stake: 100,
        },
        Some(
            ConfigsOverride::default()
                .with_minimum_era_height(5)
                .with_chain_name("bytesrepr-native-args-test".to_string()),
        ),
    )
    .await;

    let chainspec = Arc::clone(&fixture.chainspec);
    let chain_name = chainspec.network_config.name.clone();

    let alice_secret = Arc::clone(&fixture.node_contexts[0].secret_key);
    let bob_public = PublicKey::from(fixture.node_contexts[1].secret_key.as_ref());
    let p2p_addr = p2p_addr_of_node_zero(&fixture);

    let malformed_burn = make_burn_with_bytesrepr_args(&chain_name, &alice_secret);
    let malformed_hash = malformed_burn.hash();

    let follow_up_transfer = make_transfer(&chain_name, &alice_secret, bob_public, 2_500_000_000);
    let follow_up_hash = follow_up_transfer.hash();

    fixture
        .run_until_block_height(1, Duration::from_secs(30))
        .await;
    let block_hash = tip_block_hash(&fixture);

    tokio::spawn(async move {
        let mut injector = MessageInjector::connect(p2p_addr, &chainspec).await;
        injector
            .send_proposed_transaction_get_response(malformed_burn)
            .await;
        // Give the node time to process (and, pre-fix, fatal on) the malformed transaction
        // before proving liveness with a legitimate follow-up.
        tokio::time::sleep(Duration::from_millis(500)).await;
        injector
            .gossip_transaction(follow_up_transfer, block_hash)
            .await;
    });

    // If the malformed transaction had reached block execution, the node would `fatal!` and
    // this would never resolve.
    fixture
        .run_until_executed_transaction(&follow_up_hash, Duration::from_secs(60))
        .await;

    // The malformed transaction itself must never be executed.
    assert!(fixture
        .maybe_transaction_execution_result(&malformed_hash)
        .is_none());
}

#[tokio::test]
async fn injected_proposed_transaction_with_oversize_args_does_not_get_executed() {
    let mut fixture = TestFixture::new(
        InitialStakes::AllEqual {
            count: 2,
            stake: 100,
        },
        Some(
            ConfigsOverride::default()
                .with_minimum_era_height(5)
                .with_chain_name("oversize-native-txn-v1".to_string()),
        ),
    )
    .await;

    let chainspec = Arc::clone(&fixture.chainspec);
    let chain_name = chainspec.network_config.name.clone();

    let alice_secret = Arc::clone(&fixture.node_contexts[0].secret_key);
    let alice_public = PublicKey::from(fixture.node_contexts[0].secret_key.as_ref());
    let bob_public = PublicKey::from(fixture.node_contexts[1].secret_key.as_ref());
    let p2p_addr = p2p_addr_of_node_zero(&fixture);

    let malformed_burn = build_transfer_with_oversized(
        &chain_name,
        InitiatorAddr::PublicKey(alice_public),
        None,
        &alice_secret,
    );
    let malformed_hash = malformed_burn.hash();

    let follow_up_transfer = make_transfer(&chain_name, &alice_secret, bob_public, 2_500_000_000);
    let follow_up_hash = follow_up_transfer.hash();

    fixture
        .run_until_block_height(1, Duration::from_secs(30))
        .await;
    let block_hash = tip_block_hash(&fixture);

    tokio::spawn(async move {
        let mut injector = MessageInjector::connect(p2p_addr, &chainspec).await;
        injector
            .send_proposed_transaction_get_response(malformed_burn)
            .await;
        // Give the node time to process (and, pre-fix, fatal on) the malformed transaction
        // before proving liveness with a legitimate follow-up.
        tokio::time::sleep(Duration::from_millis(500)).await;
        injector
            .gossip_transaction(follow_up_transfer, block_hash)
            .await;
    });

    // If the malformed transaction had reached block execution, the node would `fatal!` and
    // this would never resolve.
    fixture
        .run_until_executed_transaction(&follow_up_hash, Duration::from_secs(60))
        .await;

    // The malformed transaction itself must never be executed.
    assert!(fixture
        .maybe_transaction_execution_result(&malformed_hash)
        .is_none());
}

/// Returns a signed native transfer `Transaction`.
fn make_transfer(
    chain_name: &str,
    from_secret: &SecretKey,
    to_public: PublicKey,
    amount: u64,
) -> Transaction {
    let from_public = PublicKey::from(from_secret);
    let initiator_addr = InitiatorAddr::PublicKey(from_public);
    let mut txn = make_transfer_with_initiator_addr(
        chain_name,
        from_secret,
        to_public,
        amount,
        initiator_addr,
    );
    txn.sign(from_secret);
    txn
}

fn make_transfer_with_initiator_addr(
    chain_name: &str,
    from_secret: &SecretKey,
    to_public: PublicKey,
    amount: u64,
    initiator_addr: InitiatorAddr,
) -> Transaction {
    let mut txn = Transaction::from(
        TransactionV1Builder::new_transfer(U512::from(amount), None, to_public, None)
            .expect("should build transfer args")
            .with_chain_name(chain_name)
            .with_initiator_addr(initiator_addr)
            .with_pricing_mode(PricingMode::PaymentLimited {
                payment_amount: 2_500_000_000,
                gas_price_tolerance: 1,
                standard_payment: true,
            })
            .with_ttl(TimeDiff::from_seconds(3600))
            .build()
            .expect("should build transaction"),
    );
    txn.sign(from_secret);
    txn
}

fn p2p_addr_of_node_zero(fixture: &TestFixture) -> SocketAddr {
    p2p_addr_of_node(fixture, 0)
}

fn p2p_addr_of_node(fixture: &TestFixture, index: usize) -> SocketAddr {
    SocketAddr::from_str(&fixture.node_contexts[index].config.network.bind_address)
        .expect("should parse node P2P bind address")
}

/// Returns the hash of node 0's current highest complete block, for use as the (real,
/// already-finalized) `block_hash` a `GossipedTransaction` claims to have been verified
/// against.
fn tip_block_hash(fixture: &TestFixture) -> BlockHash {
    *fixture.highest_complete_block().hash()
}

/// Returns a signed native MINT-lane BURN `Transaction` whose args are the `Bytesrepr`
/// variant of `TransactionArgs` instead of the `Named` variant the MINT/AUCTION lanes
/// require. `MetaTransactionV1::as_named()` yields `None` for such a transaction, which is
/// exactly what `contract_runtime::operations` unwraps with a hard `?` during native-lane
/// dispatch.
fn make_burn_with_bytesrepr_args(chain_name: &str, secret_key: &SecretKey) -> Transaction {
    let txn_v1 = TransactionV1Builder::new_burn(U512::from(5_000_000_000u64), None)
        .expect("should build burn args")
        .with_transaction_args(TransactionArgs::Bytesrepr(Bytes::from(vec![1u8, 2, 3])))
        .with_chain_name(chain_name)
        .with_pricing_mode(PricingMode::PaymentLimited {
            payment_amount: 5_000_000_000,
            gas_price_tolerance: 1,
            standard_payment: true,
        })
        .with_ttl(TimeDiff::from_seconds(3600))
        .with_secret_key(secret_key)
        .build()
        .expect("should build transaction");
    Transaction::from(txn_v1)
}

fn build_transfer_with_oversized(
    chain_name: &str,
    initiator_addr: InitiatorAddr,
    source: Option<URef>,
    signer: &SecretKey,
) -> Transaction {
    // Normal funding and forged drain use the same TransactionV1 native transfer shape.
    let mut runtime_args = RuntimeArgs::new();
    if let Some(source) = source {
        runtime_args
            .insert("source", source)
            .expect("failed to insert source arg: {err:?}");
    }

    let target_args = Bytes::from(vec![0u8; (1024 * 3) as usize]);

    runtime_args
        .insert("target", target_args)
        .expect("failed to insert target arg: {err:?}");
    runtime_args
        .insert("amount", U512::from(5_000_000_000u64))
        .expect("couldnt insert amount");

    let mut fields = BTreeMap::new();
    fields.insert(
        0,
        Bytes::from(
            TransactionArgs::Named(runtime_args)
                .to_bytes()
                .expect("must get bytes"),
        ),
    );
    fields.insert(
        1,
        Bytes::from(
            TransactionTarget::Native
                .to_bytes()
                .expect("must get bytes"),
        ),
    );
    fields.insert(
        2,
        Bytes::from(
            TransactionEntryPoint::Transfer
                .to_bytes()
                .expect("must get bytes"),
        ),
    );
    fields.insert(
        3,
        Bytes::from(
            TransactionScheduling::Standard
                .to_bytes()
                .expect("must get bytes"),
        ),
    );

    // Standard payment charges the claimed initiator's main purse.
    let payload = casper_types::TransactionV1Payload::new(
        chain_name.to_string(),
        Timestamp::now(),
        TimeDiff::from_seconds(3600),
        PricingMode::PaymentLimited {
            payment_amount: DEFAULT_MAX_PAYMENT_MOTES,
            gas_price_tolerance: 1,
            standard_payment: true,
        },
        initiator_addr,
        fields,
    );
    let hash = Digest::hash(payload.to_bytes().expect("must get bytes"));
    let mut txn = casper_types::TransactionV1::new(hash.into(), payload, BTreeSet::new());
    txn.sign(signer);
    Transaction::from_v1(txn)
}

/// Returns a signed legacy `Deploy`-based `Transaction` whose payment amount (a `U512` runtime
/// arg) is larger than `u64::MAX`.
fn make_deploy_with_oversized_payment_amount(
    chain_name: &str,
    account_secret: &SecretKey,
) -> Transaction {
    let payment = ExecutableDeployItem::new_standard_payment(U512::MAX);
    let session =
        ExecutableDeployItem::new_module_bytes(Default::default(), RuntimeArgs::default());
    let deploy = Deploy::new_signed(
        Timestamp::now(),
        TimeDiff::from_seconds(3600),
        1,
        vec![],
        chain_name.to_string(),
        payment,
        session,
        account_secret,
        None,
    );
    Transaction::from(deploy)
}
