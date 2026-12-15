use std::{collections::BTreeSet, iter};

use prometheus::Registry;
use rand::{seq::SliceRandom, Rng};

use super::*;
use crate::{
    components::consensus::BlockContext,
    effect::announcements::TransactionBufferAnnouncement::{self, TransactionsExpired},
    effect::requests::TransactionBufferRequest,
    reactor::{EventQueueHandle, QueueKind, Scheduler},
    testing::LARGE_WASM_LANE_ID,
    types::{
        transaction::reservation::test_utils::{evm_address, signed_evm_transaction},
        BlockPayload, NonceMismatch, Reservation,
    },
    types::{transaction::transaction_v1_builder::TransactionV1Builder, FinalizedBlock},
    utils,
};
use casper_types::{
    testing::TestRng, Deploy, EraId, EvmConfig, SecretKey, TestBlockBuilder, TimeDiff, Transaction,
    TransactionConfig, TransactionLaneDefinition, TransactionV1Config,
    DEFAULT_LARGE_TRANSACTION_GAS_LIMIT,
};

const ERA_ONE: EraId = EraId::new(1u64);
const GAS_PRICE_TOLERANCE: u8 = 1;
const DEFAULT_MINIMUM_GAS_PRICE: u8 = 1;

fn get_appendable_block(
    rng: &mut TestRng,
    transaction_buffer: &mut TransactionBuffer,
    categories: impl Iterator<Item = u8>,
    transaction_limit: usize,
) {
    let transactions: Vec<_> = categories
        .take(transaction_limit)
        .map(|category| create_valid_transaction(rng, category, None, None))
        .collect();
    transactions
        .iter()
        .for_each(|transaction| transaction_buffer.register_transaction(transaction.clone(), None));
    assert_container_sizes(transaction_buffer, transactions.len(), 0, 0);

    // now check how many transfers were added in the block; should not exceed the config limits.
    let timestamp = Timestamp::now();
    let expiry = timestamp.saturating_add(TimeDiff::from_seconds(1));
    let appendable_block = transaction_buffer.appendable_block(Timestamp::now(), ERA_ONE, expiry);
    assert!(appendable_block.transaction_hashes().len() <= transaction_limit);
    assert_eq!(transaction_buffer.hold.len(), 1);
    assert_container_sizes(
        transaction_buffer,
        transactions.len(),
        0,
        appendable_block.transaction_hashes().len(),
    );
}

// Generates valid transactions
fn create_valid_transaction(
    rng: &mut TestRng,
    transaction_lane: u8,
    strict_timestamp: Option<Timestamp>,
    with_ttl: Option<TimeDiff>,
) -> Transaction {
    let transaction_ttl = match with_ttl {
        Some(ttl) => ttl,
        None => TimeDiff::from_seconds(rng.gen_range(30..100)),
    };
    let transaction_timestamp = match strict_timestamp {
        Some(timestamp) => timestamp,
        None => Timestamp::now(),
    };

    match transaction_lane {
        transaction_lane if transaction_lane == MINT_LANE_ID => {
            if rng.gen() {
                let transaction_v1 =
                    TransactionV1Builder::new_random_with_category_and_timestamp_and_ttl(
                        rng,
                        MINT_LANE_ID,
                        strict_timestamp,
                        with_ttl,
                    )
                    .build()
                    .unwrap();
                Transaction::V1(transaction_v1)
            } else {
                Transaction::Deploy(Deploy::random_valid_native_transfer_with_timestamp_and_ttl(
                    rng,
                    transaction_timestamp,
                    transaction_ttl,
                ))
            }
        }
        transaction_lane if transaction_lane == INSTALL_UPGRADE_LANE_ID => Transaction::V1(
            TransactionV1Builder::new_random_with_category_and_timestamp_and_ttl(
                rng,
                INSTALL_UPGRADE_LANE_ID,
                strict_timestamp,
                with_ttl,
            )
            .build()
            .unwrap(),
        ),
        transaction_lane if transaction_lane == AUCTION_LANE_ID => Transaction::V1(
            TransactionV1Builder::new_random_with_category_and_timestamp_and_ttl(
                rng,
                AUCTION_LANE_ID,
                strict_timestamp,
                with_ttl,
            )
            .build()
            .unwrap(),
        ),
        _ => {
            if rng.gen() {
                Transaction::Deploy(match (strict_timestamp, with_ttl) {
                    (Some(timestamp), Some(ttl)) if Timestamp::now() > timestamp + ttl => {
                        Deploy::random_expired_deploy(rng)
                    }
                    _ => Deploy::random_with_valid_session_package_by_name(rng),
                })
            } else {
                Transaction::V1(
                    TransactionV1Builder::new_random_with_category_and_timestamp_and_ttl(
                        rng,
                        LARGE_WASM_LANE_ID,
                        strict_timestamp,
                        with_ttl,
                    )
                    .build()
                    .unwrap(),
                )
            }
        }
    }
}

/// Checks sizes of the transaction_buffer containers. Also checks the metrics recorded.
#[track_caller]
fn assert_container_sizes(
    transaction_buffer: &TransactionBuffer,
    expected_buffer: usize,
    expected_dead: usize,
    expected_held: usize,
) {
    assert_eq!(
        transaction_buffer.buffer.len(),
        expected_buffer,
        "buffer.len {} != expected {}",
        transaction_buffer.buffer.len(),
        expected_buffer
    );
    assert_eq!(
        transaction_buffer.dead.len(),
        expected_dead,
        "dead.len {} != expected {}",
        transaction_buffer.dead.len(),
        expected_dead
    );
    let hold_len = transaction_buffer
        .hold
        .values()
        .map(|transactions| transactions.len())
        .sum::<usize>();
    assert_eq!(
        hold_len, expected_held,
        "hold.len {} != expected {}",
        hold_len, expected_held,
    );
    assert_eq!(
        transaction_buffer.metrics.total_transactions.get(),
        expected_buffer as i64,
        "metrics total {} != expected {}",
        transaction_buffer.metrics.total_transactions.get(),
        expected_buffer,
    );
    assert_eq!(
        transaction_buffer.metrics.held_transactions.get(),
        expected_held as i64,
        "metrics held {} != expected {}",
        transaction_buffer.metrics.held_transactions.get(),
        expected_held,
    );
    assert_eq!(
        transaction_buffer.metrics.dead_transactions.get(),
        expected_dead as i64,
        "metrics dead {} != expected {}",
        transaction_buffer.metrics.dead_transactions.get(),
        expected_dead,
    );
}

const fn all_categories() -> [u8; 4] {
    [
        MINT_LANE_ID,
        INSTALL_UPGRADE_LANE_ID,
        AUCTION_LANE_ID,
        LARGE_WASM_LANE_ID,
    ]
}

#[test]
fn register_transaction_and_check_size() {
    let mut rng = TestRng::new();
    let chainspec = Chainspec::default();
    for category in all_categories() {
        let mut transaction_buffer = TransactionBuffer::new(
            Arc::new(chainspec.clone()),
            Config::default(),
            &Registry::new(),
        )
        .unwrap();

        // Try to register valid transactions
        let num_valid_transactions: usize = rng.gen_range(50..500);
        let valid_transactions: Vec<_> = (0..num_valid_transactions)
            .map(|_| create_valid_transaction(&mut rng, category, None, None))
            .collect();
        valid_transactions.iter().for_each(|transaction| {
            transaction_buffer.register_transaction(transaction.clone(), None)
        });
        assert_container_sizes(&transaction_buffer, valid_transactions.len(), 0, 0);

        // Try to register a duplicate transaction
        let duplicate_transaction = valid_transactions
            .get(rng.gen_range(0..num_valid_transactions))
            .unwrap()
            .clone();
        transaction_buffer.register_transaction(duplicate_transaction.clone(), None);
        assert_container_sizes(&transaction_buffer, valid_transactions.len(), 0, 0);

        // Insert transaction without footprint
        let bad_transaction = {
            let mut deploy = Deploy::random_valid_native_transfer(&mut rng);
            deploy.invalidate();
            Transaction::from(deploy)
        };
        assert!(bad_transaction.verify().is_err());
        transaction_buffer.register_transaction(bad_transaction, None);
        assert_container_sizes(&transaction_buffer, valid_transactions.len(), 0, 0);
    }
}

#[test]
fn register_block_with_valid_transactions() {
    let mut rng = TestRng::new();

    for category in all_categories() {
        let mut transaction_buffer = TransactionBuffer::new(
            Arc::new(Chainspec::default()),
            Config::default(),
            &Registry::new(),
        )
        .unwrap();

        let txns: Vec<_> = (0..10)
            .map(|_| create_valid_transaction(&mut rng, category, None, None))
            .collect();
        let era_id = EraId::new(rng.gen_range(0..6));
        let height = era_id.value() * 10 + rng.gen_range(0..10);
        let is_switch = rng.gen_bool(0.1);
        let block = TestBlockBuilder::new()
            .era(era_id)
            .height(height)
            .switch_block(is_switch)
            .transactions(&txns)
            .build(&mut rng);

        transaction_buffer.register_block(&block, None);
        assert_container_sizes(&transaction_buffer, txns.len(), txns.len(), 0);
    }
}

#[test]
fn register_finalized_block_with_valid_transactions() {
    let mut rng = TestRng::new();

    for category in all_categories() {
        let mut transaction_buffer = TransactionBuffer::new(
            Arc::new(Chainspec::default()),
            Config::default(),
            &Registry::new(),
        )
        .unwrap();

        let txns: Vec<_> = (0..10)
            .map(|_| create_valid_transaction(&mut rng, category, None, None))
            .collect();
        let block = FinalizedBlock::random(&mut rng, &txns);

        let reactor = MockReactor::new();
        let effect_builder =
            EffectBuilder::new(EventQueueHandle::without_shutdown(reactor.scheduler));
        let _ = transaction_buffer.register_block_finalized(effect_builder, &block);
        assert_container_sizes(&transaction_buffer, txns.len(), txns.len(), 0);
    }
}

#[test]
fn get_proposable_transactions() {
    let mut rng = TestRng::new();

    for category in all_categories() {
        let mut transaction_buffer = TransactionBuffer::new(
            Arc::new(Chainspec::default()),
            Config::default(),
            &Registry::new(),
        )
        .unwrap();

        transaction_buffer
            .prices
            .insert(ERA_ONE, DEFAULT_MINIMUM_GAS_PRICE);

        // populate transaction buffer with some transactions
        let transactions: Vec<_> = (0..50)
            .map(|_| create_valid_transaction(&mut rng, category, None, None))
            .collect();
        transactions.iter().for_each(|transaction| {
            transaction_buffer.register_transaction(transaction.clone(), None)
        });
        assert_container_sizes(&transaction_buffer, transactions.len(), 0, 0);

        // Create a block with some transactions and register it with the transaction_buffer
        let block_transactions: Vec<_> = (0..10)
            .map(|_| create_valid_transaction(&mut rng, category, None, None))
            .collect();
        let txns: Vec<_> = block_transactions.to_vec();
        let block = FinalizedBlock::random(&mut rng, &txns);
        let reactor = MockReactor::new();
        let effect_builder =
            EffectBuilder::new(EventQueueHandle::without_shutdown(reactor.scheduler));
        let _ = transaction_buffer.register_block_finalized(effect_builder, &block);
        assert_container_sizes(
            &transaction_buffer,
            transactions.len() + block_transactions.len(),
            block_transactions.len(),
            0,
        );

        // Check which transactions are proposable. Should return the transactions that were not
        // included in the block since those should be dead.
        let proposable: Vec<_> = transaction_buffer
            .proposable(DEFAULT_MINIMUM_GAS_PRICE)
            .collect();
        assert_eq!(proposable.len(), transactions.len());
        let proposable_transaction_hashes: HashSet<_> =
            proposable.iter().map(|(th, _)| *th).collect();
        for transaction in transactions.iter() {
            assert!(proposable_transaction_hashes.contains(&transaction.hash()));
        }

        // Get an appendable block. This should put the deploys on hold.
        let timestamp = Timestamp::now();
        let expiry = timestamp.saturating_add(TimeDiff::from_seconds(1));
        let appendable_block =
            transaction_buffer.appendable_block(Timestamp::now(), ERA_ONE, expiry);
        assert_eq!(transaction_buffer.hold.len(), 1);
        assert_container_sizes(
            &transaction_buffer,
            transactions.len() + block_transactions.len(),
            block_transactions.len(),
            appendable_block.transaction_hashes().len(),
        );

        // Check that held blocks are not proposable
        let proposable: Vec<_> = transaction_buffer
            .proposable(DEFAULT_MINIMUM_GAS_PRICE)
            .collect();
        assert_eq!(
            proposable.len(),
            transactions.len() - appendable_block.transaction_hashes().len()
        );
        for transaction in proposable {
            assert!(!appendable_block
                .transaction_hashes()
                .contains(transaction.0));
        }
    }
}

#[test]
fn get_appendable_block_when_transfers_are_of_one_lane() {
    let mut rng = TestRng::new();

    let transaction_v1_config =
        TransactionV1Config::default().with_count_limits(Some(200), Some(0), Some(0), Some(10));

    let transaction_config = TransactionConfig {
        block_max_approval_count: 210,
        block_gas_limit: u64::MAX, // making sure this test does not hit gas limit first
        transaction_v1_config,
        ..Default::default()
    };

    let chainspec = Arc::new(Chainspec {
        transaction_config: transaction_config.clone(),
        ..Default::default()
    });
    let mut transaction_buffer =
        TransactionBuffer::new(chainspec, Config::default(), &Registry::new()).unwrap();

    transaction_buffer
        .prices
        .insert(ERA_ONE, DEFAULT_MINIMUM_GAS_PRICE);
    get_appendable_block(
        &mut rng,
        &mut transaction_buffer,
        iter::repeat_with(|| MINT_LANE_ID),
        transaction_config
            .transaction_v1_config
            .get_max_transaction_count(MINT_LANE_ID) as usize
            + 50,
    );
}

#[test]
fn get_appendable_block_when_transfers_are_both_legacy_and_v1() {
    let mut rng = TestRng::new();

    let transaction_v1_config =
        TransactionV1Config::default().with_count_limits(Some(200), Some(0), Some(0), Some(10));

    let transaction_config = TransactionConfig {
        block_max_approval_count: 210,
        block_gas_limit: u64::MAX, // making sure this test does not hit gas limit first
        transaction_v1_config,
        ..Default::default()
    };

    let chainspec = Arc::new(Chainspec {
        transaction_config: transaction_config.clone(),
        ..Default::default()
    });

    let mut transaction_buffer =
        TransactionBuffer::new(chainspec, Config::default(), &Registry::new()).unwrap();

    transaction_buffer
        .prices
        .insert(ERA_ONE, DEFAULT_MINIMUM_GAS_PRICE);
    get_appendable_block(
        &mut rng,
        &mut transaction_buffer,
        vec![MINT_LANE_ID].into_iter(),
        transaction_config
            .transaction_v1_config
            .get_max_transaction_count(MINT_LANE_ID) as usize
            + 50,
    );
}

#[test]
fn get_appendable_block_when_standards_are_of_one_lane() {
    let large_lane_id: u8 = 3;
    let mut rng = TestRng::new();

    let transaction_v1_config =
        TransactionV1Config::default().with_count_limits(Some(200), Some(0), Some(0), Some(10));

    let transaction_config = TransactionConfig {
        block_max_approval_count: 210,
        block_gas_limit: u64::MAX, // making sure this test does not hit gas limit first
        transaction_v1_config,
        ..Default::default()
    };

    let chainspec = Arc::new(Chainspec {
        transaction_config: transaction_config.clone(),
        ..Default::default()
    });
    let mut transaction_buffer =
        TransactionBuffer::new(chainspec, Config::default(), &Registry::new()).unwrap();
    transaction_buffer
        .prices
        .insert(ERA_ONE, DEFAULT_MINIMUM_GAS_PRICE);
    get_appendable_block(
        &mut rng,
        &mut transaction_buffer,
        iter::repeat_with(|| large_lane_id),
        transaction_config
            .transaction_v1_config
            .get_max_transaction_count(large_lane_id) as usize
            + 50,
    );
}

#[test]
fn get_appendable_block_when_standards_are_both_legacy_and_v1() {
    let large_lane_id: u8 = 3;
    let mut rng = TestRng::new();

    let transaction_v1_config =
        TransactionV1Config::default().with_count_limits(Some(200), Some(0), Some(0), Some(10));

    let transaction_config = TransactionConfig {
        block_max_approval_count: 210,
        block_gas_limit: u64::MAX, // making sure this test does not hit gas limit first
        transaction_v1_config,
        ..Default::default()
    };

    let chainspec = Arc::new(Chainspec {
        transaction_config: transaction_config.clone(),
        ..Default::default()
    });

    let mut transaction_buffer =
        TransactionBuffer::new(chainspec, Config::default(), &Registry::new()).unwrap();

    transaction_buffer
        .prices
        .insert(ERA_ONE, DEFAULT_MINIMUM_GAS_PRICE);

    get_appendable_block(
        &mut rng,
        &mut transaction_buffer,
        vec![MINT_LANE_ID].into_iter(),
        transaction_config
            .transaction_v1_config
            .get_max_transaction_count(large_lane_id) as usize
            + 5,
    );
}

#[test]
fn block_fully_saturated() {
    let mut rng = TestRng::new();

    let max_transfers = rng.gen_range(0..20);
    let max_staking = rng.gen_range(0..20);
    let max_install_upgrade = rng.gen_range(0..20);
    let max_standard = rng.gen_range(0..20);

    let total_allowed = max_transfers + max_staking + max_install_upgrade + max_standard;

    let transaction_v1_config = TransactionV1Config::default().with_count_limits(
        Some(max_transfers),
        Some(max_staking),
        Some(max_install_upgrade),
        Some(max_standard),
    );

    let transaction_config = TransactionConfig {
        transaction_v1_config,
        block_max_approval_count: 210,
        block_gas_limit: u64::MAX, // making sure this test does not hit gas limit first
        ..Default::default()
    };

    let chainspec = Chainspec {
        transaction_config,
        ..Default::default()
    };

    let mut transaction_buffer =
        TransactionBuffer::new(Arc::new(chainspec), Config::default(), &Registry::new()).unwrap();

    transaction_buffer
        .prices
        .insert(ERA_ONE, DEFAULT_MINIMUM_GAS_PRICE);

    // Try to register 10 more transactions per each category as allowed by the config.
    let (transfers, stakings, install_upgrades, standards) = generate_and_register_transactions(
        &mut transaction_buffer,
        max_transfers + 20,
        max_staking + 20,
        max_install_upgrade + 20,
        max_standard + 20,
        &mut rng,
    );
    let (transfers_hashes, stakings_hashes, install_upgrades_hashes, standards_hashes) = (
        transfers
            .iter()
            .map(|transaction| transaction.hash())
            .collect_vec(),
        stakings
            .iter()
            .map(|transaction| transaction.hash())
            .collect_vec(),
        install_upgrades
            .iter()
            .map(|transaction| transaction.hash())
            .collect_vec(),
        standards
            .iter()
            .map(|transaction| transaction.hash())
            .collect_vec(),
    );

    // Check that we really generated the required number of transactions.
    assert_eq!(
        transfers.len() + stakings.len() + install_upgrades.len() + standards.len(),
        total_allowed as usize + 20 * 4
    );

    // Ensure that only 'total_allowed' transactions are proposed.
    let timestamp = Timestamp::now();
    let expiry = timestamp.saturating_add(TimeDiff::from_seconds(60));
    let appendable_block = transaction_buffer.appendable_block(Timestamp::now(), ERA_ONE, expiry);

    assert_eq!(
        appendable_block.transaction_hashes().len(),
        total_allowed as usize
    );

    // Assert the number of proposed transaction types, block should be fully saturated.
    let mut proposed_transfers = 0;
    let mut proposed_stakings = 0;
    let mut proposed_install_upgrades = 0;
    let mut proposed_standards = 0;
    appendable_block
        .transaction_hashes()
        .iter()
        .for_each(|transaction_hash| {
            if transfers_hashes.contains(transaction_hash) {
                proposed_transfers += 1;
            } else if stakings_hashes.contains(transaction_hash) {
                proposed_stakings += 1;
            } else if install_upgrades_hashes.contains(transaction_hash) {
                proposed_install_upgrades += 1;
            } else if standards_hashes.contains(transaction_hash) {
                proposed_standards += 1;
            }
        });
    let mut has_hit_any_limit = false;
    if proposed_transfers == max_transfers {
        has_hit_any_limit = true;
    }
    if proposed_stakings == max_staking {
        has_hit_any_limit = true;
    }
    if proposed_install_upgrades == max_install_upgrade {
        has_hit_any_limit = true;
    }
    if proposed_standards == max_standard {
        has_hit_any_limit = true;
    }
    assert!(has_hit_any_limit)
}

#[test]
fn block_not_fully_saturated() {
    let mut rng = TestRng::new();

    const MIN_COUNT: u64 = 10;

    let max_transfers = rng.gen_range(MIN_COUNT..20);
    let max_staking = rng.gen_range(MIN_COUNT..20);
    let max_install_upgrade = rng.gen_range(MIN_COUNT..20);
    let max_standard = rng.gen_range(MIN_COUNT..20);

    let total_allowed = max_transfers + max_staking + max_install_upgrade + max_standard;

    let transaction_v1_config = TransactionV1Config::default().with_count_limits(
        Some(max_transfers),
        Some(max_staking),
        Some(max_install_upgrade),
        Some(max_standard),
    );

    let transaction_config = TransactionConfig {
        transaction_v1_config,
        block_max_approval_count: 210,
        block_gas_limit: u64::MAX, // making sure this test does not hit gas limit first
        ..Default::default()
    };

    let chainspec = Chainspec {
        transaction_config,
        ..Default::default()
    };

    let mut transaction_buffer =
        TransactionBuffer::new(Arc::new(chainspec), Config::default(), &Registry::new()).unwrap();

    transaction_buffer
        .prices
        .insert(ERA_ONE, DEFAULT_MINIMUM_GAS_PRICE);

    // Try to register less than max capacity per each category as allowed by the config.
    let actual_transfer_count = rng.gen_range(0..MIN_COUNT - 1);
    let actual_stakings_count = rng.gen_range(0..MIN_COUNT - 1);
    let actual_install_upgrade_count = rng.gen_range(0..MIN_COUNT - 1);
    let actual_standard_count = rng.gen_range(0..MIN_COUNT - 1);
    let (transfers, stakings, install_upgrades, standards) = generate_and_register_transactions(
        &mut transaction_buffer,
        actual_transfer_count,
        actual_stakings_count,
        actual_install_upgrade_count,
        actual_standard_count,
        &mut rng,
    );
    let (transfers_hashes, stakings_hashes, install_upgrades_hashes, standards_hashes) = (
        transfers
            .iter()
            .map(|transaction| transaction.hash())
            .collect_vec(),
        stakings
            .iter()
            .map(|transaction| transaction.hash())
            .collect_vec(),
        install_upgrades
            .iter()
            .map(|transaction| transaction.hash())
            .collect_vec(),
        standards
            .iter()
            .map(|transaction| transaction.hash())
            .collect_vec(),
    );

    // Check that we really generated the required number of transactions.
    assert_eq!(
        transfers.len() + stakings.len() + install_upgrades.len() + standards.len(),
        actual_transfer_count as usize
            + actual_stakings_count as usize
            + actual_install_upgrade_count as usize
            + actual_standard_count as usize
    );

    // Ensure that not more than 'total_allowed' transactions are proposed.
    let timestamp = Timestamp::now();
    let expiry = timestamp.saturating_add(TimeDiff::from_seconds(1));
    let appendable_block = transaction_buffer.appendable_block(Timestamp::now(), ERA_ONE, expiry);
    assert!(appendable_block.transaction_hashes().len() <= total_allowed as usize);

    // Assert the number of proposed transaction types, block should not be fully saturated.
    let mut proposed_transfers = 0;
    let mut proposed_stakings = 0;
    let mut proposed_install_upgrades = 0;
    let mut proposed_standards = 0;
    appendable_block
        .transaction_hashes()
        .iter()
        .for_each(|transaction_hash| {
            if transfers_hashes.contains(transaction_hash) {
                proposed_transfers += 1;
            } else if stakings_hashes.contains(transaction_hash) {
                proposed_stakings += 1;
            } else if install_upgrades_hashes.contains(transaction_hash) {
                proposed_install_upgrades += 1;
            } else if standards_hashes.contains(transaction_hash) {
                proposed_standards += 1;
            }
        });
    assert_eq!(proposed_transfers, actual_transfer_count);
    assert_eq!(proposed_stakings, actual_stakings_count);
    assert_eq!(proposed_install_upgrades, actual_install_upgrade_count);
    assert_eq!(proposed_standards, actual_standard_count);
}

fn generate_and_register_transactions(
    transaction_buffer: &mut TransactionBuffer,
    transfer_count: u64,
    stakings_count: u64,
    install_upgrade_count: u64,
    standard_count: u64,
    rng: &mut TestRng,
) -> (
    Vec<Transaction>,
    Vec<Transaction>,
    Vec<Transaction>,
    Vec<Transaction>,
) {
    let transfers: Vec<_> = (0..transfer_count)
        .map(|_| create_valid_transaction(rng, MINT_LANE_ID, None, None))
        .collect();
    let stakings: Vec<_> = (0..stakings_count)
        .map(|_| create_valid_transaction(rng, AUCTION_LANE_ID, None, None))
        .collect();
    let installs_upgrades: Vec<_> = (0..install_upgrade_count)
        .map(|_| create_valid_transaction(rng, INSTALL_UPGRADE_LANE_ID, None, None))
        .collect();
    let standards: Vec<_> = (0..standard_count)
        .map(|_| create_valid_transaction(rng, LARGE_WASM_LANE_ID, None, None))
        .collect();
    transfers
        .iter()
        .chain(
            stakings
                .iter()
                .chain(installs_upgrades.iter().chain(standards.iter())),
        )
        .for_each(|transaction| transaction_buffer.register_transaction(transaction.clone(), None));

    (transfers, stakings, installs_upgrades, standards)
}

#[test]
fn register_transactions_and_blocks() {
    let mut rng = TestRng::new();
    let mut transaction_buffer = TransactionBuffer::new(
        Arc::new(Chainspec::default()),
        Config::default(),
        &Registry::new(),
    )
    .unwrap();

    transaction_buffer
        .prices
        .insert(ERA_ONE, DEFAULT_MINIMUM_GAS_PRICE);

    // try to register valid transactions
    let num_valid_transactions: usize = rng.gen_range(50..500);
    let category = rng.gen_range(0..4u8);
    let valid_transactions: Vec<_> = (0..num_valid_transactions)
        .map(|_| create_valid_transaction(&mut rng, category, None, None))
        .collect();
    valid_transactions
        .iter()
        .for_each(|transaction| transaction_buffer.register_transaction(transaction.clone(), None));
    assert_container_sizes(&transaction_buffer, valid_transactions.len(), 0, 0);

    // register a block with transactions
    let category = rng.gen_range(0..4u8);
    let block_transaction: Vec<_> = (0..5)
        .map(|_| create_valid_transaction(&mut rng, category, None, None))
        .collect();
    let txns: Vec<_> = block_transaction.to_vec();
    let era = rng.gen_range(0..6);
    let height = era * 10 + rng.gen_range(0..10);
    let is_switch = rng.gen_bool(0.1);

    let block = TestBlockBuilder::new()
        .era(era)
        .height(height)
        .switch_block(is_switch)
        .transactions(&txns)
        .build(&mut rng);

    transaction_buffer.register_block(&block, None);
    assert_container_sizes(
        &transaction_buffer,
        block_transaction.len() + valid_transactions.len(),
        block_transaction.len(),
        0,
    );

    // try to register the transactions of the block again. Should not work since those transactions
    // are dead.
    block_transaction
        .iter()
        .for_each(|transaction| transaction_buffer.register_transaction(transaction.clone(), None));
    assert_container_sizes(
        &transaction_buffer,
        block_transaction.len() + valid_transactions.len(),
        block_transaction.len(),
        0,
    );

    let pre_proposal_timestamp = Timestamp::now();

    // get an appendable block. This should put the transactions on hold.
    let timestamp = Timestamp::now();
    let expiry = timestamp.saturating_add(TimeDiff::from_seconds(1));
    let appendable_block = transaction_buffer.appendable_block(Timestamp::now(), ERA_ONE, expiry);
    assert_eq!(transaction_buffer.hold.len(), 1);
    assert_container_sizes(
        &transaction_buffer,
        block_transaction.len() + valid_transactions.len(),
        block_transaction.len(),
        appendable_block.transaction_hashes().len(),
    );

    // try to register held transactions again.
    let mut held_transactions = valid_transactions
        .iter()
        .filter(|&transaction| {
            appendable_block
                .transaction_hashes()
                .contains(&transaction.hash())
        })
        .cloned()
        .peekable();
    assert!(held_transactions.peek().is_some());
    held_transactions
        .for_each(|transaction| transaction_buffer.register_transaction(transaction.clone(), None));
    assert_container_sizes(
        &transaction_buffer,
        block_transaction.len() + valid_transactions.len(),
        block_transaction.len(),
        appendable_block.transaction_hashes().len(),
    );

    // test if transactions held for proposed blocks which did not get finalized in time
    // are eligible again
    let count = rng.gen_range(1..11);
    let txns: Vec<_> = iter::repeat_with(|| Transaction::Deploy(Deploy::random(&mut rng)))
        .take(count)
        .collect();
    let block = FinalizedBlock::random_with_specifics(
        &mut rng,
        EraId::from(2),
        25,
        false,
        pre_proposal_timestamp,
        &txns,
    );
    let reactor = MockReactor::new();
    let effect_builder = EffectBuilder::new(EventQueueHandle::without_shutdown(reactor.scheduler));
    let _ = transaction_buffer.register_block_finalized(effect_builder, &block);
    assert_container_sizes(
        &transaction_buffer,
        block_transaction.len() + valid_transactions.len() + block.all_transactions().count(),
        block_transaction.len() + block.all_transactions().count(),
        0,
    );
}

/// Event for the mock reactor.
#[derive(Debug)]
enum ReactorEvent {
    TransactionBufferAnnouncement(TransactionBufferAnnouncement),
    Event(#[allow(dead_code)] Event),
    Storage(#[allow(dead_code)] StorageRequest),
    ContractRuntime(#[allow(dead_code)] ContractRuntimeRequest),
}

impl From<StorageRequest> for ReactorEvent {
    fn from(req: StorageRequest) -> ReactorEvent {
        ReactorEvent::Storage(req)
    }
}

impl From<ContractRuntimeRequest> for ReactorEvent {
    fn from(req: ContractRuntimeRequest) -> ReactorEvent {
        ReactorEvent::ContractRuntime(req)
    }
}

impl From<TransactionBufferAnnouncement> for ReactorEvent {
    fn from(req: TransactionBufferAnnouncement) -> ReactorEvent {
        ReactorEvent::TransactionBufferAnnouncement(req)
    }
}

impl From<Event> for ReactorEvent {
    fn from(req: Event) -> ReactorEvent {
        ReactorEvent::Event(req)
    }
}

struct MockReactor {
    scheduler: &'static Scheduler<ReactorEvent>,
}

impl MockReactor {
    fn new() -> Self {
        MockReactor {
            scheduler: utils::leak(Scheduler::new(QueueKind::weights(), None)),
        }
    }

    async fn expect_transaction_buffer_expire_announcement(
        &self,
        should_be_expired: &HashSet<TransactionHash>,
    ) {
        let ((_ancestor, reactor_event), _) = self.scheduler.pop().await;
        match reactor_event {
            ReactorEvent::TransactionBufferAnnouncement(TransactionsExpired(expired)) => {
                let expired_set = HashSet::from_iter(expired);
                assert_eq!(&expired_set, should_be_expired);
            }
            _ => {
                unreachable!();
            }
        };
    }
}

#[tokio::test]
async fn expire_transactions_and_check_announcement_when_transactions_are_of_one_lane() {
    let mut rng = TestRng::new();

    for category in all_categories() {
        let mut transaction_buffer = TransactionBuffer::new(
            Arc::new(Chainspec::default()),
            Config::default(),
            &Registry::new(),
        )
        .unwrap();
        transaction_buffer
            .prices
            .insert(ERA_ONE, DEFAULT_MINIMUM_GAS_PRICE);

        let reactor = MockReactor::new();
        let event_queue_handle = EventQueueHandle::without_shutdown(reactor.scheduler);
        let effect_builder = EffectBuilder::new(event_queue_handle);

        // generate and register some already expired transactions
        let ttl = TimeDiff::from_seconds(rng.gen_range(30..300));
        let past_timestamp = Timestamp::now()
            .saturating_sub(ttl)
            .saturating_sub(TimeDiff::from_seconds(5));

        let num_transactions: usize = rng.gen_range(5..50);
        let expired_transactions: Vec<_> = (0..num_transactions)
            .map(|_| create_valid_transaction(&mut rng, category, Some(past_timestamp), Some(ttl)))
            .collect();

        expired_transactions.iter().for_each(|transaction| {
            transaction_buffer.register_transaction(transaction.clone(), None)
        });
        assert_container_sizes(&transaction_buffer, expired_transactions.len(), 0, 0);

        // include the last expired transaction in a block and register it
        let era = rng.gen_range(0..6);
        let expired_txns: Vec<_> = expired_transactions.to_vec();
        let block = TestBlockBuilder::new()
            .era(era)
            .height(era * 10 + rng.gen_range(0..10))
            .transactions(expired_txns.last())
            .build(&mut rng);

        transaction_buffer.register_block(&block, None);
        assert_container_sizes(&transaction_buffer, expired_transactions.len(), 1, 0);

        // generate and register some valid transactions
        let transactions: Vec<_> = (0..num_transactions)
            .map(|_| create_valid_transaction(&mut rng, category, None, None))
            .collect();
        transactions.iter().for_each(|transaction| {
            transaction_buffer.register_transaction(transaction.clone(), None)
        });
        assert_container_sizes(
            &transaction_buffer,
            transactions.len() + expired_transactions.len(),
            1,
            0,
        );

        // expire transactions and check that they were announced as expired
        let mut effects = transaction_buffer.expire(effect_builder);
        tokio::spawn(effects.remove(0)).await.unwrap();

        // the transactions which should be announced as expired are all the expired ones not in a
        // block, i.e. all but the last one of `expired_transactions`
        let expired_transaction_hashes: HashSet<_> = expired_transactions
            .iter()
            .take(expired_transactions.len() - 1)
            .map(|transaction| transaction.hash())
            .collect();
        reactor
            .expect_transaction_buffer_expire_announcement(&expired_transaction_hashes)
            .await;

        // the valid transactions should still be in the buffer
        assert_container_sizes(&transaction_buffer, transactions.len(), 0, 0);
    }
}

#[tokio::test]
async fn expire_transactions_and_check_announcement_when_transactions_are_of_random_categories() {
    let mut rng = TestRng::new();

    let mut transaction_buffer = TransactionBuffer::new(
        Arc::new(Chainspec::default()),
        Config::default(),
        &Registry::new(),
    )
    .unwrap();
    transaction_buffer
        .prices
        .insert(ERA_ONE, DEFAULT_MINIMUM_GAS_PRICE);

    let reactor = MockReactor::new();
    let event_queue_handle = EventQueueHandle::without_shutdown(reactor.scheduler);
    let effect_builder = EffectBuilder::new(event_queue_handle);

    // generate and register some already expired transactions
    let ttl = TimeDiff::from_seconds(rng.gen_range(30..300));
    let past_timestamp = Timestamp::now()
        .saturating_sub(ttl)
        .saturating_sub(TimeDiff::from_seconds(5));

    let num_transactions: usize = rng.gen_range(5..50);
    let expired_transactions: Vec<_> = (0..num_transactions)
        .map(|_| {
            let random_lane = *all_categories().choose(&mut rng).unwrap();
            create_valid_transaction(&mut rng, random_lane, Some(past_timestamp), Some(ttl))
        })
        .collect();

    expired_transactions
        .iter()
        .for_each(|transaction| transaction_buffer.register_transaction(transaction.clone(), None));
    assert_container_sizes(&transaction_buffer, expired_transactions.len(), 0, 0);

    // include the last expired transaction in a block and register it
    let era = rng.gen_range(0..6);
    let expired_txns: Vec<_> = expired_transactions.to_vec();
    let block = TestBlockBuilder::new()
        .era(era)
        .height(era * 10 + rng.gen_range(0..10))
        .transactions(expired_txns.last())
        .build(&mut rng);

    transaction_buffer.register_block(&block, None);
    assert_container_sizes(&transaction_buffer, expired_transactions.len(), 1, 0);

    // generate and register some valid transactions
    let transactions: Vec<_> = (0..num_transactions)
        .map(|_| {
            let random_lane = *all_categories().choose(&mut rng).unwrap();
            create_valid_transaction(&mut rng, random_lane, None, None)
        })
        .collect();
    transactions
        .iter()
        .for_each(|transaction| transaction_buffer.register_transaction(transaction.clone(), None));
    assert_container_sizes(
        &transaction_buffer,
        transactions.len() + expired_transactions.len(),
        1,
        0,
    );

    // expire transactions and check that they were announced as expired
    let mut effects = transaction_buffer.expire(effect_builder);
    tokio::spawn(effects.remove(0)).await.unwrap();

    // the transactions which should be announced as expired are all the expired ones not in a
    // block, i.e. all but the last one of `expired_transactions`
    let expired_transaction_hashes: HashSet<_> = expired_transactions
        .iter()
        .take(expired_transactions.len() - 1)
        .map(|transaction| transaction.hash())
        .collect();
    reactor
        .expect_transaction_buffer_expire_announcement(&expired_transaction_hashes)
        .await;

    // the valid transactions should still be in the buffer
    assert_container_sizes(&transaction_buffer, transactions.len(), 0, 0);
}

fn make_test_chainspec(max_standard_count: u64, max_mint_count: u64) -> Arc<Chainspec> {
    // These tests uses legacy deploys which always go on the Large lane
    const WASM_LANE: u64 = 3; // Large
    let large_lane = vec![
        WASM_LANE,
        1_048_576,
        1024,
        DEFAULT_LARGE_TRANSACTION_GAS_LIMIT,
        max_standard_count,
    ];
    let mut transaction_v1_config = TransactionV1Config::default();
    transaction_v1_config.native_mint_lane =
        TransactionLaneDefinition::try_from(vec![0, 1024, 1024, 65_000_000_000, max_mint_count])
            .unwrap();
    transaction_v1_config.set_wasm_lanes(vec![
        TransactionLaneDefinition::try_from(large_lane).unwrap()
    ]);

    let transaction_config = TransactionConfig {
        transaction_v1_config,
        block_max_approval_count: (max_standard_count + max_mint_count) as u32,
        ..Default::default()
    };
    Arc::new(Chainspec {
        transaction_config,
        ..Default::default()
    })
}

#[test]
fn should_have_one_bucket_per_distinct_body_hash() {
    let mut rng = TestRng::new();
    let max_standard_count = 2;
    let max_mint_count = 0;

    let chainspec = make_test_chainspec(max_standard_count, max_mint_count);

    let mut transaction_buffer =
        TransactionBuffer::new(chainspec, Config::default(), &Registry::new()).unwrap();
    transaction_buffer
        .prices
        .insert(ERA_ONE, DEFAULT_MINIMUM_GAS_PRICE);

    let secret_key1 = SecretKey::random(&mut rng);
    let ttl = TimeDiff::from_seconds(30);
    let deploy1 = Deploy::random_contract_by_name(
        &mut rng,
        Some(secret_key1),
        None,
        None,
        Some(Timestamp::now()),
        Some(ttl),
    );
    let deploy1_body_hash = *deploy1.header().body_hash();
    transaction_buffer.register_transaction(deploy1.into(), None);

    let secret_key2 = SecretKey::random(&mut rng); // different signer
    let deploy2 = Deploy::random_contract_by_name(
        &mut rng,
        Some(
            SecretKey::from_pem(secret_key2.to_pem().expect("should pemify"))
                .expect("should un-pemify"),
        ),
        None,
        None,
        Some(Timestamp::now()), // different timestamp
        Some(ttl),
    );
    assert_eq!(
        &deploy1_body_hash,
        deploy2.header().body_hash(),
        "1 & 2 should have same body hashes"
    );
    transaction_buffer.register_transaction(deploy2.into(), None);

    let buckets = transaction_buffer.buckets(GAS_PRICE_TOLERANCE);
    assert!(buckets.len() == 1, "should be 1 bucket");

    let deploy3 = Deploy::random_contract_by_name(
        &mut rng,
        Some(
            SecretKey::from_pem(secret_key2.to_pem().expect("should pemify"))
                .expect("should un-pemify"),
        ),
        None,
        None,
        Some(Timestamp::now()), // different timestamp
        Some(ttl),
    );
    assert_eq!(
        &deploy1_body_hash,
        deploy3.header().body_hash(),
        "1 & 3 should have same body hashes"
    );
    transaction_buffer.register_transaction(deploy3.into(), None);
    let buckets = transaction_buffer.buckets(GAS_PRICE_TOLERANCE);
    assert!(buckets.len() == 1, "should still be 1 bucket");

    let deploy4 = Deploy::random_contract_by_name(
        &mut rng,
        Some(
            SecretKey::from_pem(secret_key2.to_pem().expect("should pemify"))
                .expect("should un-pemify"),
        ),
        Some("some other contract name".to_string()),
        None,
        Some(Timestamp::now()), // different timestamp
        Some(ttl),
    );
    assert_ne!(
        &deploy1_body_hash,
        deploy4.header().body_hash(),
        "1 & 4 should have different body hashes"
    );
    transaction_buffer.register_transaction(deploy4.into(), None);
    let buckets = transaction_buffer.buckets(GAS_PRICE_TOLERANCE);
    assert!(buckets.len() == 2, "should be 2 buckets");

    let transfer5 = Deploy::random_valid_native_transfer_with_timestamp_and_ttl(
        &mut rng,
        Timestamp::now(),
        ttl,
    );
    assert_ne!(
        &deploy1_body_hash,
        transfer5.header().body_hash(),
        "1 & 5 should have different body hashes"
    );
    transaction_buffer.register_transaction(transfer5.into(), None);
    let buckets = transaction_buffer.buckets(GAS_PRICE_TOLERANCE);
    assert!(buckets.len() == 3, "should be 3 buckets");
}

#[test]
fn should_have_diverse_proposable_blocks_with_stocked_buffer() {
    let rng = &mut TestRng::new();
    let max_standard_count = 50;
    let max_mint_count = 5;
    let chainspec = make_test_chainspec(max_standard_count, max_mint_count);
    let mut transaction_buffer =
        TransactionBuffer::new(chainspec, Config::default(), &Registry::new()).unwrap();
    transaction_buffer
        .prices
        .insert(ERA_ONE, DEFAULT_MINIMUM_GAS_PRICE);

    let cap = (max_standard_count * 100) as usize;

    let secret_keys: Vec<SecretKey> = iter::repeat_with(|| SecretKey::random(rng))
        .take(10)
        .collect();

    let contract_names = ["a", "b", "c", "d", "e"];
    let contract_entry_points = ["foo", "bar"];

    fn ttl(rng: &mut TestRng) -> TimeDiff {
        TimeDiff::from_seconds(rng.gen_range(60..3600))
    }

    let mut last_timestamp = Timestamp::now();
    for i in 0..cap {
        let ttl = ttl(rng);
        let secret_key = Some(
            SecretKey::from_pem(
                secret_keys[rng.gen_range(0..secret_keys.len())]
                    .to_pem()
                    .expect("should pemify"),
            )
            .expect("should un-pemify"),
        );
        let contract_name = Some(contract_names[rng.gen_range(0..contract_names.len())].into());
        let contract_entry_point =
            Some(contract_entry_points[rng.gen_range(0..contract_entry_points.len())].into());
        let deploy = Deploy::random_contract_by_name(
            rng,
            secret_key,
            contract_name,
            contract_entry_point,
            Some(last_timestamp),
            Some(ttl),
        );
        transaction_buffer.register_transaction(deploy.into(), None);
        assert_eq!(
            transaction_buffer.buffer.len(),
            i + 1,
            "failed to buffer deploy {i}"
        );
        last_timestamp += TimeDiff::from_millis(1);
    }

    for i in 0..max_mint_count {
        let ttl = ttl(rng);
        transaction_buffer.register_transaction(
            Deploy::random_valid_native_transfer_with_timestamp_and_ttl(rng, last_timestamp, ttl)
                .into(),
            None,
        );
        assert_eq!(
            transaction_buffer.buffer.len(),
            i as usize + 1 + cap,
            "failed to buffer transfer {i}"
        );
        last_timestamp += TimeDiff::from_millis(1);
    }

    let expected_count = cap + (max_mint_count as usize);
    assert_container_sizes(&transaction_buffer, expected_count, 0, 0);

    let buckets1: HashMap<_, _> = transaction_buffer
        .buckets(GAS_PRICE_TOLERANCE)
        .into_iter()
        .map(|(bucket, footprints)| {
            (
                bucket,
                footprints
                    .into_iter()
                    .map(|(hash, footprint)| (hash, footprint.clone()))
                    .collect_vec(),
            )
        })
        .collect();
    assert!(
        buckets1.len() > 1,
        "should be multiple buckets with this much state"
    );
    let buckets2: HashMap<_, _> = transaction_buffer
        .buckets(GAS_PRICE_TOLERANCE)
        .into_iter()
        .map(|(bucket, footprints)| {
            (
                bucket,
                footprints
                    .into_iter()
                    .map(|(hash, footprint)| (hash, footprint.clone()))
                    .collect_vec(),
            )
        })
        .collect();

    assert_eq!(
        buckets1, buckets2,
        "with same state should get same buckets every time"
    );

    // while it is not impossible to get identical appendable blocks over an unchanged buffer
    // using this strategy, it should be very unlikely...the below brute forces a check for this
    let expected_eq_tolerance = 1;
    let mut actual_eq_count = 0;
    let expiry = last_timestamp.saturating_add(TimeDiff::from_seconds(240));
    for _ in 0..10 {
        let appendable1 = transaction_buffer.appendable_block(last_timestamp, ERA_ONE, expiry);
        let appendable2 = transaction_buffer.appendable_block(last_timestamp, ERA_ONE, expiry);
        if appendable1 == appendable2 {
            actual_eq_count += 1;
        }
    }
    assert!(
        actual_eq_count <= expected_eq_tolerance,
        "{} matches exceeded tolerance of {}",
        actual_eq_count,
        expected_eq_tolerance
    );
}

#[test]
fn should_be_empty_if_no_time_until_expiry() {
    let mut rng = TestRng::new();
    let max_standard_count = 1;
    let max_mint_count = 1;
    let chainspec = make_test_chainspec(max_standard_count, max_mint_count);
    let mut transaction_buffer =
        TransactionBuffer::new(chainspec, Config::default(), &Registry::new()).unwrap();
    transaction_buffer
        .prices
        .insert(ERA_ONE, DEFAULT_MINIMUM_GAS_PRICE);

    let secret_key1 = SecretKey::random(&mut rng);
    let ttl = TimeDiff::from_seconds(30);
    let deploy1 = Deploy::random_contract_by_name(
        &mut rng,
        Some(secret_key1),
        None,
        None,
        Some(Timestamp::now()),
        Some(ttl),
    );
    let deploy1_body_hash = *deploy1.header().body_hash();
    transaction_buffer.register_transaction(deploy1.into(), None);

    let buckets = transaction_buffer.buckets(GAS_PRICE_TOLERANCE);
    assert!(buckets.len() == 1, "should be 1 buckets");

    let transfer2 = Deploy::random_valid_native_transfer_with_timestamp_and_ttl(
        &mut rng,
        Timestamp::now(),
        ttl,
    );
    assert_ne!(
        &deploy1_body_hash,
        transfer2.header().body_hash(),
        "1 & 2 should have different body hashes"
    );
    transaction_buffer.register_transaction(transfer2.into(), None);
    let buckets = transaction_buffer.buckets(GAS_PRICE_TOLERANCE);
    assert!(buckets.len() == 2, "should be 2 buckets");

    let timestamp = Timestamp::now();
    let appendable = transaction_buffer.appendable_block(timestamp, ERA_ONE, timestamp);
    let count = appendable.transaction_count();
    assert!(count == 0, "expected 0 found {}", count);

    // logic should tolerate invalid expiry
    let appendable = transaction_buffer.appendable_block(
        timestamp,
        ERA_ONE,
        timestamp.saturating_sub(TimeDiff::from_millis(1)),
    );
    let count = appendable.transaction_count();
    assert!(count == 0, "expected 0 found {}", count);
}

fn register_random_deploys_unique_hashes(
    transaction_buffer: &mut TransactionBuffer,
    num_deploys: usize,
    rng: &mut TestRng,
) {
    let deploys = iter::repeat_with(|| {
        let name = format!("{}", rng.gen::<u64>());
        let call = format!("{}", rng.gen::<u64>());
        Deploy::random_contract_by_name(
            rng,
            None,
            Some(name),
            Some(call),
            Some(Timestamp::now()), // different timestamp
            None,
        )
    })
    .take(num_deploys);
    for deploy in deploys {
        transaction_buffer.register_transaction(deploy.into(), None);
    }
}

fn register_random_deploys_same_hash(
    transaction_buffer: &mut TransactionBuffer,
    num_deploys: usize,
    rng: &mut TestRng,
) {
    let deploys = iter::repeat_with(|| {
        let name = "test".to_owned();
        let call = "test".to_owned();
        Deploy::random_contract_by_name(
            rng,
            None,
            Some(name),
            Some(call),
            Some(Timestamp::now()), // different timestamp
            None,
        )
    })
    .take(num_deploys);
    for deploy in deploys {
        transaction_buffer.register_transaction(deploy.into(), None);
    }
}

#[test]
fn test_buckets_single_hash() {
    let mut rng = TestRng::new();
    let max_standard_count = 100;
    let max_mint_count = 1000;
    let chainspec = make_test_chainspec(max_standard_count, max_mint_count);
    let mut transaction_buffer =
        TransactionBuffer::new(chainspec, Config::default(), &Registry::new()).unwrap();
    transaction_buffer
        .prices
        .insert(ERA_ONE, DEFAULT_MINIMUM_GAS_PRICE);

    register_random_deploys_same_hash(&mut transaction_buffer, 64000, &mut rng);

    let _block = transaction_buffer.appendable_block(
        Timestamp::now(),
        ERA_ONE,
        Timestamp::now() + TimeDiff::from_millis(16384 / 6),
    );
}

#[test]
fn test_buckets_unique_hashes() {
    let mut rng = TestRng::new();
    let max_standard_count = 100;
    let max_mint_count = 1000;
    let chainspec = make_test_chainspec(max_standard_count, max_mint_count);
    let mut transaction_buffer =
        TransactionBuffer::new(chainspec, Config::default(), &Registry::new()).unwrap();
    transaction_buffer
        .prices
        .insert(ERA_ONE, DEFAULT_MINIMUM_GAS_PRICE);

    register_random_deploys_unique_hashes(&mut transaction_buffer, 64000, &mut rng);

    let _block = transaction_buffer.appendable_block(
        Timestamp::now(),
        ERA_ONE,
        Timestamp::now() + TimeDiff::from_millis(16384 / 6),
    );
}

#[test]
fn test_buckets_mixed_load() {
    let mut rng = TestRng::new();
    let max_standard_count = 100;
    let max_mint_count = 1000;
    let chainspec = make_test_chainspec(max_standard_count, max_mint_count);
    let mut transaction_buffer =
        TransactionBuffer::new(chainspec, Config::default(), &Registry::new()).unwrap();
    transaction_buffer
        .prices
        .insert(ERA_ONE, DEFAULT_MINIMUM_GAS_PRICE);

    register_random_deploys_unique_hashes(&mut transaction_buffer, 60000, &mut rng);
    register_random_deploys_same_hash(&mut transaction_buffer, 4000, &mut rng);

    let _block = transaction_buffer.appendable_block(
        Timestamp::now(),
        ERA_ONE,
        Timestamp::now() + TimeDiff::from_millis(16384 / 6),
    );
}

const EVM_LANE_ID: u8 = 100;

fn executed_tip(height: u64) -> ExecutedTip {
    ExecutedTip {
        height,
        state_root_hash: Digest::hash(height.to_le_bytes()),
    }
}

/// Sets the nonces of EVM accounts in the state of the highest executed block.
/// The account of the test EVM key whose bytes are all `key`.
fn evm_account(key: u8) -> AccountAddress {
    AccountAddress::Evm(evm_address(key))
}

fn set_evm_nonces(
    transaction_buffer: &mut TransactionBuffer,
    nonces: impl IntoIterator<Item = (evm::Address, u64)>,
) {
    let nonces = nonces
        .into_iter()
        .map(|(address, nonce)| (AccountAddress::Evm(address), nonce));
    let tip = transaction_buffer
        .evm_nonce_cache
        .tip()
        .unwrap_or_else(|| executed_tip(0));
    transaction_buffer.evm_nonce_cache.reset_tip(tip);
    assert!(transaction_buffer
        .evm_nonce_cache
        .insert_fetched(tip, nonces));
}

/// A buffer for EVM transactions in one lane, holding `footprints`, where each sender's nonce in
/// executed state is the lowest nonce among its footprints.
fn evm_transaction_buffer(
    footprints: &[TransactionFootprint],
    max_transaction_count: u64,
) -> TransactionBuffer {
    let evm_config = EvmConfig {
        enabled: true,
        transaction_lanes: vec![TransactionLaneDefinition::new(
            EVM_LANE_ID,
            u64::MAX,
            u64::MAX,
            u64::MAX,
            max_transaction_count,
        )],
        ..Default::default()
    };
    let chainspec = Arc::new(Chainspec {
        evm_config,
        ..Default::default()
    });
    let mut transaction_buffer =
        TransactionBuffer::new(chainspec, Config::default(), &Registry::new()).unwrap();
    transaction_buffer
        .prices
        .insert(ERA_ONE, DEFAULT_MINIMUM_GAS_PRICE);
    let mut lowest_nonces: HashMap<evm::Address, u64> = HashMap::new();
    for footprint in footprints {
        insert_footprint(&mut transaction_buffer, footprint);
        let (sender, nonce) = footprint.evm_sender_nonce().expect("EVM footprint");
        let lowest = lowest_nonces.entry(sender).or_insert(nonce);
        *lowest = (*lowest).min(nonce);
    }
    set_evm_nonces(&mut transaction_buffer, lowest_nonces);
    transaction_buffer
}

fn insert_footprint(transaction_buffer: &mut TransactionBuffer, footprint: &TransactionFootprint) {
    transaction_buffer.buffer.insert(
        footprint.transaction_hash(),
        (
            footprint.timestamp().saturating_add(footprint.ttl()),
            Some(footprint.clone()),
        ),
    );
}

/// Proposes a block and returns its transaction hashes, in execution order.
fn propose(
    transaction_buffer: &mut TransactionBuffer,
    timestamp: Timestamp,
) -> Vec<TransactionHash> {
    let expiry = timestamp.saturating_add(TimeDiff::from_seconds(1));
    let payload = transaction_buffer
        .appendable_block(timestamp, ERA_ONE, expiry)
        .into_block_payload(vec![], Default::default(), false);
    payload
        .finalized_payload()
        .values()
        .flatten()
        .copied()
        .collect()
}

/// Proposes a block from `transaction_buffer` and returns `(sender, nonce)` for each proposed
/// transaction, in execution order, along with the proposed transaction hashes.
fn propose_evm_from(
    transaction_buffer: &mut TransactionBuffer,
    footprints: &[TransactionFootprint],
    timestamp: Timestamp,
) -> (Vec<(evm::Address, u64)>, Vec<TransactionHash>) {
    let transaction_hashes = propose(transaction_buffer, timestamp);
    let proposed = transaction_hashes
        .iter()
        .map(|transaction_hash| {
            footprints
                .iter()
                .find(|footprint| footprint.transaction_hash() == *transaction_hash)
                .and_then(TransactionFootprint::evm_sender_nonce)
                .expect("only EVM footprints were buffered")
        })
        .collect();
    (proposed, transaction_hashes)
}

fn nonces_of(proposed: &[(evm::Address, u64)], sender: evm::Address) -> Vec<u64> {
    proposed
        .iter()
        .filter(|(proposed_sender, _)| *proposed_sender == sender)
        .map(|(_, nonce)| *nonce)
        .collect()
}

fn is_dead(transaction_buffer: &TransactionBuffer, footprint: &TransactionFootprint) -> bool {
    transaction_buffer
        .dead
        .contains(&footprint.transaction_hash())
}

#[test]
fn should_propose_lowest_nonce_of_each_evm_sender() {
    let mut rng = TestRng::new();
    let a = evm::Address::new([0xaa; evm::ADDRESS_LENGTH]);
    let b = evm::Address::new([0xbb; evm::ADDRESS_LENGTH]);
    let footprints: Vec<_> = [(a, 5), (b, 7), (a, 3), (b, 8), (a, 4), (b, 6)]
        .into_iter()
        .map(|(sender, nonce)| {
            TransactionFootprint::random_evm(EVM_LANE_ID, sender, nonce, &mut rng)
        })
        .collect();

    // A proposal holds one transaction per account: each sender's lowest nonce.
    let mut transaction_buffer = evm_transaction_buffer(&footprints, 20);
    let (proposed, _) = propose_evm_from(&mut transaction_buffer, &footprints, Timestamp::now());
    assert_eq!(nonces_of(&proposed, a), vec![3]);
    assert_eq!(nonces_of(&proposed, b), vec![6]);
    assert!(footprints
        .iter()
        .all(|footprint| !is_dead(&transaction_buffer, footprint)));
}

#[test]
fn should_not_propose_evm_transaction_whose_nonce_is_unknown() {
    let mut rng = TestRng::new();
    let a = evm::Address::new([0xaa; evm::ADDRESS_LENGTH]);
    let footprint = TransactionFootprint::random_evm(EVM_LANE_ID, a, 0, &mut rng);
    let mut transaction_buffer = evm_transaction_buffer(&[], 20);
    insert_footprint(&mut transaction_buffer, &footprint);

    assert!(propose(&mut transaction_buffer, Timestamp::now()).is_empty());
    assert!(!is_dead(&transaction_buffer, &footprint));
}

#[test]
fn should_discard_evm_transactions_whose_nonce_was_consumed() {
    let mut rng = TestRng::new();
    let a = evm::Address::new([0xaa; evm::ADDRESS_LENGTH]);
    let footprints: Vec<_> = [0, 1, 2]
        .into_iter()
        .map(|nonce| TransactionFootprint::random_evm(EVM_LANE_ID, a, nonce, &mut rng))
        .collect();
    let mut transaction_buffer = evm_transaction_buffer(&footprints, 20);
    set_evm_nonces(&mut transaction_buffer, [(a, 2)]);

    let (proposed, _) = propose_evm_from(&mut transaction_buffer, &footprints, Timestamp::now());

    assert_eq!(nonces_of(&proposed, a), vec![2]);
    assert!(is_dead(&transaction_buffer, &footprints[0]));
    assert!(is_dead(&transaction_buffer, &footprints[1]));
}

#[test]
fn should_propose_latest_of_repeated_evm_nonces() {
    let mut rng = TestRng::new();
    let a = evm::Address::new([0xaa; evm::ADDRESS_LENGTH]);
    let now = Timestamp::now();
    let replaced: Vec<_> = (1..=2)
        .map(|offset| {
            TransactionFootprint::random_evm(EVM_LANE_ID, a, 0, &mut rng)
                .with_timestamp(now.saturating_sub(TimeDiff::from_millis(offset)))
        })
        .collect();
    let latest = TransactionFootprint::random_evm(EVM_LANE_ID, a, 0, &mut rng).with_timestamp(now);
    let mut footprints = vec![latest.clone()];
    footprints.extend(replaced.iter().cloned());
    let mut transaction_buffer = evm_transaction_buffer(&footprints, 20);

    let (_, hashes) = propose_evm_from(&mut transaction_buffer, &footprints, Timestamp::now());

    assert_eq!(hashes, vec![latest.transaction_hash()]);
    // The replaced transactions stay buffered in case the proposal is abandoned; they are
    // discarded once the nonce is consumed by execution.
    assert!(replaced
        .iter()
        .all(|footprint| !is_dead(&transaction_buffer, footprint)));
}

#[test]
fn should_break_evm_nonce_timestamp_tie_by_lower_hash() {
    let mut rng = TestRng::new();
    let a = evm::Address::new([0xaa; evm::ADDRESS_LENGTH]);
    let now = Timestamp::now();
    let mut footprints: Vec<_> = (0..3)
        .map(|_| TransactionFootprint::random_evm(EVM_LANE_ID, a, 0, &mut rng).with_timestamp(now))
        .collect();
    footprints.sort_by_key(TransactionFootprint::transaction_hash);
    let mut transaction_buffer = evm_transaction_buffer(&footprints, 20);

    let (_, hashes) = propose_evm_from(&mut transaction_buffer, &footprints, Timestamp::now());

    assert_eq!(hashes, vec![footprints[0].transaction_hash()]);
}

// Tests driving the buffer with real signed EVM transactions and blocks.

fn mock_effect_builder() -> (MockReactor, EffectBuilder<ReactorEvent>) {
    let reactor = MockReactor::new();
    let effect_builder = EffectBuilder::new(EventQueueHandle::without_shutdown(reactor.scheduler));
    (reactor, effect_builder)
}

/// Whether `transaction_hash` is held for any proposed block.
fn is_held(transaction_buffer: &TransactionBuffer, transaction_hash: &TransactionHash) -> bool {
    transaction_buffer
        .hold
        .values()
        .any(|held| held.contains(transaction_hash))
}

fn evm_transaction(key: u8, nonce: u64, authorizations: &[(u8, u64)], salt: u64) -> Transaction {
    Transaction::from(signed_evm_transaction(key, nonce, authorizations, salt))
}

/// Registers `transaction` as first seen at `timestamp`.
fn register_at(
    transaction_buffer: &mut TransactionBuffer,
    transaction: &Transaction,
    timestamp: Timestamp,
) {
    transaction_buffer.register_transaction(
        transaction.clone(),
        Some((timestamp, TimeDiff::from_seconds(600))),
    );
}

/// Runs `effects` and handles what they request: storage reads of transactions are answered from
/// `stored`, and global state nonce queries from `state_nonces` (missing accounts have nonce 0).
/// Returns the events the effects produce.
async fn run_effects(
    reactor: &MockReactor,
    effects: Effects<Event>,
    stored: &[Transaction],
    state_nonces: &HashMap<evm::Address, u64>,
) -> Vec<Event> {
    let handles: Vec<_> = effects.into_iter().map(tokio::spawn).collect();
    let mut events = vec![];
    for handle in handles {
        loop {
            if handle.is_finished() {
                break;
            }
            let popped = tokio::time::timeout(
                std::time::Duration::from_millis(100),
                reactor.scheduler.pop(),
            )
            .await;
            let Ok(((_, reactor_event), _)) = popped else {
                continue;
            };
            match reactor_event {
                ReactorEvent::Storage(StorageRequest::GetTransactions {
                    transaction_hashes,
                    responder,
                }) => {
                    let found = transaction_hashes
                        .iter()
                        .map(|transaction_hash| {
                            stored
                                .iter()
                                .find(|transaction| transaction.hash() == *transaction_hash)
                                .map(|transaction| (transaction.clone(), None))
                        })
                        .collect();
                    responder.respond(found).await;
                }
                ReactorEvent::Storage(StorageRequest::GetTransactionReservations {
                    transaction_hashes,
                    responder,
                }) => {
                    let reservations = transaction_hashes
                        .iter()
                        .filter_map(|transaction_hash| {
                            let transaction = stored
                                .iter()
                                .find(|transaction| transaction.hash() == *transaction_hash)?;
                            Some(TransactionReservation {
                                transaction_hash: *transaction_hash,
                                reservation: Reservation::of_transaction(transaction)?,
                            })
                        })
                        .collect();
                    responder.respond(reservations).await;
                }
                ReactorEvent::ContractRuntime(ContractRuntimeRequest::Query {
                    request,
                    responder,
                }) => {
                    let Key::Evm(EvmAddr::Nonce(account)) = request.key() else {
                        panic!("unexpected query {:?}", request.key());
                    };
                    let result = match state_nonces.get(&account) {
                        Some(nonce) => QueryResult::Success {
                            value: Box::new(StoredValue::CLValue(
                                casper_types::CLValue::from_t(*nonce).unwrap(),
                            )),
                            proofs: vec![],
                        },
                        None => QueryResult::ValueNotFound(String::new()),
                    };
                    responder.respond(result).await;
                }
                other => panic!("unexpected reactor event {other:?}"),
            }
        }
        events.extend(handle.await.unwrap());
    }
    events
}

/// Handles `event`, running the effects it produces and handling the events they produce in turn.
async fn handle_fully(
    rng: &mut TestRng,
    transaction_buffer: &mut TransactionBuffer,
    reactor: &MockReactor,
    effect_builder: EffectBuilder<ReactorEvent>,
    event: Event,
    stored: &[Transaction],
    state_nonces: &HashMap<evm::Address, u64>,
) {
    let mut pending = vec![event];
    while let Some(event) = pending.pop() {
        let effects = transaction_buffer.handle_event(effect_builder, rng, event);
        pending.extend(run_effects(reactor, effects, stored, state_nonces).await);
    }
}

fn proposed_block(timestamp: Timestamp, transactions: &[&Transaction]) -> ProposedBlock<ClContext> {
    let hashes = transactions
        .iter()
        .map(|transaction| (transaction.hash(), BTreeSet::new()))
        .collect();
    let payload = BlockPayload::new(
        BTreeMap::from([(EVM_LANE_ID, hashes)]),
        vec![],
        Default::default(),
        false,
        DEFAULT_MINIMUM_GAS_PRICE,
    );
    ProposedBlock::new(Arc::new(payload), BlockContext::new(timestamp, vec![]))
}

fn finalized_block(
    rng: &mut TestRng,
    height: u64,
    timestamp: Timestamp,
    transactions: &[&Transaction],
) -> FinalizedBlock {
    FinalizedBlock::random_with_specifics(
        rng,
        ERA_ONE,
        height,
        false,
        timestamp,
        transactions.iter().copied(),
    )
}

/// An executed block at `height` including `transactions`, which wrote `nonce_writes`.
fn execute_block(
    rng: &mut TestRng,
    transaction_buffer: &mut TransactionBuffer,
    height: u64,
    timestamp: Timestamp,
    transactions: &[&Transaction],
    nonce_writes: impl IntoIterator<Item = (evm::Address, u64)>,
) {
    let block = TestBlockBuilder::new()
        .era(ERA_ONE)
        .height(height)
        .timestamp(timestamp)
        .state_root_hash(executed_tip(height).state_root_hash)
        .transactions(transactions.iter().copied())
        .build(rng);
    transaction_buffer.register_block(&block, Some(nonce_writes.into_iter().collect()));
}

fn initialized_evm_buffer(max_transaction_count: u64) -> TransactionBuffer {
    let mut transaction_buffer = evm_transaction_buffer(&[], max_transaction_count);
    <TransactionBuffer as InitializedComponent<ReactorEvent>>::set_state(
        &mut transaction_buffer,
        ComponentState::Initialized,
    );
    transaction_buffer
}

/// Checks a proposal building on the highest executed block.
async fn check_evm_nonces(
    rng: &mut TestRng,
    transaction_buffer: &mut TransactionBuffer,
    reactor: &MockReactor,
    effect_builder: EffectBuilder<ReactorEvent>,
    proposed_block: ProposedBlock<ClContext>,
    stored: &[Transaction],
    state_nonces: &HashMap<evm::Address, u64>,
) -> Result<(), Box<InvalidProposalError>> {
    let proposed_block_height = transaction_buffer
        .evm_nonce_cache
        .tip()
        .map_or(0, |tip| tip.height + 1);
    check_evm_nonces_at(
        rng,
        transaction_buffer,
        reactor,
        effect_builder,
        (proposed_block, proposed_block_height),
        stored,
        state_nonces,
    )
    .await
}

async fn check_evm_nonces_at(
    rng: &mut TestRng,
    transaction_buffer: &mut TransactionBuffer,
    reactor: &MockReactor,
    effect_builder: EffectBuilder<ReactorEvent>,
    (proposed_block, proposed_block_height): (ProposedBlock<ClContext>, u64),
    stored: &[Transaction],
    state_nonces: &HashMap<evm::Address, u64>,
) -> Result<(), Box<InvalidProposalError>> {
    // As the block validator finds them: from the transactions it fetched, in block order.
    let reservations = proposed_block
        .value()
        .all_transaction_hashes()
        .filter_map(|transaction_hash| {
            let transaction = stored
                .iter()
                .find(|transaction| transaction.hash() == transaction_hash)
                .expect("proposed transaction should be stored");
            let evm_transaction = transaction.as_evm()?;
            Some(ProposedReservation {
                transaction_hash,
                reservation: Some(Reservation::of_evm_transaction(evm_transaction)),
                nonce_use: Some(NonceUse::of_evm_transaction(evm_transaction)),
            })
        })
        .collect();
    let (sender, receiver) = futures::channel::oneshot::channel();
    let event = Event::Request(TransactionBufferRequest::CheckEvmNonces {
        proposed_block,
        proposed_block_height,
        reservations,
        responder: Responder::without_shutdown(sender),
    });
    handle_fully(
        rng,
        transaction_buffer,
        reactor,
        effect_builder,
        event,
        stored,
        state_nonces,
    )
    .await;
    receiver.await.expect("should respond")
}

#[tokio::test]
async fn should_hold_accounts_of_checked_proposal() {
    let mut rng = TestRng::new();
    let reactor = MockReactor::new();
    let effect_builder = EffectBuilder::new(EventQueueHandle::without_shutdown(reactor.scheduler));
    let mut buffer = initialized_evm_buffer(20);
    set_evm_nonces(
        &mut buffer,
        [
            (evm_address(1), 0),
            (evm_address(2), 0),
            (evm_address(3), 0),
        ],
    );
    let now = Timestamp::now();
    let later = now.saturating_add(TimeDiff::from_millis(1));
    // The second transaction competes with the first for sender 1's nonce. Account 2, an authority
    // of the first transaction, isn't reserved, so the third, which it sends, doesn't conflict.
    let first = evm_transaction(1, 0, &[(2, 0)], 0);
    let second = evm_transaction(1, 0, &[], 1);
    let third = evm_transaction(2, 0, &[], 0);
    let stored = [first.clone(), second.clone(), third.clone()];
    let nonces = HashMap::new();

    // A proposal failing the nonce check leaves nothing on hold.
    let skipping = evm_transaction(1, 1, &[(3, 0)], 0);
    let error = check_evm_nonces(
        &mut rng,
        &mut buffer,
        &reactor,
        effect_builder,
        proposed_block(now, &[&skipping]),
        std::slice::from_ref(&skipping),
        &nonces,
    )
    .await
    .expect_err("should be invalid");
    assert!(matches!(
        *error,
        InvalidProposalError::InvalidEvmNonce { .. }
    ));
    assert!(!error.is_subjective());
    assert_eq!(buffer.in_flight.len(), 0);
    assert!(!is_held(&buffer, &skipping.hash()));

    // A valid one puts its accounts on hold as it is checked, so a second proposal, as well as this
    // node's own, can't include them. Checking the first one again succeeds.
    for _ in 0..2 {
        check_evm_nonces(
            &mut rng,
            &mut buffer,
            &reactor,
            effect_builder,
            proposed_block(now, &[&first]),
            &stored,
            &nonces,
        )
        .await
        .expect("should be valid");
        assert!(buffer.in_flight.contains(&first.hash()));
        // This node votes for the proposal, so its transactions are held.
        assert!(buffer.hold[&now].contains(&first.hash()));
    }
    let error = check_evm_nonces(
        &mut rng,
        &mut buffer,
        &reactor,
        effect_builder,
        proposed_block(later, &[&second]),
        &stored,
        &nonces,
    )
    .await
    .expect_err("should conflict");
    assert!(matches!(
        *error,
        InvalidProposalError::ReservationConflict { .. }
    ));
    assert!(error.is_subjective());
    assert!(!is_held(&buffer, &second.hash()));
    // Neither the held transaction nor the competing one is proposed by this node.
    register_at(&mut buffer, &first, now);
    register_at(&mut buffer, &second, now);
    assert_eq!(propose(&mut buffer, later), vec![]);
    assert!(!buffer.in_flight.contains(&second.hash()));

    // The authority's own transaction is not held back by the first transaction.
    let latest = later.saturating_add(TimeDiff::from_millis(1));
    check_evm_nonces(
        &mut rng,
        &mut buffer,
        &reactor,
        effect_builder,
        proposed_block(latest, &[&third]),
        &stored,
        &nonces,
    )
    .await
    .expect("an authority of an in-flight transaction should not be reserved");
}

/// A hold is taken before missing nonces are read from global state, so a proposal checked in the
/// meantime conflicts with it.
#[tokio::test]
async fn should_hold_accounts_while_reading_nonces() {
    let reactor = MockReactor::new();
    let effect_builder = EffectBuilder::new(EventQueueHandle::without_shutdown(reactor.scheduler));
    let mut buffer = initialized_evm_buffer(20);
    set_evm_nonces(&mut buffer, []);
    let now = Timestamp::now();
    let transaction = evm_transaction(1, 0, &[], 0);
    let competing = evm_transaction(1, 0, &[], 1);
    let reservations = |transaction: &Transaction| {
        let Transaction::Evm(evm_transaction) = transaction else {
            panic!("should be an EVM transaction");
        };
        ProposedReservation {
            transaction_hash: transaction.hash(),
            reservation: Some(Reservation::of_evm_transaction(evm_transaction)),
            nonce_use: Some(NonceUse::of_evm_transaction(evm_transaction)),
        }
    };
    let check = |transaction: &Transaction, timestamp| {
        let (sender, receiver) = futures::channel::oneshot::channel();
        let check = Box::new(ProposalCheck {
            timestamp,
            height: 1,
            reservations: vec![reservations(transaction)],
            transaction_hashes: vec![transaction.hash()],
            taken: vec![],
            held: vec![],
            attempt: 0,
            responder: Responder::without_shutdown(sender),
        });
        (check, receiver)
    };

    let (first, _first_receiver) = check(&transaction, now);
    let pending = buffer.check_evm_reservations(effect_builder, first);
    assert!(buffer.in_flight.contains(&transaction.hash()));
    // The transaction in flight is held too, so this node doesn't propose it meanwhile.
    assert!(is_held(&buffer, &transaction.hash()));

    let later = now.saturating_add(TimeDiff::from_millis(1));
    let (second, receiver) = check(&competing, later);
    for effect in buffer.check_evm_reservations(effect_builder, second) {
        let _ = effect.await;
    }
    let error = receiver.await.unwrap().expect_err("should conflict");
    assert!(error.is_subjective());
    assert!(!buffer.in_flight.contains(&competing.hash()));
    assert!(!is_held(&buffer, &competing.hash()));
    drop(pending);
}

/// Once a block at a proposal's height has executed, the nonces in the executed state can't show
/// the proposal to be invalid, so its sender isn't banned.
#[tokio::test]
async fn should_not_ban_for_nonce_of_already_executed_proposal() {
    let mut rng = TestRng::new();
    let reactor = MockReactor::new();
    let effect_builder = EffectBuilder::new(EventQueueHandle::without_shutdown(reactor.scheduler));
    let mut buffer = initialized_evm_buffer(20);
    set_evm_nonces(&mut buffer, [(evm_address(1), 1)]);
    let height = buffer.evm_nonce_cache.tip().unwrap().height;
    let consumed = evm_transaction(1, 0, &[], 0);
    let error = check_evm_nonces_at(
        &mut rng,
        &mut buffer,
        &reactor,
        effect_builder,
        (proposed_block(Timestamp::now(), &[&consumed]), height),
        std::slice::from_ref(&consumed),
        &HashMap::new(),
    )
    .await
    .expect_err("should be rejected");
    assert!(matches!(
        *error,
        InvalidProposalError::EvmNonceUnavailable { .. }
    ));
    assert!(error.is_subjective());
    assert_eq!(buffer.in_flight.len(), 0);
}

#[test]
fn should_not_propose_evm_account_reserved_by_in_flight_transaction() {
    let mut rng = TestRng::new();
    let sender = evm_address(1);
    let mut transaction_buffer = initialized_evm_buffer(20);
    set_evm_nonces(&mut transaction_buffer, [(sender, 0)]);
    let now = Timestamp::now();
    let t0 = evm_transaction(1, 0, &[], 0);
    let t1 = evm_transaction(1, 1, &[], 0);
    register_at(&mut transaction_buffer, &t0, now);
    register_at(&mut transaction_buffer, &t1, now);

    // Only one transaction per account fits in a proposal.
    let first_timestamp = now;
    assert_eq!(
        propose(&mut transaction_buffer, first_timestamp),
        vec![t0.hash()]
    );
    assert!(transaction_buffer.in_flight.contains(&t0.hash()));

    // A replacement of nonce 0 arrives while the proposal is in flight. Neither it nor the
    // sender's next nonce is proposed until the proposal's block has executed.
    let replacement = evm_transaction(1, 0, &[], 1);
    register_at(
        &mut transaction_buffer,
        &replacement,
        now.saturating_add(TimeDiff::from_millis(1)),
    );
    let second_timestamp = first_timestamp.saturating_add(TimeDiff::from_millis(1));
    assert!(propose(&mut transaction_buffer, second_timestamp).is_empty());
    assert!(!transaction_buffer.dead.contains(&replacement.hash()));

    // Once the first proposal's block has executed, its nonce is consumed: the replacement is
    // discarded and the sender's next nonce is proposable.
    execute_block(
        &mut rng,
        &mut transaction_buffer,
        1,
        first_timestamp,
        &[&t0],
        [(sender, 1)],
    );
    assert!(!transaction_buffer.in_flight.contains(&t0.hash()));
    let third_timestamp = second_timestamp.saturating_add(TimeDiff::from_millis(1));
    assert_eq!(
        propose(&mut transaction_buffer, third_timestamp),
        vec![t1.hash()]
    );
    assert!(transaction_buffer.dead.contains(&replacement.hash()));
}

#[test]
fn should_propose_evm_transaction_whose_authority_is_in_flight() {
    let mut rng = TestRng::new();
    let mut transaction_buffer = initialized_evm_buffer(20);
    set_evm_nonces(
        &mut transaction_buffer,
        [(evm_address(1), 0), (evm_address(2), 0)],
    );
    let now = Timestamp::now();
    let in_flight = evm_transaction(2, 0, &[], 0);
    register_at(&mut transaction_buffer, &in_flight, now);
    assert_eq!(
        propose(&mut transaction_buffer, now),
        vec![in_flight.hash()]
    );

    // Sender 1's transaction carries an authorization by account 2, which is in flight. Only a
    // transaction's sender is reserved, so it is proposed nonetheless.
    let delegating = evm_transaction(1, 0, &[(2, 1)], 0);
    register_at(&mut transaction_buffer, &delegating, now);
    let later = now.saturating_add(TimeDiff::from_millis(1));
    assert_eq!(
        propose(&mut transaction_buffer, later),
        vec![delegating.hash()]
    );
    let reservation = transaction_buffer
        .in_flight
        .get(&delegating.hash())
        .expect("should be reserved");
    assert_eq!(reservation, Reservation::Account(evm_account(1)));

    execute_block(
        &mut rng,
        &mut transaction_buffer,
        1,
        now,
        &[&in_flight, &delegating],
        [(evm_address(1), 1), (evm_address(2), 1)],
    );
    assert_eq!(transaction_buffer.in_flight.len(), 0);
}

#[tokio::test]
async fn should_release_reservation_of_abandoned_proposal() {
    let mut rng = TestRng::new();
    let (reactor, effect_builder) = mock_effect_builder();
    let mut transaction_buffer = initialized_evm_buffer(20);
    set_evm_nonces(&mut transaction_buffer, [(evm_address(1), 0)]);
    let now = Timestamp::now();
    let first = evm_transaction(1, 0, &[], 0);
    register_at(&mut transaction_buffer, &first, now);
    let first_timestamp = now;
    assert_eq!(
        propose(&mut transaction_buffer, first_timestamp),
        vec![first.hash()]
    );

    let replacement = evm_transaction(1, 0, &[], 1);
    register_at(
        &mut transaction_buffer,
        &replacement,
        now.saturating_add(TimeDiff::from_millis(1)),
    );

    // Another block with a later timestamp is finalized: the proposal was abandoned.
    let later = first_timestamp.saturating_add(TimeDiff::from_millis(1));
    let other = finalized_block(&mut rng, 1, later, &[]);
    handle_fully(
        &mut rng,
        &mut transaction_buffer,
        &reactor,
        effect_builder,
        Event::BlockFinalized(Box::new(other)),
        &[],
        &HashMap::new(),
    )
    .await;
    assert!(!transaction_buffer.in_flight.contains(&first.hash()));

    let latest = later.saturating_add(TimeDiff::from_millis(1));
    assert_eq!(
        propose(&mut transaction_buffer, latest),
        vec![replacement.hash()]
    );
    assert!(!transaction_buffer.dead.contains(&first.hash()));
}

/// A transaction in flight is held for the one proposal this node accepted first, so another
/// proposal including it is rejected without blame. That proposal may still be finalized by the
/// other validators, in which case the transaction is held for it instead.
#[tokio::test]
async fn should_reject_second_proposal_of_transaction_in_flight_and_follow_the_finalized_one() {
    let mut rng = TestRng::new();
    let (reactor, effect_builder) = mock_effect_builder();
    let mut buffer = initialized_evm_buffer(20);
    set_evm_nonces(&mut buffer, [(evm_address(1), 0)]);
    let t0 = Timestamp::now();
    let t1 = t0.saturating_add(TimeDiff::from_millis(1));
    let t2 = t1.saturating_add(TimeDiff::from_millis(1));
    let transaction = evm_transaction(1, 0, &[], 0);
    let stored = [transaction.clone()];
    let nonces = HashMap::new();

    check_evm_nonces(
        &mut rng,
        &mut buffer,
        &reactor,
        effect_builder,
        proposed_block(t0, &[&transaction]),
        &stored,
        &nonces,
    )
    .await
    .expect("should be valid");

    // A sibling proposal including the same transaction.
    let error = check_evm_nonces(
        &mut rng,
        &mut buffer,
        &reactor,
        effect_builder,
        proposed_block(t1, &[&transaction]),
        &stored,
        &nonces,
    )
    .await
    .expect_err("should conflict");
    assert!(matches!(
        *error,
        InvalidProposalError::TransactionInFlight { held_for, .. } if held_for == t0
    ));
    assert!(error.is_subjective());
    // The proposal the transaction is held for is still accepted.
    check_evm_nonces(
        &mut rng,
        &mut buffer,
        &reactor,
        effect_builder,
        proposed_block(t0, &[&transaction]),
        &stored,
        &nonces,
    )
    .await
    .expect("should still be valid");

    // The other validators finalize the rejected proposal, and then a block after both proposals,
    // abandoning the one this node accepted.
    let finalized = finalized_block(&mut rng, 1, t1, &[&transaction]);
    let next = finalized_block(&mut rng, 2, t2, &[]);
    for block in [finalized, next] {
        handle_fully(
            &mut rng,
            &mut buffer,
            &reactor,
            effect_builder,
            Event::BlockFinalized(Box::new(block)),
            &stored,
            &nonces,
        )
        .await;
    }
    assert!(buffer.in_flight.holds_account(&transaction.hash()));

    execute_block(
        &mut rng,
        &mut buffer,
        1,
        t1,
        &[&transaction],
        [(evm_address(1), 1)],
    );
    assert!(!buffer.in_flight.contains(&transaction.hash()));
}

#[tokio::test]
async fn should_hold_reservation_of_finalized_transaction_until_executed() {
    let mut rng = TestRng::new();
    let (reactor, effect_builder) = mock_effect_builder();
    let mut transaction_buffer = initialized_evm_buffer(20);
    set_evm_nonces(&mut transaction_buffer, [(evm_address(1), 0)]);
    let now = Timestamp::now();
    let transaction = evm_transaction(1, 0, &[], 0);
    register_at(&mut transaction_buffer, &transaction, now);
    assert_eq!(
        propose(&mut transaction_buffer, now),
        vec![transaction.hash()]
    );

    let finalized = finalized_block(&mut rng, 1, now, &[&transaction]);
    let later = finalized_block(
        &mut rng,
        2,
        now.saturating_add(TimeDiff::from_millis(1)),
        &[],
    );
    for block in [finalized, later] {
        handle_fully(
            &mut rng,
            &mut transaction_buffer,
            &reactor,
            effect_builder,
            Event::BlockFinalized(Box::new(block)),
            &[],
            &HashMap::new(),
        )
        .await;
    }
    assert!(transaction_buffer.in_flight.contains(&transaction.hash()));

    execute_block(
        &mut rng,
        &mut transaction_buffer,
        1,
        now,
        &[&transaction],
        [(evm_address(1), 1)],
    );
    assert!(!transaction_buffer.in_flight.contains(&transaction.hash()));
    assert_eq!(
        transaction_buffer.evm_nonce_cache.get(&evm_account(1)),
        Some(1)
    );
}

#[tokio::test]
async fn should_recreate_evm_reservations_from_in_flight_proposals_after_restart() {
    let mut rng = TestRng::new();
    let (reactor, effect_builder) = mock_effect_builder();
    let now = Timestamp::now();
    let executed = TestBlockBuilder::new()
        .era(ERA_ONE)
        .height(5)
        .timestamp(now.saturating_sub(TimeDiff::from_seconds(1)))
        .state_root_hash(executed_tip(5).state_root_hash)
        .build(&mut rng);
    // In flight before the restart: a proposal, and a finalized block which hadn't executed.
    let proposed = evm_transaction(1, 0, &[(2, 0), (1, 1)], 0);
    let finalized_unexecuted = evm_transaction(3, 4, &[], 0);
    let stored = vec![proposed.clone(), finalized_unexecuted.clone()];

    // The restarted node has an empty buffer.
    let mut transaction_buffer = evm_transaction_buffer(&[], 20);
    <TransactionBuffer as InitializedComponent<ReactorEvent>>::set_state(
        &mut transaction_buffer,
        ComponentState::Initializing,
    );
    let _ = transaction_buffer.handle_event(
        effect_builder,
        &mut rng,
        Event::Initialize(vec![Block::V2(executed.clone())]),
    );
    assert_eq!(
        transaction_buffer.evm_nonce_cache.tip(),
        Some(executed_tip(5))
    );

    // The consensus protocol replays the blocks it had accepted or finalized.
    let replayed = [
        Event::BlockProposed(Box::new(proposed_block(now, &[&proposed]))),
        Event::BlockFinalized(Box::new(finalized_block(
            &mut rng,
            6,
            now.saturating_sub(TimeDiff::from_millis(1)),
            &[&finalized_unexecuted],
        ))),
    ];
    for event in replayed {
        handle_fully(
            &mut rng,
            &mut transaction_buffer,
            &reactor,
            effect_builder,
            event,
            &stored,
            &HashMap::new(),
        )
        .await;
    }

    let reservation = transaction_buffer
        .in_flight
        .get(&proposed.hash())
        .expect("proposal's reservation should be recreated");
    // Only the sender's account is reserved, not those of its authorizations.
    assert_eq!(reservation, Reservation::Account(evm_account(1)));
    assert!(transaction_buffer
        .in_flight
        .contains(&finalized_unexecuted.hash()));

    // A proposal colliding with the recreated reservations is rejected, without blaming its
    // proposer.
    let colliding = evm_transaction(1, 0, &[], 1);
    let error = check_evm_nonces(
        &mut rng,
        &mut transaction_buffer,
        &reactor,
        effect_builder,
        proposed_block(now.saturating_add(TimeDiff::from_millis(1)), &[&colliding]),
        std::slice::from_ref(&colliding),
        &HashMap::new(),
    )
    .await
    .expect_err("should collide");
    assert!(matches!(
        *error,
        InvalidProposalError::ReservationConflict { .. }
    ));
    assert!(error.is_subjective());

    // Nor does this node propose a transaction touching those accounts.
    register_at(&mut transaction_buffer, &colliding, now);
    set_evm_nonces(&mut transaction_buffer, [(evm_address(1), 0)]);
    assert!(propose(
        &mut transaction_buffer,
        now.saturating_add(TimeDiff::from_millis(2))
    )
    .is_empty());
}

#[tokio::test]
async fn should_not_reserve_replayed_finalized_block_which_already_executed() {
    let mut rng = TestRng::new();
    let (reactor, effect_builder) = mock_effect_builder();
    let now = Timestamp::now();
    let executed_transaction = evm_transaction(1, 0, &[], 0);
    let executed = TestBlockBuilder::new()
        .era(ERA_ONE)
        .height(5)
        .timestamp(now)
        .state_root_hash(executed_tip(5).state_root_hash)
        .transactions([&executed_transaction])
        .build(&mut rng);
    let mut transaction_buffer = evm_transaction_buffer(&[], 20);
    <TransactionBuffer as InitializedComponent<ReactorEvent>>::set_state(
        &mut transaction_buffer,
        ComponentState::Initializing,
    );
    let _ = transaction_buffer.handle_event(
        effect_builder,
        &mut rng,
        Event::Initialize(vec![Block::V2(executed)]),
    );

    let replayed = finalized_block(&mut rng, 5, now, &[&executed_transaction]);
    handle_fully(
        &mut rng,
        &mut transaction_buffer,
        &reactor,
        effect_builder,
        Event::BlockFinalized(Box::new(replayed)),
        std::slice::from_ref(&executed_transaction),
        &HashMap::new(),
    )
    .await;
    // Nor does a replayed proposal of it reserve anything.
    handle_fully(
        &mut rng,
        &mut transaction_buffer,
        &reactor,
        effect_builder,
        Event::BlockProposed(Box::new(proposed_block(now, &[&executed_transaction]))),
        std::slice::from_ref(&executed_transaction),
        &HashMap::new(),
    )
    .await;
    assert_eq!(transaction_buffer.in_flight.len(), 0);
}

#[tokio::test]
async fn should_accept_proposal_consuming_next_evm_nonces() {
    let mut rng = TestRng::new();
    let (reactor, effect_builder) = mock_effect_builder();
    let mut transaction_buffer = initialized_evm_buffer(20);
    transaction_buffer
        .evm_nonce_cache
        .reset_tip(executed_tip(0));
    // The authorizations' nonces are not checked, and their authorities are not reserved: account
    // 2, an authority of the first transaction, sends the second with its next nonce.
    let t0 = evm_transaction(1, 3, &[(2, 7)], 0);
    let t1 = evm_transaction(2, 7, &[(1, 4)], 0);
    let state_nonces = HashMap::from([(evm_address(1), 3), (evm_address(2), 7)]);

    // The nonces are not cached, so they are read from global state.
    let result = check_evm_nonces(
        &mut rng,
        &mut transaction_buffer,
        &reactor,
        effect_builder,
        proposed_block(Timestamp::now(), &[&t0, &t1]),
        &[t0.clone(), t1.clone()],
        &state_nonces,
    )
    .await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        transaction_buffer.evm_nonce_cache.get(&evm_account(2)),
        Some(7)
    );
    // Checking a valid proposal puts its accounts and transactions on hold.
    assert!(transaction_buffer.in_flight.contains(&t0.hash()));
    assert!(transaction_buffer.in_flight.contains(&t1.hash()));
    assert!(is_held(&transaction_buffer, &t0.hash()));
    assert!(is_held(&transaction_buffer, &t1.hash()));
}

#[tokio::test]
async fn should_reject_without_ban_proposal_referring_to_an_account_twice() {
    let mut rng = TestRng::new();
    let (reactor, effect_builder) = mock_effect_builder();
    let mut transaction_buffer = initialized_evm_buffer(20);
    transaction_buffer
        .evm_nonce_cache
        .reset_tip(executed_tip(0));
    // The nonces chain correctly, but account 1 sends both.
    let t0 = evm_transaction(1, 3, &[], 0);
    let t1 = evm_transaction(1, 4, &[], 0);
    let state_nonces = HashMap::from([(evm_address(1), 3)]);

    let error = check_evm_nonces(
        &mut rng,
        &mut transaction_buffer,
        &reactor,
        effect_builder,
        proposed_block(Timestamp::now(), &[&t0, &t1]),
        &[t0.clone(), t1.clone()],
        &state_nonces,
    )
    .await
    .expect_err("should be invalid");
    match *error {
        InvalidProposalError::ReservationConflict {
            transaction_hash,
            account,
            reserved_by,
        } => {
            assert_eq!(transaction_hash, t1.hash());
            assert_eq!(account, evm_account(1));
            assert_eq!(reserved_by, t0.hash());
        }
        ref other => panic!("unexpected error {other:?}"),
    }
    // Rejected without banning the proposer.
    assert!(error.is_subjective());
}

#[tokio::test]
async fn should_ban_proposer_of_evm_transaction_with_wrong_nonce() {
    let mut rng = TestRng::new();
    let (reactor, effect_builder) = mock_effect_builder();
    let mut transaction_buffer = initialized_evm_buffer(20);
    transaction_buffer
        .evm_nonce_cache
        .reset_tip(executed_tip(0));
    let t0 = evm_transaction(1, 0, &[], 0);
    // Skips nonce 0.
    let t1 = evm_transaction(1, 1, &[], 0);
    let stored = [t0.clone(), t1.clone()];

    let error = check_evm_nonces(
        &mut rng,
        &mut transaction_buffer,
        &reactor,
        effect_builder,
        proposed_block(Timestamp::now(), &[&t1]),
        &stored,
        &HashMap::new(),
    )
    .await
    .expect_err("should be invalid");
    match *error {
        InvalidProposalError::InvalidEvmNonce {
            transaction_hash,
            mismatch,
        } => {
            assert_eq!(transaction_hash, t1.hash());
            assert_eq!(
                mismatch,
                NonceMismatch {
                    account: evm_account(1),
                    expected: 0,
                    actual: 1,
                }
            );
        }
        ref other => panic!("unexpected error {other:?}"),
    }
    assert!(!error.is_subjective());

    // An already consumed nonce is invalid too.
    set_evm_nonces(&mut transaction_buffer, [(evm_address(1), 1)]);
    let error = check_evm_nonces(
        &mut rng,
        &mut transaction_buffer,
        &reactor,
        effect_builder,
        proposed_block(Timestamp::now(), &[&t0]),
        &stored,
        &HashMap::new(),
    )
    .await
    .expect_err("should be invalid");
    assert!(matches!(
        *error,
        InvalidProposalError::InvalidEvmNonce { .. }
    ));
    assert!(!error.is_subjective());
}

#[tokio::test]
async fn should_reject_proposal_without_blame_when_evm_nonces_are_unknown() {
    let mut rng = TestRng::new();
    let (reactor, effect_builder) = mock_effect_builder();
    // No block has executed yet.
    let mut transaction_buffer = initialized_evm_buffer(20);
    transaction_buffer.evm_nonce_cache = EvmNonceCache::new(10, Default::default());
    let t0 = evm_transaction(1, 0, &[], 0);

    let error = check_evm_nonces(
        &mut rng,
        &mut transaction_buffer,
        &reactor,
        effect_builder,
        proposed_block(Timestamp::now(), &[&t0]),
        std::slice::from_ref(&t0),
        &HashMap::new(),
    )
    .await
    .expect_err("should be rejected");
    assert!(matches!(
        *error,
        InvalidProposalError::EvmNonceUnavailable { .. }
    ));
    assert!(error.is_subjective());
}

#[tokio::test]
async fn should_fetch_missing_evm_nonces_before_proposing() {
    let mut rng = TestRng::new();
    let (reactor, effect_builder) = mock_effect_builder();
    let mut transaction_buffer = initialized_evm_buffer(20);
    transaction_buffer
        .evm_nonce_cache
        .reset_tip(executed_tip(0));
    let now = Timestamp::now();
    let t4 = evm_transaction(1, 4, &[], 0);
    register_at(&mut transaction_buffer, &t4, now);

    let (sender, receiver) = futures::channel::oneshot::channel();
    let event = Event::Request(TransactionBufferRequest::GetAppendableBlock {
        timestamp: now,
        era_id: ERA_ONE,
        responder: Responder::without_shutdown(sender),
        request_expiry: now.saturating_add(TimeDiff::from_seconds(10)),
    });
    handle_fully(
        &mut rng,
        &mut transaction_buffer,
        &reactor,
        effect_builder,
        event,
        &[],
        &HashMap::from([(evm_address(1), 4)]),
    )
    .await;
    let appendable_block = receiver.await.unwrap();
    assert_eq!(appendable_block.transaction_hashes().len(), 1);
    assert!(appendable_block.transaction_hashes().contains(&t4.hash()));
}

/// A signed EVM transaction from a fixed sender, with a random input so that each call yields a
/// distinct hash.
fn signed_evm_transaction_from_rng(nonce: u64, rng: &mut TestRng) -> Transaction {
    evm_transaction(0x11, nonce, &[], rng.gen())
}

#[test]
fn should_expire_evm_transaction_by_recorded_timestamp_and_ttl() {
    let mut rng = TestRng::new();
    let transaction = signed_evm_transaction_from_rng(0, &mut rng);
    assert!(transaction.timestamp().is_none());
    let mut transaction_buffer = evm_transaction_buffer(&[], 20);
    let timestamp = Timestamp::now().saturating_sub(TimeDiff::from_seconds(10));
    let ttl = TimeDiff::from_seconds(600);

    transaction_buffer.register_transaction(transaction.clone(), Some((timestamp, ttl)));

    let (expiry, maybe_footprint) = transaction_buffer
        .buffer
        .get(&transaction.hash())
        .expect("should be buffered");
    assert_eq!(*expiry, timestamp.saturating_add(ttl));
    let footprint = maybe_footprint.as_ref().expect("should have footprint");
    assert_eq!((footprint.timestamp(), footprint.ttl()), (timestamp, ttl));
}

#[test]
fn should_treat_evm_transaction_without_record_as_received_now() {
    let mut rng = TestRng::new();
    let transaction = signed_evm_transaction_from_rng(0, &mut rng);
    let mut transaction_buffer = evm_transaction_buffer(&[], 20);

    let before = Timestamp::now();
    transaction_buffer.register_transaction(transaction.clone(), None);
    let after = Timestamp::now();

    let (_, maybe_footprint) = transaction_buffer
        .buffer
        .get(&transaction.hash())
        .expect("should be buffered");
    let footprint = maybe_footprint.as_ref().expect("should have footprint");
    assert!(before <= footprint.timestamp() && footprint.timestamp() <= after);
    assert_eq!(
        footprint.ttl(),
        transaction_buffer.chainspec.evm_config.transaction_ttl
    );
}

/// A proposal failing the check gives up both the reservations and the holds the check took,
/// including those of its transactions which were valid themselves.
#[tokio::test]
async fn should_release_holds_of_proposal_failing_the_check() {
    let mut rng = TestRng::new();
    let (reactor, effect_builder) = mock_effect_builder();
    let mut transaction_buffer = initialized_evm_buffer(20);
    set_evm_nonces(
        &mut transaction_buffer,
        [(evm_address(1), 0), (evm_address(2), 0)],
    );
    let now = Timestamp::now();
    let valid = evm_transaction(1, 0, &[], 0);
    let skipping = evm_transaction(2, 1, &[], 0);

    let error = check_evm_nonces(
        &mut rng,
        &mut transaction_buffer,
        &reactor,
        effect_builder,
        proposed_block(now, &[&valid, &skipping]),
        &[valid.clone(), skipping.clone()],
        &HashMap::new(),
    )
    .await
    .expect_err("should be invalid");
    assert!(matches!(
        *error,
        InvalidProposalError::InvalidEvmNonce { .. }
    ));
    assert_eq!(transaction_buffer.in_flight.len(), 0);
    assert!(!is_held(&transaction_buffer, &valid.hash()));
    assert!(!is_held(&transaction_buffer, &skipping.hash()));
    assert!(transaction_buffer.hold.is_empty());

    // So this node may still propose the valid one.
    register_at(&mut transaction_buffer, &valid, now);
    assert_eq!(
        propose(
            &mut transaction_buffer,
            now.saturating_add(TimeDiff::from_millis(1))
        ),
        vec![valid.hash()]
    );
}

/// The sender of each EVM transaction of a finalized block is locked until the block has
/// executed, and released then.
#[tokio::test]
async fn should_release_sender_locks_once_finalized_block_executes() {
    let mut rng = TestRng::new();
    let (reactor, effect_builder) = mock_effect_builder();
    let mut transaction_buffer = initialized_evm_buffer(20);
    set_evm_nonces(&mut transaction_buffer, [(evm_address(1), 0)]);
    let now = Timestamp::now();
    let transaction = evm_transaction(1, 0, &[(2, 0)], 0);
    register_at(&mut transaction_buffer, &transaction, now);
    assert_eq!(
        propose(&mut transaction_buffer, now),
        vec![transaction.hash()]
    );

    let finalized_at = now.saturating_add(TimeDiff::from_millis(1));
    let finalized = finalized_block(&mut rng, 1, finalized_at, &[&transaction]);
    handle_fully(
        &mut rng,
        &mut transaction_buffer,
        &reactor,
        effect_builder,
        Event::BlockFinalized(Box::new(finalized)),
        std::slice::from_ref(&transaction),
        &HashMap::new(),
    )
    .await;
    assert!(transaction_buffer
        .in_flight
        .holds_account(&transaction.hash()));

    let block = TestBlockBuilder::new()
        .era(ERA_ONE)
        .height(1)
        .timestamp(finalized_at)
        .state_root_hash(executed_tip(1).state_root_hash)
        .transactions([&transaction])
        .build(&mut rng);
    assert_eq!(transaction_buffer.unlocked_evm_transactions(&block), vec![]);
    transaction_buffer.register_block(&block, Some(BTreeMap::from([(evm_address(1), 1)])));
    assert_eq!(transaction_buffer.in_flight.len(), 0);
    assert!(transaction_buffer.finalized_heights.is_empty());
}

/// An executed block this node saw finalized whose EVM transaction doesn't hold its sender's
/// account is reported. One it didn't see finalized, e.g. synced from peers, isn't checked.
#[tokio::test]
async fn should_report_executed_evm_transaction_whose_sender_was_not_locked() {
    let mut rng = TestRng::new();
    let (reactor, effect_builder) = mock_effect_builder();
    let mut transaction_buffer = initialized_evm_buffer(20);
    let now = Timestamp::now();
    // The transaction can't be read, so finalizing its block can't lock its sender.
    let unlocked = evm_transaction(1, 0, &[], 0);
    let finalized = finalized_block(&mut rng, 1, now, &[&unlocked]);
    handle_fully(
        &mut rng,
        &mut transaction_buffer,
        &reactor,
        effect_builder,
        Event::BlockFinalized(Box::new(finalized)),
        &[],
        &HashMap::new(),
    )
    .await;
    assert!(!transaction_buffer.in_flight.holds_account(&unlocked.hash()));

    let block_at = |rng: &mut TestRng, height: u64| {
        TestBlockBuilder::new()
            .era(ERA_ONE)
            .height(height)
            .timestamp(now)
            .state_root_hash(executed_tip(height).state_root_hash)
            .transactions([&unlocked])
            .build(rng)
    };
    let finalized = block_at(&mut rng, 1);
    assert_eq!(
        transaction_buffer.unlocked_evm_transactions(&finalized),
        vec![unlocked.hash()]
    );
    let synced = block_at(&mut rng, 2);
    assert_eq!(
        transaction_buffer.unlocked_evm_transactions(&synced),
        vec![]
    );
}

// Validating an EVM transaction of an incoming proposal:
//
// * A sender locked by a transaction in flight, i.e. in this node's own proposal or in a proposal
//   it acknowledged as valid, blocks every other transaction of that sender, whatever its nonce.
// * The lock is only lifted once the block including the locking transaction has executed, or its
//   proposal timed out, i.e. a block with a later timestamp was finalized without it.
// * A sender which isn't locked must still send its next transaction in line: its nonce must be
//   the account's nonce in the state of the highest executed block.

const SENDER_1: u8 = 1;
const SENDER_2: u8 = 2;

/// Checks a proposal at `timestamp` of `transactions`, the nonces of accounts not cached being
/// `state_nonces`.
async fn check_proposal(
    rng: &mut TestRng,
    transaction_buffer: &mut TransactionBuffer,
    timestamp: Timestamp,
    transactions: &[&Transaction],
    state_nonces: &HashMap<evm::Address, u64>,
) -> Result<(), Box<InvalidProposalError>> {
    let (reactor, effect_builder) = mock_effect_builder();
    let stored: Vec<Transaction> = transactions.iter().copied().cloned().collect();
    check_evm_nonces(
        rng,
        transaction_buffer,
        &reactor,
        effect_builder,
        proposed_block(timestamp, transactions),
        &stored,
        state_nonces,
    )
    .await
}

/// Asserts that `result` rejects `incoming` because `locked_by` locks its sender `sender`, without
/// banning the proposer, and that the rejection left nothing of `incoming` in flight or on hold.
fn assert_blocked_by_lock(
    transaction_buffer: &TransactionBuffer,
    result: Result<(), Box<InvalidProposalError>>,
    incoming: &Transaction,
    sender: u8,
    locked_by: &Transaction,
) {
    let error = result.expect_err("a locked sender should block the incoming transaction");
    match *error {
        InvalidProposalError::ReservationConflict {
            transaction_hash,
            account,
            reserved_by,
        } => {
            assert_eq!(transaction_hash, incoming.hash());
            assert_eq!(account, evm_account(sender));
            assert_eq!(reserved_by, locked_by.hash());
        }
        ref other => panic!("expected a reservation conflict, got {other:?}"),
    }
    assert!(error.is_subjective(), "a lock conflict should not ban");
    assert!(!transaction_buffer.in_flight.contains(&incoming.hash()));
    assert!(!is_held(transaction_buffer, &incoming.hash()));
}

/// Asserts that `error` rejects `transaction_hash` for not consuming `sender`'s next nonce
/// `expected`, but `actual`.
fn assert_not_next_in_line(
    error: &InvalidProposalError,
    transaction_hash: TransactionHash,
    sender: u8,
    expected: u64,
    actual: u64,
) {
    match error {
        InvalidProposalError::InvalidEvmNonce {
            transaction_hash: rejected,
            mismatch,
        } => {
            assert_eq!(*rejected, transaction_hash);
            assert_eq!(
                *mismatch,
                NonceMismatch {
                    account: evm_account(sender),
                    expected,
                    actual,
                }
            );
        }
        other => panic!("expected an invalid nonce, got {other:?}"),
    }
}

/// Transactions of `sender` with nonces `nonces`, distinct from the test transactions with salt 0.
fn transactions_of(sender: u8, nonces: &[u64]) -> Vec<Transaction> {
    nonces
        .iter()
        .map(|nonce| evm_transaction(sender, *nonce, &[], 1))
        .collect()
}

#[tokio::test]
async fn sender_locked_by_own_proposal_blocks_incoming_transaction_whatever_its_nonce() {
    let mut rng = TestRng::new();
    let mut transaction_buffer = initialized_evm_buffer(20);
    set_evm_nonces(&mut transaction_buffer, [(evm_address(SENDER_1), 1)]);
    let now = Timestamp::now();
    let locked = evm_transaction(SENDER_1, 1, &[], 0);
    register_at(&mut transaction_buffer, &locked, now);
    assert_eq!(propose(&mut transaction_buffer, now), vec![locked.hash()]);

    // The next nonce after the locked one, the same nonce, and a lower one are all blocked.
    let mut timestamp = now;
    for incoming in transactions_of(SENDER_1, &[2, 1, 0, 3]) {
        timestamp = timestamp.saturating_add(TimeDiff::from_millis(1));
        let result = check_proposal(
            &mut rng,
            &mut transaction_buffer,
            timestamp,
            &[&incoming],
            &HashMap::new(),
        )
        .await;
        assert_blocked_by_lock(&transaction_buffer, result, &incoming, SENDER_1, &locked);
    }
}

#[tokio::test]
async fn sender_locked_by_acknowledged_proposal_blocks_incoming_transaction_whatever_its_nonce() {
    let mut rng = TestRng::new();
    let mut transaction_buffer = initialized_evm_buffer(20);
    set_evm_nonces(&mut transaction_buffer, [(evm_address(SENDER_1), 1)]);
    let now = Timestamp::now();
    let locked = evm_transaction(SENDER_1, 1, &[], 0);
    check_proposal(
        &mut rng,
        &mut transaction_buffer,
        now,
        &[&locked],
        &HashMap::new(),
    )
    .await
    .expect("the first proposal should be valid");

    let mut timestamp = now;
    for incoming in transactions_of(SENDER_1, &[2, 1, 0, 3]) {
        timestamp = timestamp.saturating_add(TimeDiff::from_millis(1));
        let result = check_proposal(
            &mut rng,
            &mut transaction_buffer,
            timestamp,
            &[&incoming],
            &HashMap::new(),
        )
        .await;
        assert_blocked_by_lock(&transaction_buffer, result, &incoming, SENDER_1, &locked);
    }
    // Nor does this node propose any of them.
    for transaction in transactions_of(SENDER_1, &[2, 1]) {
        register_at(&mut transaction_buffer, &transaction, now);
    }
    assert_eq!(
        propose(
            &mut transaction_buffer,
            timestamp.saturating_add(TimeDiff::from_millis(1))
        ),
        vec![]
    );
}

#[tokio::test]
async fn sender_lock_blocks_only_its_own_sender() {
    let mut rng = TestRng::new();
    let mut transaction_buffer = initialized_evm_buffer(20);
    set_evm_nonces(
        &mut transaction_buffer,
        [(evm_address(SENDER_1), 1), (evm_address(SENDER_2), 0)],
    );
    let now = Timestamp::now();
    let locked = evm_transaction(SENDER_1, 1, &[], 0);
    check_proposal(
        &mut rng,
        &mut transaction_buffer,
        now,
        &[&locked],
        &HashMap::new(),
    )
    .await
    .expect("the first proposal should be valid");

    // Another sender's next transaction is accepted.
    let other_sender = evm_transaction(SENDER_2, 0, &[], 0);
    check_proposal(
        &mut rng,
        &mut transaction_buffer,
        now.saturating_add(TimeDiff::from_millis(1)),
        &[&other_sender],
        &HashMap::new(),
    )
    .await
    .expect("a transaction of another sender should not be blocked");
}

#[tokio::test]
async fn sender_lock_is_lifted_once_locking_transaction_has_executed() {
    let mut rng = TestRng::new();
    let (reactor, effect_builder) = mock_effect_builder();
    let mut transaction_buffer = initialized_evm_buffer(20);
    set_evm_nonces(&mut transaction_buffer, [(evm_address(SENDER_1), 1)]);
    let now = Timestamp::now();
    let locked = evm_transaction(SENDER_1, 1, &[], 0);
    let next = evm_transaction(SENDER_1, 2, &[], 0);
    check_proposal(
        &mut rng,
        &mut transaction_buffer,
        now,
        &[&locked],
        &HashMap::new(),
    )
    .await
    .expect("the first proposal should be valid");

    // Finalized, but not yet executed: still locked.
    let finalized_at = now.saturating_add(TimeDiff::from_millis(1));
    let finalized = finalized_block(&mut rng, 1, finalized_at, &[&locked]);
    handle_fully(
        &mut rng,
        &mut transaction_buffer,
        &reactor,
        effect_builder,
        Event::BlockFinalized(Box::new(finalized)),
        std::slice::from_ref(&locked),
        &HashMap::new(),
    )
    .await;
    let result = check_proposal(
        &mut rng,
        &mut transaction_buffer,
        finalized_at.saturating_add(TimeDiff::from_millis(1)),
        &[&next],
        &HashMap::new(),
    )
    .await;
    assert_blocked_by_lock(&transaction_buffer, result, &next, SENDER_1, &locked);

    // Executed: the lock is lifted, and the next transaction in line is accepted.
    execute_block(
        &mut rng,
        &mut transaction_buffer,
        1,
        finalized_at,
        &[&locked],
        [(evm_address(SENDER_1), 2)],
    );
    let after_execution = finalized_at.saturating_add(TimeDiff::from_millis(2));
    check_proposal(
        &mut rng,
        &mut transaction_buffer,
        after_execution,
        &[&next],
        &HashMap::new(),
    )
    .await
    .expect("the sender's next transaction should be accepted once the lock is lifted");

    // Which locks the sender in turn.
    let after_next = evm_transaction(SENDER_1, 3, &[], 0);
    let result = check_proposal(
        &mut rng,
        &mut transaction_buffer,
        after_execution.saturating_add(TimeDiff::from_millis(1)),
        &[&after_next],
        &HashMap::new(),
    )
    .await;
    assert_blocked_by_lock(&transaction_buffer, result, &after_next, SENDER_1, &next);
}

#[tokio::test]
async fn sender_lock_is_lifted_once_locking_proposal_timed_out() {
    let mut rng = TestRng::new();
    let (reactor, effect_builder) = mock_effect_builder();
    let mut transaction_buffer = initialized_evm_buffer(20);
    set_evm_nonces(&mut transaction_buffer, [(evm_address(SENDER_1), 1)]);
    let now = Timestamp::now();
    let locked = evm_transaction(SENDER_1, 1, &[], 0);
    check_proposal(
        &mut rng,
        &mut transaction_buffer,
        now,
        &[&locked],
        &HashMap::new(),
    )
    .await
    .expect("the first proposal should be valid");

    // A block with a later timestamp is finalized without the locking transaction: its proposal
    // was abandoned, so the lock is lifted.
    let later = now.saturating_add(TimeDiff::from_millis(1));
    let other_block = finalized_block(&mut rng, 1, later, &[]);
    handle_fully(
        &mut rng,
        &mut transaction_buffer,
        &reactor,
        effect_builder,
        Event::BlockFinalized(Box::new(other_block)),
        &[],
        &HashMap::new(),
    )
    .await;
    assert!(!transaction_buffer.in_flight.contains(&locked.hash()));
    assert!(!is_held(&transaction_buffer, &locked.hash()));

    // The locking transaction never executed, so the sender's nonce is still 1: a transaction
    // following on from it isn't next in line, and is invalid now.
    let following = evm_transaction(SENDER_1, 2, &[], 0);
    let error = check_proposal(
        &mut rng,
        &mut transaction_buffer,
        later.saturating_add(TimeDiff::from_millis(1)),
        &[&following],
        &HashMap::new(),
    )
    .await
    .expect_err("a transaction which isn't next in line should be invalid");
    assert_not_next_in_line(&error, following.hash(), SENDER_1, 1, 2);
    assert!(!error.is_subjective());

    // The next in line is accepted, be it the abandoned transaction or a competing one.
    let competing = evm_transaction(SENDER_1, 1, &[], 1);
    check_proposal(
        &mut rng,
        &mut transaction_buffer,
        later.saturating_add(TimeDiff::from_millis(2)),
        &[&competing],
        &HashMap::new(),
    )
    .await
    .expect("the sender's next transaction should be accepted once the lock is lifted");
}

#[tokio::test]
async fn unlocked_sender_must_send_its_next_transaction_in_line() {
    let mut rng = TestRng::new();
    let mut transaction_buffer = initialized_evm_buffer(20);
    // The nonce isn't cached, so it is read from global state.
    transaction_buffer
        .evm_nonce_cache
        .reset_tip(executed_tip(0));
    let state_nonces = HashMap::from([(evm_address(SENDER_1), 5)]);
    let now = Timestamp::now();

    let mut timestamp = now;
    for nonce in [6, 7, 4, 0] {
        timestamp = timestamp.saturating_add(TimeDiff::from_millis(1));
        let incoming = evm_transaction(SENDER_1, nonce, &[], 0);
        let error = check_proposal(
            &mut rng,
            &mut transaction_buffer,
            timestamp,
            &[&incoming],
            &state_nonces,
        )
        .await
        .expect_err("a transaction which isn't next in line should be invalid");
        assert_not_next_in_line(&error, incoming.hash(), SENDER_1, 5, nonce);
        // Its proposer is banned, and nothing is left locked.
        assert!(!error.is_subjective());
        assert_eq!(transaction_buffer.in_flight.len(), 0);
        assert!(!is_held(&transaction_buffer, &incoming.hash()));
    }

    let next_in_line = evm_transaction(SENDER_1, 5, &[], 0);
    check_proposal(
        &mut rng,
        &mut transaction_buffer,
        timestamp.saturating_add(TimeDiff::from_millis(1)),
        &[&next_in_line],
        &state_nonces,
    )
    .await
    .expect("the sender's next transaction in line should be accepted");
    assert!(transaction_buffer
        .in_flight
        .holds_account(&next_in_line.hash()));
}
