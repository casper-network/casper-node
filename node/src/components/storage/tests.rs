//! Unit tests for the storage component.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    convert::TryInto,
    fs::{self, File},
    io,
    iter::{self},
    path::{Path, PathBuf},
    sync::Arc,
};

use once_cell::sync::Lazy;
use rand::{prelude::SliceRandom, Rng};
use serde::{Deserialize, Serialize};
use smallvec::smallvec;

use casper_storage::block_store::{
    lmdb::{ExecutionResultWithTransactionHeader, TransactionWithApprovals},
    types::{
        ApprovalsHashes, BlockExtensions, BlockHashHeightAndEra, BlockTransfers,
        CanonicalExpirations,
    },
};
use casper_types::{
    execution::{Effects, ExecutionResult, ExecutionResultV2},
    generate_ed25519_keypair,
    global_state::TrieMerkleProof,
    testing::TestRng,
    ApprovalsHash, AvailableBlockRange, Block, BlockHash, BlockHeader, BlockHeaderWithSignatures,
    BlockSignatures, BlockSignaturesV2, BlockV2, CLValue, ChainNameDigest, Chainspec,
    ChainspecRawBytes, Deploy, DeployHash, Digest, EraId, EvmConfig, ExecutionInfo,
    FinalitySignature, FinalitySignatureV2, Gas, InitiatorAddr, Key, ProtocolVersion, PublicKey,
    SecretKey, StoredValue, TestBlockBuilder, TestBlockV1Builder, TimeDiff, Timestamp, Transaction,
    TransactionConfig, TransactionHash, TransactionV1Hash, Transfer, TransferV2, U512,
};
use tempfile::tempdir;

use super::{
    move_storage_files_to_network_subdir, open_block_store,
    should_move_storage_files_to_network_subdir, Config, Storage, FORCE_RESYNC_FILE_NAME,
};
use crate::{
    components::fetcher::{FetchItem, FetchResponse},
    effect::{
        requests::{MarkBlockCompletedRequest, StorageRequest},
        Multiple,
    },
    testing::{ComponentHarness, UnitTestEvent},
    types::{
        sync_leap_validation_metadata::SyncLeapValidationMetaData,
        transaction::transaction_v1_builder::TransactionV1Builder, BlockWithMetadata,
        SyncLeapIdentifier,
    },
    utils::{Loadable, WithDir},
};

const RECENT_ERA_COUNT: u64 = 7;
const MAX_TTL: TimeDiff = TimeDiff::from_seconds(86400);

impl Storage {
    /// Directly returns a transaction with its finalized approvals.
    ///
    /// # Panics
    ///
    /// Panics if an I/O error occurs.
    pub(crate) fn get_transaction_with_finalized_approvals_by_hash(
        &self,
        transaction_hash: &TransactionHash,
    ) -> Option<TransactionWithApprovals> {
        self.block_store
            .read_transaction_with_finalized_approvals(*transaction_hash)
            .expect("could not retrieve a transaction with finalized approvals from storage")
    }

    pub(crate) fn read_execution_info(
        &self,
        transaction_hash: TransactionHash,
    ) -> Option<ExecutionInfo> {
        self.block_store
            .read_execution_info(transaction_hash)
            .expect("should read execution info")
    }
}

fn new_config(harness: &ComponentHarness<UnitTestEvent>) -> Config {
    const MIB: usize = 1024 * 1024;

    // Restrict all stores to 50 mibibytes, to catch issues before filling up the entire disk.
    Config {
        path: harness.tmp.path().join("storage"),
        max_block_store_size: 50 * MIB,
        max_deploy_store_size: 50 * MIB,
        max_deploy_metadata_store_size: 50 * MIB,
        max_state_store_size: 50 * MIB,
        enable_mem_deduplication: true,
        mem_pool_prune_interval: 4,
    }
}

fn block_headers_into_heights(block_headers: &[BlockHeader]) -> Vec<u64> {
    block_headers
        .iter()
        .map(|block_header| block_header.height())
        .collect()
}

fn block_headers_with_signatures_into_heights(
    block_headers_with_signatures: &[BlockHeaderWithSignatures],
) -> Vec<u64> {
    block_headers_with_signatures
        .iter()
        .map(|block_header_with_signatures| block_header_with_signatures.block_header().height())
        .collect()
}

fn create_sync_leap_test_chain(
    non_signed_blocks: &[u64], // indices of blocks to not be signed
    include_switch_block_at_tip: bool,
    maybe_recent_era_count: Option<u64>, // if Some, override default `RECENT_ERA_COUNT`
) -> (Storage, Chainspec, Vec<Block>) {
    // Test chain:
    //      S0      S1 B2 B3 S4 B5 B6 S7 B8 B9 S10 B11 B12
    //  era 0 | era 1 | era 2  | era 3  | era 4   | era 5 ...
    //  where
    //   S - switch block
    //   B - non-switch block

    // If `include_switch_block_at_tip`, the additional switch block of height 13 will be added at
    // the tip of the chain.
    let (chainspec, _) = <(Chainspec, ChainspecRawBytes)>::from_resources("local");
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture_from_parts(
        &harness,
        None,
        Some(chainspec.protocol_version()),
        None,
        None,
        maybe_recent_era_count,
    );

    let mut trusted_validator_weights = BTreeMap::new();

    let (validator_secret_key, validator_public_key) = generate_ed25519_keypair();
    trusted_validator_weights.insert(validator_public_key, U512::from(2000000000000u64));

    let mut blocks: Vec<Block> = vec![];
    let block_count = 13 + include_switch_block_at_tip as u64;
    (0_u64..block_count).for_each(|height| {
        let is_switch = height == 0 || height % 3 == 1;
        let era_id = EraId::from(match height {
            0 => 0,
            1 => 1,
            _ => (height + 4) / 3,
        });
        let parent_hash = if height == 0 {
            BlockHash::new(Digest::default())
        } else {
            *blocks.get((height - 1) as usize).unwrap().hash()
        };

        let block = TestBlockBuilder::new()
            .era(era_id)
            .height(height)
            .protocol_version(chainspec.protocol_version())
            .parent_hash(parent_hash)
            .validator_weights(trusted_validator_weights.clone())
            .switch_block(is_switch)
            .build_versioned(&mut harness.rng);

        blocks.push(block);
    });
    blocks.iter().for_each(|block| {
        assert!(put_block(
            &mut harness,
            &mut storage,
            Arc::new(block.clone()),
        ));

        let fs = FinalitySignatureV2::create(
            *block.hash(),
            block.height(),
            block.era_id(),
            chainspec.name_hash(),
            &validator_secret_key,
        );
        assert!(fs.is_verified().is_ok());

        let mut block_signatures = BlockSignaturesV2::new(
            *block.hash(),
            block.height(),
            block.era_id(),
            chainspec.name_hash(),
        );
        block_signatures.insert_signature(fs.public_key().clone(), *fs.signature());

        if !non_signed_blocks.contains(&block.height()) {
            assert!(put_block_signatures(
                &mut harness,
                &mut storage,
                block_signatures.into(),
            ));
            storage.completed_blocks.insert(block.height());
        }
    });
    (storage, chainspec, blocks)
}

/// Storage component test fixture.
///
/// Creates a storage component in a temporary directory.
///
/// # Panics
///
/// Panics if setting up the storage fixture fails.
fn storage_fixture(harness: &ComponentHarness<UnitTestEvent>) -> Storage {
    let cfg = new_config(harness);
    let cfg = WithDir::new(harness.tmp.path(), cfg);
    let protocol_version = ProtocolVersion::from_parts(1, 0, 0);
    let (root, mut block_store) =
        open_block_store(&cfg, "test").expect("could not open block store fixture");
    block_store
        .prune_for_hard_reset(None, protocol_version)
        .expect("could not prune block store fixture");
    let mut storage = Storage::new(
        &cfg,
        root,
        block_store,
        protocol_version,
        EraId::default(),
        "test",
        MAX_TTL.into(),
        RECENT_ERA_COUNT,
        None,
        false,
        TransactionConfig::default(),
        EvmConfig::default(),
    )
    .expect("could not create storage component fixture");
    storage.initialize_for_test();
    storage
}

/// Storage component test fixture.
///
/// Creates a storage component in a temporary directory.
///
/// # Panics
///
/// Panics if setting up the storage fixture fails.
fn storage_fixture_from_parts(
    harness: &ComponentHarness<UnitTestEvent>,
    hard_reset_to_start_of_era: Option<EraId>,
    protocol_version: Option<ProtocolVersion>,
    network_name: Option<&str>,
    max_ttl: Option<TimeDiff>,
    recent_era_count: Option<u64>,
) -> Storage {
    let cfg = new_config(harness);
    let cfg = WithDir::new(harness.tmp.path(), cfg);
    let network_name = network_name.unwrap_or("test");
    let protocol_version = protocol_version.unwrap_or(ProtocolVersion::V1_0_0);
    let (root, mut block_store) =
        open_block_store(&cfg, network_name).expect("could not open block store fixture");
    block_store
        .prune_for_hard_reset(hard_reset_to_start_of_era, protocol_version)
        .expect("could not prune block store fixture");
    let mut storage = Storage::new(
        &cfg,
        root,
        block_store,
        protocol_version,
        EraId::default(),
        network_name,
        max_ttl.unwrap_or(MAX_TTL).into(),
        recent_era_count.unwrap_or(RECENT_ERA_COUNT),
        None,
        false,
        TransactionConfig::default(),
        EvmConfig::default(),
    )
    .expect("could not create storage component fixture from parts");
    storage.initialize_for_test();
    storage
}

/// Storage component test fixture with force resync enabled.
///
/// Creates a storage component in a given temporary directory.
///
/// # Panics
///
/// Panics if setting up the storage fixture fails.
fn storage_fixture_with_force_resync(cfg: &WithDir<Config>) -> Storage {
    let protocol_version = ProtocolVersion::from_parts(1, 0, 0);
    let (root, mut block_store) =
        open_block_store(cfg, "test").expect("could not open block store fixture");
    block_store
        .prune_for_hard_reset(None, protocol_version)
        .expect("could not prune block store fixture");
    let mut storage = Storage::new(
        cfg,
        root,
        block_store,
        protocol_version,
        EraId::default(),
        "test",
        MAX_TTL.into(),
        RECENT_ERA_COUNT,
        None,
        true,
        TransactionConfig::default(),
        EvmConfig::default(),
    )
    .expect("could not create storage component fixture");
    storage.initialize_for_test();
    storage
}

/// Storage component test fixture.
///
/// Creates a storage component in a temporary directory, but with a hard reset to a specified era.
///
/// # Panics
///
/// Panics if setting up the storage fixture fails.
fn storage_fixture_with_hard_reset(
    harness: &ComponentHarness<UnitTestEvent>,
    reset_era_id: EraId,
) -> Storage {
    storage_fixture_from_parts(
        harness,
        Some(reset_era_id),
        Some(ProtocolVersion::from_parts(1, 1, 0)),
        None,
        None,
        None,
    )
}

/// Creates 3 random signatures for the given block.
fn random_signatures(
    rng: &mut TestRng,
    block_hash: BlockHash,
    block_height: u64,
    era_id: EraId,
    chain_name_hash: ChainNameDigest,
) -> BlockSignatures {
    let mut block_signatures =
        BlockSignaturesV2::new(block_hash, block_height, era_id, chain_name_hash);
    for _ in 0..3 {
        let secret_key = SecretKey::random(rng);
        let signature = FinalitySignatureV2::create(
            block_hash,
            block_height,
            era_id,
            chain_name_hash,
            &secret_key,
        );
        block_signatures.insert_signature(signature.public_key().clone(), *signature.signature());
    }
    block_signatures.into()
}

/// Loads a block from a storage component.
fn get_block(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    block_hash: BlockHash,
) -> Option<Block> {
    let response = harness.send_request(storage, move |responder| {
        StorageRequest::GetBlock {
            block_hash,
            responder,
        }
        .into()
    });
    assert!(harness.is_idle());
    response
}

fn is_block_stored(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    block_hash: BlockHash,
) -> bool {
    let response = harness.send_request(storage, move |responder| {
        StorageRequest::IsBlockStored {
            block_hash,
            responder,
        }
        .into()
    });
    assert!(harness.is_idle());
    response
}

/// Loads a block header by height from a storage component.
/// Requesting a block header by height is required currently by the RPC
/// component.
fn get_block_header_by_height(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    block_height: u64,
    only_from_available_block_range: bool,
) -> Option<BlockHeader> {
    let response = harness.send_request(storage, move |responder| {
        StorageRequest::GetBlockHeaderByHeight {
            block_height,
            only_from_available_block_range,
            responder,
        }
        .into()
    });
    assert!(harness.is_idle());
    response
}

/// Loads a set of `Transaction`s from a storage component.
///
/// Applies `into_naive` to all loaded `Transaction`s.
fn get_naive_transactions(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    transaction_hashes: Multiple<TransactionHash>,
) -> Vec<Option<Transaction>> {
    let response = harness.send_request(storage, move |responder| {
        StorageRequest::GetTransactions {
            transaction_hashes: transaction_hashes.to_vec(),
            responder,
        }
        .into()
    });
    assert!(harness.is_idle());
    response
        .into_iter()
        .map(|opt_twfa| {
            if let Some((transaction, maybe_approvals)) = opt_twfa {
                let txn = match maybe_approvals {
                    None => transaction,
                    Some(approvals) => transaction.with_approvals(approvals),
                };
                Some(txn)
            } else {
                None
            }
        })
        .collect()
}

/// Loads a deploy with associated execution info from the storage component.
///
/// Any potential finalized approvals are discarded.
fn get_naive_transaction_and_execution_info(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    transaction_hash: TransactionHash,
) -> Option<(Transaction, Option<ExecutionInfo>)> {
    let response = harness.send_request(storage, move |responder| {
        StorageRequest::GetTransactionAndExecutionInfo {
            transaction_hash,
            with_finalized_approvals: false,
            responder,
        }
        .into()
    });
    assert!(harness.is_idle());
    response
}

/// Requests the highest complete block from a storage component.
fn get_highest_complete_block(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
) -> Option<Block> {
    let response = harness.send_request(storage, |responder| {
        StorageRequest::GetHighestCompleteBlock { responder }.into()
    });
    assert!(harness.is_idle());
    response
}

/// Requests the highest complete block header from a storage component.
fn get_highest_complete_block_header(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
) -> Option<BlockHeader> {
    let response = harness.send_request(storage, |responder| {
        StorageRequest::GetHighestCompleteBlockHeader { responder }.into()
    });
    assert!(harness.is_idle());
    response
}

/// Get the era ids of multiple transactions.
fn get_transactions_era_ids(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    transaction_hashes: HashSet<TransactionHash>,
) -> HashSet<EraId> {
    let response = harness.send_request(storage, |responder| {
        StorageRequest::GetTransactionsEraIds {
            transaction_hashes,
            responder,
        }
        .into()
    });
    assert!(harness.is_idle());
    response
}

/// Stores a block in a storage component.
fn put_complete_block(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    block: Block,
) -> bool {
    let block_height = block.height();
    let response = harness.send_request(storage, move |responder| {
        StorageRequest::PutBlock {
            block: Arc::new(block),
            responder,
        }
        .into()
    });
    assert!(harness.is_idle());
    harness.send_request(storage, move |responder| {
        MarkBlockCompletedRequest {
            block_height,
            responder,
        }
        .into()
    });
    assert!(harness.is_idle());
    response
}

// Mark block complete
fn mark_block_complete(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    block_height: u64,
) -> bool {
    let response = harness.send_request(storage, move |responder| {
        MarkBlockCompletedRequest {
            block_height,
            responder,
        }
        .into()
    });
    assert!(harness.is_idle());
    response
}

/// Stores a block in a storage component.
fn put_block(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    block: Arc<Block>,
) -> bool {
    let response = harness.send_request(storage, move |responder| {
        StorageRequest::PutBlock { block, responder }.into()
    });
    assert!(harness.is_idle());
    response
}

/// Stores a block's signatures in a storage component.
fn put_block_signatures(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    signatures: BlockSignatures,
) -> bool {
    let response = harness.send_request(storage, move |responder| {
        StorageRequest::PutBlockSignatures {
            signatures,
            responder,
        }
        .into()
    });
    assert!(harness.is_idle());
    response
}

/// Stores a finality signature in a storage component.
fn put_finality_signature(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    signature: Box<FinalitySignature>,
) -> bool {
    let response = harness.send_request(storage, move |responder| {
        StorageRequest::PutFinalitySignature {
            signature,
            responder,
        }
        .into()
    });
    assert!(harness.is_idle());
    response
}

/// Stores a `Transaction` in a storage component.
fn put_transaction(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    transaction: &Transaction,
) -> bool {
    let transaction = Arc::new(transaction.clone());
    let response = harness.send_request(storage, move |responder| {
        StorageRequest::PutTransaction {
            transaction,
            record_receipt: true,
            responder,
        }
        .into()
    });
    assert!(harness.is_idle());
    response
}

/// Stores execution results in a storage component.
fn put_execution_results(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    block_hash: BlockHash,
    block_height: u64,
    era_id: EraId,
    execution_results: HashMap<TransactionHash, ExecutionResult>,
) {
    harness.send_request(storage, move |responder| {
        StorageRequest::PutExecutionResults {
            block_hash: Box::new(block_hash),
            block_height,
            era_id,
            execution_results,
            responder,
        }
        .into()
    });
    assert!(harness.is_idle());
}

/// Gets available block range from storage.
fn get_available_block_range(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
) -> AvailableBlockRange {
    let response = harness.send_request(storage, move |responder| {
        StorageRequest::GetAvailableBlockRange { responder }.into()
    });
    assert!(harness.is_idle());
    response
}

fn get_approvals_hashes(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    block_hash: BlockHash,
) -> Option<ApprovalsHashes> {
    let response = harness.send_request(storage, move |responder| {
        StorageRequest::GetApprovalsHashes {
            block_hash,
            responder,
        }
        .into()
    });
    assert!(harness.is_idle());
    response
}

fn get_block_header(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    block_hash: BlockHash,
    only_from_available_block_range: bool,
) -> Option<BlockHeader> {
    let response = harness.send_request(storage, move |responder| {
        StorageRequest::GetBlockHeader {
            block_hash,
            only_from_available_block_range,
            responder,
        }
        .into()
    });
    assert!(harness.is_idle());
    response
}

fn get_block_transfers(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    block_hash: BlockHash,
) -> Option<Vec<Transfer>> {
    let response = harness.send_request(storage, move |responder| {
        StorageRequest::GetBlockTransfers {
            block_hash,
            responder,
        }
        .into()
    });
    assert!(harness.is_idle());
    response
}

fn get_block_and_metadata_by_height(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    block_height: u64,
    only_from_available_block_range: bool,
) -> Option<BlockWithMetadata> {
    let response = harness.send_request(storage, move |responder| {
        StorageRequest::GetBlockAndMetadataByHeight {
            block_height,
            only_from_available_block_range,
            responder,
        }
        .into()
    });
    assert!(harness.is_idle());
    response
}

fn get_execution_results(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    block_hash: BlockHash,
) -> Option<Vec<ExecutionResultWithTransactionHeader>> {
    let response = harness.send_request(storage, move |responder| {
        StorageRequest::GetExecutionResults {
            block_hash,
            responder,
        }
        .into()
    });
    assert!(harness.is_idle());
    response
}

fn get_block_signature(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    block_hash: BlockHash,
    public_key: Box<PublicKey>,
) -> Option<FinalitySignature> {
    let response = harness.send_request(storage, move |responder| {
        StorageRequest::GetBlockSignature {
            block_hash,
            public_key,
            responder,
        }
        .into()
    });
    assert!(harness.is_idle());
    response
}

#[test]
fn get_block_of_non_existing_block_returns_none() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);

    let block_hash = BlockHash::random(&mut harness.rng);
    let response = get_block(&mut harness, &mut storage, block_hash);

    assert!(response.is_none());
    assert!(harness.is_idle());
}

#[test]
fn read_block_by_height_with_available_block_range() {
    let mut harness = ComponentHarness::default();

    // Create a random block, load and store it.
    let block_33 = TestBlockBuilder::new()
        .era(1)
        .height(33)
        .protocol_version(ProtocolVersion::from_parts(1, 5, 0))
        .switch_block(true)
        .build_versioned(&mut harness.rng);

    let mut storage = storage_fixture(&harness);
    assert!(get_block_header_by_height(&mut harness, &mut storage, 0, false).is_none());
    assert!(get_block_header_by_height(&mut harness, &mut storage, 0, true).is_none());

    let was_new = put_complete_block(&mut harness, &mut storage, block_33.clone());
    assert!(was_new);

    assert_eq!(
        get_block_header_by_height(&mut harness, &mut storage, 33, false).as_ref(),
        Some(&block_33.clone_header())
    );
    assert_eq!(
        get_block_header_by_height(&mut harness, &mut storage, 33, true).as_ref(),
        Some(&block_33.clone_header())
    );

    // Create a random block as a different height, load and store it.
    let block_14 = TestBlockBuilder::new()
        .era(1)
        .height(14)
        .protocol_version(ProtocolVersion::from_parts(1, 5, 0))
        .switch_block(false)
        .build_versioned(&mut harness.rng);

    let was_new = put_complete_block(&mut harness, &mut storage, block_14.clone());
    assert!(was_new);

    assert_eq!(
        get_block_header_by_height(&mut harness, &mut storage, 14, false).as_ref(),
        Some(&block_14.clone_header())
    );
    assert!(get_block_header_by_height(&mut harness, &mut storage, 14, true).is_none());
}

#[test]
fn can_retrieve_block_by_height() {
    let mut harness = ComponentHarness::default();

    // Create some random blocks, load and store them.
    let block_33 = TestBlockBuilder::new()
        .era(1)
        .height(33)
        .protocol_version(ProtocolVersion::from_parts(1, 5, 0))
        .switch_block(true)
        .build_versioned(&mut harness.rng);
    let block_14 = TestBlockBuilder::new()
        .era(1)
        .height(14)
        .protocol_version(ProtocolVersion::from_parts(1, 5, 0))
        .switch_block(false)
        .build_versioned(&mut harness.rng);
    let block_99 = TestBlockBuilder::new()
        .era(2)
        .height(99)
        .protocol_version(ProtocolVersion::from_parts(1, 5, 0))
        .switch_block(true)
        .build_versioned(&mut harness.rng);

    let mut storage = storage_fixture(&harness);

    // Both block at ID and highest block should return `None` initially.
    assert!(get_block_and_metadata_by_height(&mut harness, &mut storage, 0, false).is_none());
    assert!(get_block_header_by_height(&mut harness, &mut storage, 0, false).is_none());
    assert!(get_highest_complete_block(&mut harness, &mut storage).is_none());
    assert!(get_highest_complete_block_header(&mut harness, &mut storage).is_none());
    assert!(get_block_and_metadata_by_height(&mut harness, &mut storage, 14, false).is_none());
    assert!(get_block_header_by_height(&mut harness, &mut storage, 14, false).is_none());
    assert!(get_block_and_metadata_by_height(&mut harness, &mut storage, 33, false).is_none());
    assert!(get_block_header_by_height(&mut harness, &mut storage, 33, false).is_none());
    assert!(get_block_and_metadata_by_height(&mut harness, &mut storage, 99, false).is_none());
    assert!(get_block_header_by_height(&mut harness, &mut storage, 99, false).is_none());

    // Inserting 33 changes this.
    let was_new = put_complete_block(&mut harness, &mut storage, block_33.clone());
    assert!(was_new);

    assert_eq!(
        get_highest_complete_block(&mut harness, &mut storage).as_ref(),
        Some(&block_33)
    );
    assert_eq!(
        get_highest_complete_block_header(&mut harness, &mut storage).as_ref(),
        Some(&block_33.clone_header())
    );
    assert!(get_block_and_metadata_by_height(&mut harness, &mut storage, 0, false).is_none());
    assert!(get_block_header_by_height(&mut harness, &mut storage, 0, false).is_none());
    assert!(get_block_and_metadata_by_height(&mut harness, &mut storage, 14, false).is_none());
    assert!(get_block_header_by_height(&mut harness, &mut storage, 14, false).is_none());
    assert_eq!(
        get_block_and_metadata_by_height(&mut harness, &mut storage, 33, false)
            .map(|blk| blk.block)
            .as_ref(),
        Some(&block_33)
    );
    assert_eq!(
        get_block_header_by_height(&mut harness, &mut storage, 33, true).as_ref(),
        Some(&block_33.clone_header())
    );
    assert!(get_block_and_metadata_by_height(&mut harness, &mut storage, 99, false).is_none());
    assert!(get_block_header_by_height(&mut harness, &mut storage, 99, false).is_none());

    // Inserting block with height 14, no change in highest.
    let was_new = put_complete_block(&mut harness, &mut storage, block_14.clone());
    assert!(was_new);

    assert_eq!(
        get_highest_complete_block(&mut harness, &mut storage).as_ref(),
        Some(&block_33)
    );
    assert_eq!(
        get_highest_complete_block_header(&mut harness, &mut storage).as_ref(),
        Some(&block_33.clone_header())
    );
    assert!(get_block_and_metadata_by_height(&mut harness, &mut storage, 0, false).is_none());
    assert!(get_block_header_by_height(&mut harness, &mut storage, 0, false).is_none());
    assert_eq!(
        get_block_and_metadata_by_height(&mut harness, &mut storage, 14, false)
            .map(|blk| blk.block)
            .as_ref(),
        Some(&block_14)
    );
    assert_eq!(
        get_block_header_by_height(&mut harness, &mut storage, 14, true).as_ref(),
        None
    );
    assert_eq!(
        get_block_header_by_height(&mut harness, &mut storage, 14, false).as_ref(),
        Some(&block_14.clone_header())
    );
    assert_eq!(
        get_block_and_metadata_by_height(&mut harness, &mut storage, 33, false)
            .map(|blk| blk.block)
            .as_ref(),
        Some(&block_33)
    );
    assert_eq!(
        get_block_header_by_height(&mut harness, &mut storage, 33, false).as_ref(),
        Some(&block_33.clone_header())
    );
    assert!(get_block_and_metadata_by_height(&mut harness, &mut storage, 9, false).is_none());
    assert!(get_block_header_by_height(&mut harness, &mut storage, 99, false).is_none());

    // Inserting block with height 99, changes highest.
    let was_new = put_complete_block(&mut harness, &mut storage, block_99.clone());
    // Mark block 99 as complete.
    storage.completed_blocks.insert(99);
    assert!(was_new);

    assert_eq!(
        get_highest_complete_block(&mut harness, &mut storage).as_ref(),
        Some(&block_99)
    );
    assert_eq!(
        get_highest_complete_block_header(&mut harness, &mut storage).as_ref(),
        Some(&block_99.clone_header())
    );
    assert!(get_block_and_metadata_by_height(&mut harness, &mut storage, 0, false).is_none());
    assert!(get_block_header_by_height(&mut harness, &mut storage, 0, false).is_none());
    assert_eq!(
        get_block_and_metadata_by_height(&mut harness, &mut storage, 14, false)
            .map(|blk| blk.block)
            .as_ref(),
        Some(&block_14)
    );
    assert_eq!(
        get_block_header_by_height(&mut harness, &mut storage, 14, false).as_ref(),
        Some(&block_14.clone_header())
    );
    assert_eq!(
        get_block_and_metadata_by_height(&mut harness, &mut storage, 33, false)
            .map(|blk| blk.block)
            .as_ref(),
        Some(&block_33)
    );
    assert_eq!(
        get_block_header_by_height(&mut harness, &mut storage, 33, false).as_ref(),
        Some(&block_33.clone_header())
    );
    assert_eq!(
        get_block_and_metadata_by_height(&mut harness, &mut storage, 99, false)
            .map(|blk| blk.block)
            .as_ref(),
        Some(&block_99)
    );
    assert_eq!(
        get_block_header_by_height(&mut harness, &mut storage, 99, false).as_ref(),
        Some(&block_99.clone_header())
    );
}

#[test]
#[should_panic(expected = "duplicate entries")]
fn different_block_at_height_is_fatal() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);

    // Create two different blocks at the same height.
    let block_44_a = TestBlockBuilder::new()
        .era(1)
        .height(44)
        .switch_block(false)
        .build_versioned(&mut harness.rng);
    let block_44_b = TestBlockBuilder::new()
        .era(1)
        .height(44)
        .switch_block(false)
        .build_versioned(&mut harness.rng);

    let was_new = put_complete_block(&mut harness, &mut storage, block_44_a.clone());
    assert!(was_new);

    let was_new = put_complete_block(&mut harness, &mut storage, block_44_a);
    assert!(was_new);

    // Putting a different block with the same height should now crash.
    put_complete_block(&mut harness, &mut storage, block_44_b);
}

#[test]
fn get_vec_of_non_existing_transaction_returns_nones() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);

    let transaction_id = Transaction::random(&mut harness.rng).hash();
    let response = get_naive_transactions(&mut harness, &mut storage, smallvec![transaction_id]);
    assert_eq!(response, vec![None]);

    // Also verify that we can retrieve using an empty set of transaction hashes.
    let response = get_naive_transactions(&mut harness, &mut storage, smallvec![]);
    assert!(response.is_empty());
}

#[test]
fn executable_block_requires_every_transaction_in_block_order() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);
    let transactions = [
        Deploy::random_valid_native_transfer(&mut harness.rng).into(),
        Deploy::random_valid_native_transfer(&mut harness.rng).into(),
    ];
    let block = TestBlockBuilder::new()
        .transactions(&transactions)
        .build_versioned(&mut harness.rng);
    let hash = *block.hash();
    storage.block_store.put_block(&block).unwrap();

    storage
        .block_store
        .put_transaction(&transactions[1])
        .unwrap();
    assert!(storage.make_executable_block(&hash).unwrap().is_none());

    storage
        .block_store
        .put_transaction(&transactions[0])
        .unwrap();
    let approvals_hashes = transactions
        .iter()
        .map(|transaction| transaction.compute_approvals_hash().unwrap())
        .collect();
    let proof = TrieMerkleProof::new(
        Key::ChecksumRegistry,
        StoredValue::CLValue(CLValue::from_t(()).unwrap()),
        Default::default(),
    );
    storage
        .block_store
        .put_approvals_hashes(&ApprovalsHashes::new(hash, approvals_hashes, proof))
        .unwrap();

    let executable = storage.make_executable_block(&hash).unwrap().unwrap();
    assert_eq!(executable.transactions, transactions);
}

#[test]
fn can_retrieve_store_and_load_transactions() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);

    // Create a random deploy, store and load it.
    let transaction = Transaction::random(&mut harness.rng);

    let was_new = put_transaction(&mut harness, &mut storage, &transaction);
    let block_hash_height_and_era = BlockHashHeightAndEra::new(
        BlockHash::random(&mut harness.rng),
        harness.rng.gen(),
        EraId::random(&mut harness.rng),
    );

    assert!(was_new, "putting transaction should have returned `true`");

    // Storing the same deploy again should work, but yield a result of `false`.
    let was_new_second_time = put_transaction(&mut harness, &mut storage, &transaction);
    assert!(
        !was_new_second_time,
        "storing transaction the second time should have returned `false`"
    );

    // Retrieve the stored transaction.
    let response =
        get_naive_transactions(&mut harness, &mut storage, smallvec![transaction.hash()]);
    assert_eq!(response, vec![Some(transaction.clone())]);

    let mut execution_results: HashMap<TransactionHash, ExecutionResult> = HashMap::new();
    execution_results.insert(
        transaction.hash(),
        ExecutionResult::from(ExecutionResultV2::random(&mut harness.rng)),
    );
    put_execution_results(
        &mut harness,
        &mut storage,
        block_hash_height_and_era.block_hash,
        block_hash_height_and_era.block_height,
        block_hash_height_and_era.era_id,
        execution_results,
    );

    // Finally try to get the execution info as well. Since we did not store any, we expect to get
    // the block hash and height from the indices.
    let (transaction_response, exec_info_response) =
        get_naive_transaction_and_execution_info(&mut harness, &mut storage, transaction.hash())
            .expect("no transaction with execution info returned");

    assert_eq!(transaction_response, transaction);
    match exec_info_response {
        Some(ExecutionInfo {
            block_hash,
            block_height,
            execution_result: Some(_),
        }) => {
            assert_eq!(block_hash_height_and_era.block_hash, block_hash);
            assert_eq!(block_hash_height_and_era.block_height, block_height);
        }
        Some(ExecutionInfo {
            execution_result: None,
            ..
        }) => {
            panic!("We didn't receive any execution info but even though we previously stored it.")
        }
        None => panic!(
            "We stored block info in the deploy hash index but we received nothing in the response."
        ),
    }

    // Create a random transaction, store and load it.
    let transaction = Transaction::random(&mut harness.rng);

    assert!(put_transaction(&mut harness, &mut storage, &transaction));
    // Don't insert to the transaction hash index. Since we have no execution results
    // either, we should receive a `None` execution info response.
    let (transaction_response, exec_info_response) =
        get_naive_transaction_and_execution_info(&mut harness, &mut storage, transaction.hash())
            .expect("no transaction with execution info returned");

    assert_eq!(transaction_response, transaction);
    assert!(
        exec_info_response.is_none(),
        "We didn't store any block info in the index but we received it in the response."
    );
}

#[test]
fn should_retrieve_transactions_era_ids() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);

    // Populate the `transaction_hash_index` with 5 transactions from a block in era 1.
    let era_1_transactions: Vec<Transaction> =
        iter::repeat_with(|| Transaction::random(&mut harness.rng))
            .take(5)
            .collect();
    let block_hash_height_and_era = BlockHashHeightAndEra::new(
        BlockHash::random(&mut harness.rng),
        harness.rng.gen(),
        EraId::new(1),
    );
    let mut execution_results: HashMap<TransactionHash, ExecutionResult> = HashMap::new();
    for transaction in era_1_transactions.clone() {
        let _ = put_transaction(&mut harness, &mut storage, &transaction);
        execution_results.insert(
            transaction.hash(),
            ExecutionResult::from(ExecutionResultV2::random(&mut harness.rng)),
        );
    }
    put_execution_results(
        &mut harness,
        &mut storage,
        block_hash_height_and_era.block_hash,
        block_hash_height_and_era.block_height,
        block_hash_height_and_era.era_id,
        execution_results,
    );

    // Further populate the `transaction_hash_index` with 5 deploys from a block in era 2.
    let era_2_transactions: Vec<Transaction> =
        iter::repeat_with(|| Transaction::random(&mut harness.rng))
            .take(5)
            .collect();
    let block_hash_height_and_era = BlockHashHeightAndEra::new(
        BlockHash::random(&mut harness.rng),
        harness.rng.gen(),
        EraId::new(2),
    );
    let mut execution_results: HashMap<TransactionHash, ExecutionResult> = HashMap::new();
    for transaction in era_2_transactions.clone() {
        let _ = put_transaction(&mut harness, &mut storage, &transaction);
        execution_results.insert(
            transaction.hash(),
            ExecutionResult::from(ExecutionResultV2::random(&mut harness.rng)),
        );
    }
    put_execution_results(
        &mut harness,
        &mut storage,
        block_hash_height_and_era.block_hash,
        block_hash_height_and_era.block_height,
        block_hash_height_and_era.era_id,
        execution_results,
    );

    // Check we get an empty set for deploys not yet executed.
    let random_transaction_hashes: HashSet<TransactionHash> = iter::repeat_with(|| {
        if harness.rng.gen() {
            TransactionHash::Deploy(DeployHash::random(&mut harness.rng))
        } else {
            TransactionHash::V1(TransactionV1Hash::random(&mut harness.rng))
        }
    })
    .take(5)
    .collect();
    assert!(get_transactions_era_ids(
        &mut harness,
        &mut storage,
        random_transaction_hashes.clone(),
    )
    .is_empty());

    // Check we get back only era 1 for all of the era 1 deploys and similarly for era 2 ones.
    let era_1_transaction_hashes: HashSet<_> = era_1_transactions
        .iter()
        .map(|transaction| transaction.hash())
        .collect();
    let era1: HashSet<EraId> = iter::once(EraId::new(1)).collect();
    assert_eq!(
        get_transactions_era_ids(&mut harness, &mut storage, era_1_transaction_hashes.clone()),
        era1
    );
    let era_2_transaction_hashes: HashSet<_> = era_2_transactions
        .iter()
        .map(|transaction| transaction.hash())
        .collect();
    let era2: HashSet<EraId> = iter::once(EraId::new(2)).collect();
    assert_eq!(
        get_transactions_era_ids(&mut harness, &mut storage, era_2_transaction_hashes.clone()),
        era2
    );

    // Check we get back both eras if we use some from each collection.
    let both_eras = HashSet::from_iter([EraId::new(1), EraId::new(2)]);
    assert_eq!(
        get_transactions_era_ids(
            &mut harness,
            &mut storage,
            era_1_transaction_hashes
                .iter()
                .take(3)
                .chain(era_2_transaction_hashes.iter().take(3))
                .copied()
                .collect(),
        ),
        both_eras
    );

    // Check we get back only era 1 for era 1 deploys interspersed with unexecuted deploys, and
    // similarly for era 2 ones.
    assert_eq!(
        get_transactions_era_ids(
            &mut harness,
            &mut storage,
            era_1_transaction_hashes
                .iter()
                .take(1)
                .chain(random_transaction_hashes.iter().take(3))
                .copied()
                .collect(),
        ),
        era1
    );
    assert_eq!(
        get_transactions_era_ids(
            &mut harness,
            &mut storage,
            era_2_transaction_hashes
                .iter()
                .take(1)
                .chain(random_transaction_hashes.iter().take(3))
                .copied()
                .collect(),
        ),
        era2
    );

    // Check we get back both eras if we use some from each collection and also some unexecuted.
    assert_eq!(
        get_transactions_era_ids(
            &mut harness,
            &mut storage,
            era_1_transaction_hashes
                .iter()
                .take(3)
                .chain(era_2_transaction_hashes.iter().take(3))
                .chain(random_transaction_hashes.iter().take(3))
                .copied()
                .collect(),
        ),
        both_eras
    );
}

#[test]
fn storing_and_loading_a_lot_of_transactions_does_not_exhaust_handles() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);

    let total = 1000;
    let batch_size = 25;

    let mut transaction_hashes = Vec::new();

    for _ in 0..total {
        let transaction = Transaction::random(&mut harness.rng);
        transaction_hashes.push(transaction.hash());
        put_transaction(&mut harness, &mut storage, &transaction);
    }

    // Shuffle transaction hashes around to get a random order.
    transaction_hashes.as_mut_slice().shuffle(&mut harness.rng);

    // Retrieve all from storage, ensuring they are found.
    for chunk in transaction_hashes.chunks(batch_size) {
        let result =
            get_naive_transactions(&mut harness, &mut storage, chunk.iter().cloned().collect());
        assert!(result.iter().all(Option::is_some));
    }
}

#[test]
fn store_random_execution_results() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);

    // We store results for two different blocks. Each block will have five deploys executed in it.
    let block_hash_a = BlockHash::random(&mut harness.rng);
    let block_hash_b = BlockHash::random(&mut harness.rng);

    // We collect the expected result per deploy in parallel to adding them.
    let mut expected_outcome = HashMap::new();

    fn setup_block(
        harness: &mut ComponentHarness<UnitTestEvent>,
        storage: &mut Storage,
        expected_outcome: &mut HashMap<TransactionHash, ExecutionInfo>,
        block_hash: &BlockHash,
        block_height: u64,
        era_id: EraId,
    ) {
        let transaction_count = 5;

        // Results for a single block.
        let mut block_results = HashMap::new();

        // Add deploys to block.
        for _ in 0..transaction_count {
            let transaction = Transaction::random(&mut harness.rng);

            // Store deploy.
            put_transaction(harness, storage, &transaction.clone());

            let execution_result =
                ExecutionResult::from(ExecutionResultV2::random(&mut harness.rng));
            let execution_info = ExecutionInfo {
                block_hash: *block_hash,
                block_height,
                execution_result: Some(execution_result.clone()),
            };

            // Insert deploy results for the unique block-deploy combination.
            expected_outcome.insert(transaction.hash(), execution_info);

            // Add to our expected outcome.
            block_results.insert(transaction.hash(), execution_result);
        }

        // Now we can submit the block's execution results.
        put_execution_results(
            harness,
            storage,
            *block_hash,
            block_height,
            era_id,
            block_results,
        );
    }

    setup_block(
        &mut harness,
        &mut storage,
        &mut expected_outcome,
        &block_hash_a,
        1,
        EraId::new(1),
    );

    setup_block(
        &mut harness,
        &mut storage,
        &mut expected_outcome,
        &block_hash_b,
        2,
        EraId::new(1),
    );

    // At this point, we are all set up and ready to receive results. Iterate over every deploy and
    // see if its execution-data-per-block matches our expectations.
    for (txn_hash, expected_exec_info) in expected_outcome.into_iter() {
        let (transaction, maybe_exec_info) =
            get_naive_transaction_and_execution_info(&mut harness, &mut storage, txn_hash)
                .expect("missing transaction");

        assert_eq!(txn_hash, transaction.hash());
        assert_eq!(maybe_exec_info, Some(expected_exec_info));
    }
}

#[test]
fn store_execution_results_twice_for_same_block_deploy_pair() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);

    let block_hash = BlockHash::random(&mut harness.rng);
    let block_height = harness.rng.gen();
    let era_id = EraId::random(&mut harness.rng);
    let transaction = Transaction::random(&mut harness.rng);
    let transaction_hash = transaction.hash();

    put_transaction(&mut harness, &mut storage, &transaction);

    let mut exec_result_1 = HashMap::new();
    exec_result_1.insert(
        transaction_hash,
        ExecutionResult::from(ExecutionResultV2::random(&mut harness.rng)),
    );

    let mut exec_result_2 = HashMap::new();
    let new_exec_result = ExecutionResult::from(ExecutionResultV2::random(&mut harness.rng));
    exec_result_2.insert(transaction_hash, new_exec_result.clone());

    put_execution_results(
        &mut harness,
        &mut storage,
        block_hash,
        block_height,
        era_id,
        exec_result_1,
    );

    // Storing a second execution result for the same deploy on the same block should overwrite the
    // first.
    put_execution_results(
        &mut harness,
        &mut storage,
        block_hash,
        block_height,
        era_id,
        exec_result_2,
    );

    let (returned_transaction, returned_exec_info) =
        get_naive_transaction_and_execution_info(&mut harness, &mut storage, transaction_hash)
            .expect("missing deploy");
    let expected_exec_info = Some(ExecutionInfo {
        block_hash,
        block_height,
        execution_result: Some(new_exec_result),
    });

    assert_eq!(returned_transaction, transaction);
    assert_eq!(returned_exec_info, expected_exec_info);
}

fn prepare_exec_result_with_transfer(
    rng: &mut TestRng,
    txn_hash: &TransactionHash,
) -> (ExecutionResult, Transfer) {
    let initiator_addr = InitiatorAddr::random(rng);
    let transfer = Transfer::V2(TransferV2::new(
        *txn_hash,
        initiator_addr.clone(),
        Some(rng.gen()),
        rng.gen(),
        rng.gen(),
        rng.gen(),
        Gas::from(rng.gen::<u64>()),
        Some(rng.gen()),
    ));
    let limit = Gas::new(rng.gen::<u64>());
    let current_price = 1;
    let refund = U512::zero();
    let exec_result = ExecutionResult::V2(Box::new(ExecutionResultV2 {
        initiator: initiator_addr,
        error_message: None,
        current_price,
        limit,
        cost: limit.value(),
        consumed: limit,
        refund,
        transfers: vec![transfer.clone()],
        effects: Effects::new(),
        size_estimate: rng.gen(),
    }));
    (exec_result, transfer)
}

#[test]
fn store_identical_execution_results() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);

    let deploy = Deploy::random_valid_native_transfer(&mut harness.rng);
    let deploy_hash = *deploy.hash();
    let transaction: Transaction = deploy.into();
    let block = Arc::new(Block::V2(
        TestBlockBuilder::new()
            .transactions(Some(&transaction))
            .build(&mut harness.rng),
    ));
    put_transaction(&mut harness, &mut storage, &transaction);
    put_block(&mut harness, &mut storage, block.clone());
    let block_hash = *block.hash();

    let (exec_result, transfer) =
        prepare_exec_result_with_transfer(&mut harness.rng, &TransactionHash::Deploy(deploy_hash));
    let mut exec_results = HashMap::new();
    exec_results.insert(TransactionHash::from(deploy_hash), exec_result.clone());

    put_execution_results(
        &mut harness,
        &mut storage,
        block_hash,
        block.height(),
        block.era_id(),
        exec_results.clone(),
    );
    {
        let retrieved_results = get_execution_results(&mut harness, &mut storage, block_hash)
            .expect("should return Some");
        assert_eq!(retrieved_results.len(), 1);
        assert_eq!(retrieved_results[0].0, TransactionHash::from(deploy_hash));
        assert_eq!(retrieved_results[0].2, exec_result);
    }
    let retrieved_transfers =
        get_block_transfers(&mut harness, &mut storage, block_hash).expect("should return Some");
    assert_eq!(retrieved_transfers.len(), 1);
    assert_eq!(retrieved_transfers[0], transfer);

    // We should be fine storing the exact same result twice.
    put_execution_results(
        &mut harness,
        &mut storage,
        block_hash,
        block.height(),
        block.era_id(),
        exec_results,
    );
    {
        let retrieved_results = get_execution_results(&mut harness, &mut storage, block_hash)
            .expect("should return Some");
        assert_eq!(retrieved_results.len(), 1);
        assert_eq!(retrieved_results[0].0, TransactionHash::from(deploy_hash));
        assert_eq!(retrieved_results[0].2, exec_result);
    }
    let retrieved_transfers =
        get_block_transfers(&mut harness, &mut storage, block_hash).expect("should return Some");
    assert_eq!(retrieved_transfers.len(), 1);
    assert_eq!(retrieved_transfers[0], transfer);
}

/// This is a regression test for the issue where `Transfer`s under a block with no deploys could be
/// returned as `None` rather than the expected `Some(vec![])`.  The fix should ensure that if no
/// Transfers are found, storage will respond with an empty collection and store the correct value
/// for future requests.
///
/// See https://github.com/casper-network/casper-node/issues/4255 for further info.
#[test]
fn should_provide_transfers_if_not_stored() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);

    let block_v2 = TestBlockBuilder::new()
        .transactions(None)
        .build(&mut harness.rng);
    assert_eq!(block_v2.all_transactions().count(), 0);
    let block = Arc::new(Block::V2(block_v2));
    let block_hash = *block.hash();
    put_block(&mut harness, &mut storage, block);

    // Check an empty collection is returned.
    let retrieved_transfers =
        get_block_transfers(&mut harness, &mut storage, block_hash).expect("should return Some");
    assert!(retrieved_transfers.is_empty());

    // Check the empty collection has been stored.
    let maybe_transfers = storage.block_store.read_transfers(block_hash).unwrap();
    assert_eq!(Some(vec![]), maybe_transfers);
}

/// This is a regression test for the issue where a valid collection of `Transfer`s under a given
/// block could be erroneously replaced with an empty collection.  The fix should ensure that if an
/// empty collection of Transfers is found, storage will replace it with the correct collection and
/// store the correct value for future requests.
///
/// See https://github.com/casper-network/casper-node/issues/4268 for further info.
#[test]
fn should_provide_transfers_after_emptied() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);

    let deploy = Deploy::random_valid_native_transfer(&mut harness.rng);
    let deploy_hash = *deploy.hash();
    let block = Block::V2(
        TestBlockBuilder::new()
            .transactions(Some(&Transaction::Deploy(deploy)))
            .build(&mut harness.rng),
    );
    let block_hash = *block.hash();
    put_block(&mut harness, &mut storage, Arc::new(block.clone()));

    let (exec_result, transfer) =
        prepare_exec_result_with_transfer(&mut harness.rng, &TransactionHash::Deploy(deploy_hash));
    let mut exec_results = HashMap::new();
    exec_results.insert(TransactionHash::from(deploy_hash), exec_result);

    put_execution_results(
        &mut harness,
        &mut storage,
        block_hash,
        block.height(),
        block.era_id(),
        exec_results.clone(),
    );

    // Replace the valid collection with an empty one.
    let empty_transfers = BlockTransfers {
        block_hash,
        transfers: Vec::<Transfer>::new(),
    };
    assert_eq!(
        storage.block_store.put_transfers(&empty_transfers).unwrap(),
        block_hash
    );

    // Check the correct value is returned.
    let retrieved_transfers =
        get_block_transfers(&mut harness, &mut storage, block_hash).expect("should return Some");
    assert_eq!(retrieved_transfers.len(), 1);
    assert_eq!(retrieved_transfers[0], transfer);

    // Check the correct value has been stored.
    let maybe_transfers = storage.block_store.read_transfers(block_hash).unwrap();
    assert_eq!(Some(vec![transfer]), maybe_transfers);
}

/* TODO: we can't write the legacy db anymore so this test needs to be refactored.
#[test]
fn test_legacy_interface() {
    let mut harness = ComponentHarness::default();
    let storage = storage_fixture(&harness);

    let deploy = Deploy::random(&mut harness.rng);
    let was_new = storage.write_legacy_deploy(&deploy);
    assert!(was_new);

    // Ensure we get the deploy we expect.
    let result = storage
        .get_legacy_deploy(*deploy.hash())
        .expect("should get deploy");
    assert_eq!(result, Some(LegacyDeploy::from(deploy)));

    // A non-existent deploy should simply return `None`.
    assert!(storage
        .get_legacy_deploy(DeployHash::random(&mut harness.rng))
        .expect("should get deploy")
        .is_none())
}
*/

#[test]
fn persist_blocks_txns_and_execution_info_across_instantiations() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);

    // Create some sample data.
    let transaction = Transaction::random(&mut harness.rng);
    let block: Block = TestBlockBuilder::new()
        .transactions(Some(&transaction))
        .build_versioned(&mut harness.rng);

    let block_height = block.height();
    let execution_result = ExecutionResult::from(ExecutionResultV2::random(&mut harness.rng));
    put_transaction(&mut harness, &mut storage, &transaction);
    put_complete_block(&mut harness, &mut storage, block.clone());
    let mut execution_results = HashMap::new();
    execution_results.insert(transaction.hash(), execution_result.clone());
    put_execution_results(
        &mut harness,
        &mut storage,
        *block.hash(),
        block.height(),
        block.era_id(),
        execution_results,
    );
    assert_eq!(
        get_block_and_metadata_by_height(&mut harness, &mut storage, block_height, false)
            .expect("block not indexed properly")
            .block,
        block
    );

    // After storing everything, destroy the harness and component, then rebuild using the
    // same directory as backing.
    let (on_disk, rng) = harness.into_parts();
    let mut harness = ComponentHarness::builder()
        .on_disk(on_disk)
        .rng(rng)
        .build();
    let mut storage = storage_fixture(&harness);

    let actual_block = get_block(&mut harness, &mut storage, *block.hash())
        .expect("missing block we stored earlier");
    assert_eq!(actual_block, block);
    let actual_txns =
        get_naive_transactions(&mut harness, &mut storage, smallvec![transaction.hash()]);
    assert_eq!(actual_txns, vec![Some(transaction.clone())]);

    let (_, maybe_exec_info) =
        get_naive_transaction_and_execution_info(&mut harness, &mut storage, transaction.hash())
            .expect("missing deploy we stored earlier");

    let retrieved_execution_result = maybe_exec_info
        .expect("should have execution info")
        .execution_result
        .expect("should have execution result");
    assert_eq!(retrieved_execution_result, execution_result);

    assert_eq!(
        get_block_and_metadata_by_height(&mut harness, &mut storage, block_height, false)
            .expect("block index was not restored")
            .block,
        block
    );
}

#[test]
fn should_hard_reset() {
    let blocks_count = 8_usize;
    let blocks_per_era = 3;
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);
    let chain_name_hash = ChainNameDigest::random(&mut harness.rng);

    let random_txns: Vec<_> = iter::repeat_with(|| Transaction::random(&mut harness.rng))
        .take(blocks_count)
        .collect();

    // Create and store 8 blocks, 0-2 in era 0, 3-5 in era 1, and 6,7 in era 2.
    let blocks: Vec<_> = (0..blocks_count)
        .map(|height| {
            let is_switch = height % blocks_per_era == blocks_per_era - 1;
            TestBlockBuilder::new()
                .era(height as u64 / 3)
                .height(height as u64)
                .switch_block(is_switch)
                .transactions(iter::once(
                    &random_txns.get(height).expect("should_have_deploy").clone(),
                ))
                .build_versioned(&mut harness.rng)
        })
        .collect();

    for block in &blocks {
        assert!(put_complete_block(
            &mut harness,
            &mut storage,
            block.clone(),
        ));
    }

    // Create and store signatures for these blocks.
    for block in &blocks {
        let block_signatures = random_signatures(
            &mut harness.rng,
            *block.hash(),
            block.height(),
            block.era_id(),
            chain_name_hash,
        );
        assert!(put_block_signatures(
            &mut harness,
            &mut storage,
            block_signatures,
        ));
    }

    // Add execution results to deploys; deploy 0 will be executed in block 0, deploy 1 in block 1,
    // and so on.
    let mut transactions = vec![];
    let mut execution_results = vec![];
    for (index, (block_hash, block_height, era_id)) in blocks
        .iter()
        .map(|block| (block.hash(), block.height(), block.era_id()))
        .enumerate()
    {
        let transaction = random_txns.get(index).expect("should have deploys");
        let execution_result = ExecutionResult::from(ExecutionResultV2::random(&mut harness.rng));
        put_transaction(&mut harness, &mut storage, &transaction.clone());
        let mut exec_results = HashMap::new();
        exec_results.insert(transaction.hash(), execution_result);
        put_execution_results(
            &mut harness,
            &mut storage,
            *block_hash,
            block_height,
            era_id,
            exec_results.clone(),
        );
        transactions.push(transaction);
        execution_results.push(exec_results);
    }

    // Check the highest block is #7.
    assert_eq!(
        Some(blocks[blocks_count - 1].clone()),
        get_highest_complete_block(&mut harness, &mut storage)
    );

    // The closure doing the actual checks.
    let mut check = |reset_era: usize| {
        // Initialize a new storage with a hard reset to the given era, deleting blocks from that
        // era onwards.
        let mut storage = storage_fixture_with_hard_reset(&harness, EraId::from(reset_era as u64));

        // Check highest block is the last from the previous era, or `None` if resetting to era 0.
        let highest_block = get_highest_complete_block(&mut harness, &mut storage);
        if reset_era > 0 {
            assert_eq!(
                blocks[blocks_per_era * reset_era - 1].clone(),
                highest_block.unwrap()
            );
        } else {
            assert!(highest_block.is_none());
        }

        // Check deleted blocks can't be retrieved.
        for (index, block) in blocks.iter().enumerate() {
            let result = get_block(&mut harness, &mut storage, *block.hash());
            let should_get_block = index < blocks_per_era * reset_era;
            assert_eq!(should_get_block, result.is_some());
        }

        // Check signatures of deleted blocks can't be retrieved.
        for (index, block) in blocks.iter().enumerate() {
            let result = storage.read_block_with_signatures_by_hash(*block.hash(), false);
            let should_get_sigs = index < blocks_per_era * reset_era;
            if should_get_sigs {
                assert!(!result.unwrap().block_signatures().is_empty())
            } else if let Some(signed_block) = result {
                assert!(signed_block.block_signatures().is_empty())
            }
        }

        // Check execution results in deleted blocks have been removed.
        for (index, transaction) in transactions.iter().enumerate() {
            let (_, maybe_exec_info) = get_naive_transaction_and_execution_info(
                &mut harness,
                &mut storage,
                transaction.hash(),
            )
            .unwrap();
            let should_have_exec_results = index < blocks_per_era * reset_era;
            match maybe_exec_info {
                Some(ExecutionInfo {
                    execution_result, ..
                }) => {
                    assert_eq!(should_have_exec_results, execution_result.is_some());
                }
                None => assert!(!should_have_exec_results),
            };
        }
    };

    // Test with a hard reset to era 2, deleting blocks (and associated data) 6 and 7.
    check(2);
    // Test with a hard reset to era 1, further deleting blocks (and associated data) 3, 4 and 5.
    check(1);
    // Test with a hard reset to era 0, deleting all blocks and associated data.
    check(0);
}

#[test]
fn should_create_subdir_named_after_network() {
    let harness = ComponentHarness::default();
    let cfg = new_config(&harness);

    let network_name = "test";
    let with_dir = WithDir::new(harness.tmp.path(), cfg.clone());
    let protocol_version = ProtocolVersion::from_parts(1, 0, 0);
    let (root, mut block_store) = open_block_store(&with_dir, network_name).unwrap();
    block_store
        .prune_for_hard_reset(None, protocol_version)
        .unwrap();
    let storage = Storage::new(
        &with_dir,
        root,
        block_store,
        protocol_version,
        EraId::default(),
        network_name,
        MAX_TTL.into(),
        RECENT_ERA_COUNT,
        None,
        false,
        TransactionConfig::default(),
        EvmConfig::default(),
    )
    .unwrap();

    let expected_path = cfg.path.join(network_name);

    assert!(expected_path.exists());
    assert_eq!(expected_path, storage.root_path());
}

#[test]
fn should_not_try_to_move_nonexistent_files() {
    let harness = ComponentHarness::default();
    let cfg = new_config(&harness);
    let file_names = ["temp.txt"];

    let expected = should_move_storage_files_to_network_subdir(&cfg.path, &file_names).unwrap();

    assert!(!expected);
}

#[test]
fn should_move_files_if_they_exist() {
    let harness = ComponentHarness::default();
    let cfg = new_config(&harness);
    let file_names = ["temp1.txt", "temp2.txt", "temp3.txt"];

    // Storage will create this in the constructor,
    // doing this manually since we're not calling the constructor in this test.
    fs::create_dir(cfg.path.clone()).unwrap();

    // create empty files for testing.
    File::create(cfg.path.join(file_names[0])).unwrap();
    File::create(cfg.path.join(file_names[1])).unwrap();
    File::create(cfg.path.join(file_names[2])).unwrap();

    let expected = should_move_storage_files_to_network_subdir(&cfg.path, &file_names).unwrap();

    assert!(expected);
}

#[test]
fn should_return_error_if_files_missing() {
    let harness = ComponentHarness::default();
    let cfg = new_config(&harness);
    let file_names = ["temp1.txt", "temp2.txt", "temp3.txt"];

    // Storage will create this in the constructor,
    // doing this manually since we're not calling the constructor in this test.
    fs::create_dir(cfg.path.clone()).unwrap();

    // create empty files for testing, but not all of the files.
    File::create(cfg.path.join(file_names[1])).unwrap();
    File::create(cfg.path.join(file_names[2])).unwrap();

    let actual = should_move_storage_files_to_network_subdir(&cfg.path, &file_names);

    assert!(actual.is_err());
}

#[test]
fn should_actually_move_specified_files() {
    let harness = ComponentHarness::default();
    let cfg = new_config(&harness);
    let file_names = ["temp1.txt", "temp2.txt", "temp3.txt"];
    let root = cfg.path;
    let subdir = root.join("test");
    let src_path1 = root.join(file_names[0]);
    let src_path2 = root.join(file_names[1]);
    let src_path3 = root.join(file_names[2]);
    let dest_path1 = subdir.join(file_names[0]);
    let dest_path2 = subdir.join(file_names[1]);
    let dest_path3 = subdir.join(file_names[2]);

    // Storage will create this in the constructor,
    // doing this manually since we're not calling the constructor in this test.
    fs::create_dir_all(subdir.clone()).unwrap();

    // create empty files for testing.
    File::create(src_path1.clone()).unwrap();
    File::create(src_path2.clone()).unwrap();
    File::create(src_path3.clone()).unwrap();

    assert!(src_path1.exists());
    assert!(src_path2.exists());
    assert!(src_path3.exists());

    let result = move_storage_files_to_network_subdir(&root, &subdir, &file_names);

    assert!(result.is_ok());
    assert!(!src_path1.exists());
    assert!(!src_path2.exists());
    assert!(!src_path3.exists());
    assert!(dest_path1.exists());
    assert!(dest_path2.exists());
    assert!(dest_path3.exists());
}

#[test]
fn can_put_and_get_block() {
    let mut harness = ComponentHarness::default();

    // This test is not restricted by the block availability index.
    let only_from_available_block_range = false;

    // Create a random block, store and load it.
    let block = TestBlockBuilder::new().build(&mut harness.rng);

    let mut storage = storage_fixture(&harness);

    let was_new = put_complete_block(&mut harness, &mut storage, block.clone().into());
    assert!(was_new, "putting block should have returned `true`");

    // Storing the same block again should work, but yield a result of `true`.
    let was_new_second_time = put_complete_block(&mut harness, &mut storage, block.clone().into());
    assert!(
        was_new_second_time,
        "storing block the second time should have returned `true`"
    );

    let response =
        get_block(&mut harness, &mut storage, *block.hash()).expect("should get response");
    let response: BlockV2 = response.try_into().expect("should get BlockV2");
    assert_eq!(response, block);

    // Also ensure we can retrieve just the header.
    let response = harness.send_request(&mut storage, |responder| {
        StorageRequest::GetBlockHeader {
            block_hash: *block.hash(),
            only_from_available_block_range,
            responder,
        }
        .into()
    });

    assert_eq!(response.as_ref(), Some(&block.header().clone().into()));
}

#[test]
fn should_get_trusted_ancestor_headers() {
    let (storage, _, blocks) = create_sync_leap_test_chain(&[], false, None);

    let get_results = |requested_height: usize| -> Vec<u64> {
        let hash = *blocks[requested_height].hash();
        let request = SyncLeapIdentifier::sync_to_historical(hash);
        let FetchResponse::Fetched(leap) = storage.get_sync_leap(request).unwrap() else {
            panic!("expected a sync leap for height {requested_height}");
        };
        leap.trusted_ancestor_headers
            .iter()
            .map(|header| header.height())
            .collect()
    };

    assert_eq!(get_results(7), &[6, 5, 4]);
    assert_eq!(get_results(9), &[8, 7]);
    assert_eq!(get_results(5), &[4]);
}

#[test]
fn should_get_block_headers_with_signatures() {
    let (storage, _, blocks) = create_sync_leap_test_chain(&[], false, None);

    let get_results = |requested_height: usize| -> Vec<u64> {
        let hash = *blocks[requested_height].hash();
        let request = SyncLeapIdentifier::sync_to_tip(hash);
        let FetchResponse::Fetched(leap) = storage.get_sync_leap(request).unwrap() else {
            panic!("expected a sync leap for height {requested_height}");
        };
        leap.block_headers_with_signatures
            .iter()
            .map(|header| header.block_header().height())
            .collect()
    };

    assert!(
        get_results(12).is_empty(),
        "should return empty set if asked for a most recent signed block"
    );
    assert_eq!(get_results(5), &[7, 10, 12]);
    assert_eq!(get_results(2), &[4, 7, 10, 12]);
    assert_eq!(get_results(1), &[4, 7, 10, 12]);
    assert_eq!(
        get_results(10),
        &[12],
        "should return only tip if asked for a most recent switch block"
    );
    assert_eq!(
        get_results(7),
        &[10, 12],
        "should not include switch block that was directly requested"
    );
}

#[test]
fn should_get_block_headers_with_signatures_when_no_sufficient_finality_in_most_recent_block() {
    let (storage, _, blocks) = create_sync_leap_test_chain(&[12], false, None);

    let get_results = |requested_height: usize| -> Vec<u64> {
        let hash = *blocks[requested_height].hash();
        let request = SyncLeapIdentifier::sync_to_tip(hash);
        let FetchResponse::Fetched(leap) = storage.get_sync_leap(request).unwrap() else {
            panic!("expected a sync leap for height {requested_height}");
        };
        leap.block_headers_with_signatures
            .iter()
            .map(|header| header.block_header().height())
            .collect()
    };

    assert!(
        get_results(11).is_empty(),
        "should return empty set if asked for a most recent signed block",
    );
    assert_eq!(get_results(5), &[7, 10, 11]);
    assert_eq!(get_results(2), &[4, 7, 10, 11]);
    assert_eq!(get_results(1), &[4, 7, 10, 11]);
    assert_eq!(
        get_results(10),
        &[11],
        "should return only tip if asked for a most recent switch block"
    );
    assert_eq!(
        get_results(7),
        &[10, 11],
        "should not include switch block that was directly requested"
    );
}

#[test]
fn should_get_sync_leap() {
    let (storage, chainspec, blocks) = create_sync_leap_test_chain(&[], false, None);

    let requested_block_hash = *blocks.get(6).unwrap().hash();
    let sync_leap_identifier = SyncLeapIdentifier::sync_to_tip(requested_block_hash);
    let sync_leap_result = storage.get_sync_leap(sync_leap_identifier).unwrap();

    let sync_leap = match sync_leap_result {
        FetchResponse::Fetched(sync_leap) => sync_leap,
        _ => panic!("should have leap sync"),
    };

    assert_eq!(sync_leap.trusted_block_header.height(), 6);
    assert_eq!(
        block_headers_into_heights(&sync_leap.trusted_ancestor_headers),
        vec![5, 4],
    );
    assert_eq!(
        block_headers_with_signatures_into_heights(&sync_leap.block_headers_with_signatures),
        vec![7, 10, 12]
    );

    sync_leap
        .validate(&SyncLeapValidationMetaData::from_chainspec(&chainspec))
        .unwrap();
}

#[test]
fn sync_leap_block_headers_with_signatures_should_be_empty_when_asked_for_a_tip() {
    let (storage, chainspec, blocks) = create_sync_leap_test_chain(&[], false, None);

    let requested_block_hash = *blocks.get(12).unwrap().hash();
    let sync_leap_identifier = SyncLeapIdentifier::sync_to_tip(requested_block_hash);
    let sync_leap_result = storage.get_sync_leap(sync_leap_identifier).unwrap();

    let sync_leap = match sync_leap_result {
        FetchResponse::Fetched(sync_leap) => sync_leap,
        _ => panic!("should have leap sync"),
    };

    assert_eq!(sync_leap.trusted_block_header.height(), 12);
    assert_eq!(
        block_headers_into_heights(&sync_leap.trusted_ancestor_headers),
        vec![11, 10],
    );
    assert!(
        block_headers_with_signatures_into_heights(&sync_leap.block_headers_with_signatures)
            .is_empty()
    );

    sync_leap
        .validate(&SyncLeapValidationMetaData::from_chainspec(&chainspec))
        .unwrap();
}

#[test]
fn sync_leap_should_populate_trusted_ancestor_headers_if_tip_is_a_switch_block() {
    let (storage, chainspec, blocks) = create_sync_leap_test_chain(&[], true, None);

    let requested_block_hash = *blocks.get(13).unwrap().hash();
    let sync_leap_identifier = SyncLeapIdentifier::sync_to_tip(requested_block_hash);
    let sync_leap_result = storage.get_sync_leap(sync_leap_identifier).unwrap();

    let sync_leap = match sync_leap_result {
        FetchResponse::Fetched(sync_leap) => sync_leap,
        _ => panic!("should have leap sync"),
    };

    assert_eq!(sync_leap.trusted_block_header.height(), 13);
    assert_eq!(
        block_headers_into_heights(&sync_leap.trusted_ancestor_headers),
        vec![12, 11, 10],
    );
    assert!(
        block_headers_with_signatures_into_heights(&sync_leap.block_headers_with_signatures)
            .is_empty()
    );

    sync_leap
        .validate(&SyncLeapValidationMetaData::from_chainspec(&chainspec))
        .unwrap();
}

#[test]
fn should_respect_allowed_era_diff_in_get_sync_leap() {
    let maybe_recent_era_count = Some(1);
    let (storage, _, blocks) = create_sync_leap_test_chain(&[], false, maybe_recent_era_count);

    let requested_block_hash = *blocks.get(6).unwrap().hash();
    let sync_leap_identifier = SyncLeapIdentifier::sync_to_tip(requested_block_hash);
    let sync_leap_result = storage.get_sync_leap(sync_leap_identifier).unwrap();

    assert!(
        matches!(sync_leap_result, FetchResponse::NotProvided(_)),
        "should not have sync leap"
    );
}

#[test]
fn should_restrict_returned_blocks() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);

    // Create the following disjoint sequences: 1-2 4-5
    IntoIterator::into_iter([1, 2, 4, 5]).for_each(|height| {
        let block = TestBlockBuilder::new()
            .era(1)
            .height(height)
            .protocol_version(ProtocolVersion::from_parts(1, 5, 0))
            .switch_block(false)
            .build_versioned(&mut harness.rng);

        let was_new = put_complete_block(&mut harness, &mut storage, block);
        assert!(was_new);
    });

    // Without restriction, the node should attempt to return any requested block
    // regardless if it is in the disjoint sequences.
    assert!(storage.should_return_block(0, false));
    assert!(storage.should_return_block(1, false));
    assert!(storage.should_return_block(2, false));
    assert!(storage.should_return_block(3, false));
    assert!(storage.should_return_block(4, false));
    assert!(storage.should_return_block(5, false));
    assert!(storage.should_return_block(6, false));

    // With restriction, the node should attempt to return only the blocks that are
    // on the highest disjoint sequence, i.e blocks 4 and 5 only.
    assert!(!storage.should_return_block(0, true));
    assert!(!storage.should_return_block(1, true));
    assert!(!storage.should_return_block(2, true));
    assert!(!storage.should_return_block(3, true));
    assert!(storage.should_return_block(4, true));
    assert!(storage.should_return_block(5, true));
    assert!(!storage.should_return_block(6, true));
}

#[test]
fn should_get_block_header_by_height() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);

    let block = TestBlockBuilder::new().build_versioned(&mut harness.rng);
    let expected_header = block.clone_header();
    let height = block.height();

    // Requesting the block header before it is in storage should return None.
    assert!(get_block_header_by_height(&mut harness, &mut storage, height, false).is_none());

    let was_new = put_complete_block(&mut harness, &mut storage, block);
    assert!(was_new);

    // Requesting the block header after it is in storage should return the block header.
    let maybe_block_header = get_block_header_by_height(&mut harness, &mut storage, height, false);
    assert!(maybe_block_header.is_some());
    assert_eq!(expected_header, maybe_block_header.unwrap());
}

#[ignore]
#[test]
fn check_force_resync_with_marker_file() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);
    let cfg = WithDir::new(harness.tmp.path(), new_config(&harness));
    let force_resync_file_path = storage.root_path().join(FORCE_RESYNC_FILE_NAME);
    assert!(!force_resync_file_path.exists());

    // Add a couple of blocks into storage.
    let first_block = TestBlockBuilder::new().build_versioned(&mut harness.rng);
    put_complete_block(&mut harness, &mut storage, first_block.clone());
    let second_block = loop {
        // We need to make sure that the second random block has different height than the first
        // one.
        let block = TestBlockBuilder::new().build_versioned(&mut harness.rng);
        if block.height() != first_block.height() {
            break block;
        }
    };
    put_complete_block(&mut harness, &mut storage, second_block);
    // Make sure the completed blocks are not the default anymore.
    assert_ne!(
        storage.get_available_block_range(),
        AvailableBlockRange::RANGE_0_0
    );
    storage.persist_completed_blocks().unwrap();
    drop(storage);

    // The force resync marker file should not exist yet.
    assert!(!force_resync_file_path.exists());
    // Reinitialize storage with force resync enabled.
    let mut storage = storage_fixture_with_force_resync(&cfg);
    // The marker file should be there now.
    assert!(force_resync_file_path.exists());
    // Completed blocks has now been defaulted.
    assert_eq!(
        storage.get_available_block_range(),
        AvailableBlockRange::RANGE_0_0
    );
    let first_block_height = first_block.height();
    // Add a block into storage.
    put_complete_block(&mut harness, &mut storage, first_block);
    assert_eq!(
        storage.get_available_block_range(),
        AvailableBlockRange::new(first_block_height, first_block_height)
    );
    storage.persist_completed_blocks().unwrap();
    drop(storage);

    // We didn't remove the marker file, so it should still be there.
    assert!(force_resync_file_path.exists());
    // Reinitialize storage with force resync enabled.
    let storage = storage_fixture_with_force_resync(&cfg);
    assert!(force_resync_file_path.exists());
    // The completed blocks didn't default this time as the marker file was
    // present.
    assert_eq!(
        storage.get_available_block_range(),
        AvailableBlockRange::new(first_block_height, first_block_height)
    );
    drop(storage);
    // Remove the marker file.
    fs::remove_file(&force_resync_file_path).unwrap();
    assert!(!force_resync_file_path.exists());

    // Reinitialize storage with force resync enabled.
    let storage = storage_fixture_with_force_resync(&cfg);
    // The marker file didn't exist, so it was created.
    assert!(force_resync_file_path.exists());
    // Completed blocks was defaulted again.
    assert_eq!(
        storage.get_available_block_range(),
        AvailableBlockRange::RANGE_0_0
    );
}

// Clippy complains because there's a `OnceCell` in `FinalitySignature`, hence it should not be used
// as a key in `BTreeSet`. However, we don't change the content of the cell during the course of the
// test so there's no risk the hash or order of keys will change.
#[allow(clippy::mutable_key_type)]
#[track_caller]
fn assert_signatures(storage: &Storage, block_hash: BlockHash, expected: Vec<FinalitySignature>) {
    let actual = storage.get_finality_signatures_for_block(block_hash);
    let actual = actual.map_or(BTreeSet::new(), |signatures| {
        signatures.finality_signatures().collect()
    });
    let expected: BTreeSet<_> = expected.into_iter().collect();
    assert_eq!(actual, expected);
}

#[test]
fn store_and_purge_signatures() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);
    let chain_name_hash = ChainNameDigest::random(&mut harness.rng);

    let block_1 = TestBlockBuilder::new().build(&mut harness.rng);
    let fs_1_1 = FinalitySignatureV2::random_for_block(
        *block_1.hash(),
        block_1.height(),
        block_1.header().era_id(),
        chain_name_hash,
        &mut harness.rng,
    );
    let fs_1_2 = FinalitySignatureV2::random_for_block(
        *block_1.hash(),
        block_1.height(),
        block_1.header().era_id(),
        chain_name_hash,
        &mut harness.rng,
    );

    let block_2 = TestBlockBuilder::new().build(&mut harness.rng);
    let fs_2_1 = FinalitySignatureV2::random_for_block(
        *block_2.hash(),
        block_2.height(),
        block_2.header().era_id(),
        chain_name_hash,
        &mut harness.rng,
    );
    let fs_2_2 = FinalitySignatureV2::random_for_block(
        *block_2.hash(),
        block_2.height(),
        block_2.header().era_id(),
        chain_name_hash,
        &mut harness.rng,
    );

    let block_3 = TestBlockBuilder::new().build(&mut harness.rng);
    let fs_3_1 = FinalitySignatureV2::random_for_block(
        *block_3.hash(),
        block_3.height(),
        block_3.header().era_id(),
        chain_name_hash,
        &mut harness.rng,
    );
    let fs_3_2 = FinalitySignatureV2::random_for_block(
        *block_3.hash(),
        block_3.height(),
        block_3.header().era_id(),
        chain_name_hash,
        &mut harness.rng,
    );

    let block_4 = TestBlockBuilder::new().build(&mut harness.rng);

    let _ = put_finality_signature(&mut harness, &mut storage, Box::new(fs_1_1.clone().into()));
    let _ = put_finality_signature(&mut harness, &mut storage, Box::new(fs_1_2.clone().into()));
    let _ = put_finality_signature(&mut harness, &mut storage, Box::new(fs_2_1.clone().into()));
    let _ = put_finality_signature(&mut harness, &mut storage, Box::new(fs_2_2.clone().into()));
    let _ = put_finality_signature(&mut harness, &mut storage, Box::new(fs_3_1.clone().into()));
    let _ = put_finality_signature(&mut harness, &mut storage, Box::new(fs_3_2.clone().into()));

    assert_signatures(
        &storage,
        *block_1.hash(),
        vec![fs_1_1.into(), fs_1_2.into()],
    );
    assert_signatures(
        &storage,
        *block_2.hash(),
        vec![fs_2_1.clone().into(), fs_2_2.clone().into()],
    );
    assert_signatures(
        &storage,
        *block_3.hash(),
        vec![fs_3_1.clone().into(), fs_3_2.clone().into()],
    );
    assert_signatures(&storage, *block_4.hash(), vec![]);

    // Purging for block_1 should leave sigs for block_2 and block_3 intact.
    storage
        .block_store
        .delete_block_signatures(&[*block_1.hash()])
        .unwrap();
    assert_signatures(&storage, *block_1.hash(), vec![]);
    assert_signatures(
        &storage,
        *block_2.hash(),
        vec![fs_2_1.clone().into(), fs_2_2.clone().into()],
    );
    assert_signatures(
        &storage,
        *block_3.hash(),
        vec![fs_3_1.clone().into(), fs_3_2.clone().into()],
    );
    assert_signatures(&storage, *block_4.hash(), vec![]);

    // Purging for block_4 (which has no signatures) should not modify state.
    storage
        .block_store
        .delete_block_signatures(&[*block_4.hash()])
        .unwrap();
    assert_signatures(&storage, *block_1.hash(), vec![]);
    assert_signatures(
        &storage,
        *block_2.hash(),
        vec![fs_2_1.into(), fs_2_2.into()],
    );
    assert_signatures(
        &storage,
        *block_3.hash(),
        vec![fs_3_1.into(), fs_3_2.into()],
    );
    assert_signatures(&storage, *block_4.hash(), vec![]);

    // Purging for all blocks should leave no signatures.
    storage
        .block_store
        .delete_block_signatures(&[
            *block_1.hash(),
            *block_2.hash(),
            *block_3.hash(),
            *block_4.hash(),
        ])
        .unwrap();

    assert_signatures(&storage, *block_1.hash(), vec![]);
    assert_signatures(&storage, *block_2.hash(), vec![]);
    assert_signatures(&storage, *block_3.hash(), vec![]);
    assert_signatures(&storage, *block_4.hash(), vec![]);
}

fn copy_dir_recursive(src: impl AsRef<Path>, dest: impl AsRef<Path>) -> io::Result<()> {
    fs::create_dir_all(&dest)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(entry.path(), dest.as_ref().join(entry.file_name()))?;
        } else {
            fs::copy(entry.path(), dest.as_ref().join(entry.file_name()))?;
        }
    }
    Ok(())
}

#[test]
fn can_retrieve_block_by_height_with_different_block_versions() {
    let mut harness = ComponentHarness::default();

    // BlockV1 as a versioned Block
    let block_14 = TestBlockV1Builder::new()
        .era(1)
        .height(14)
        .switch_block(false)
        .build(&mut harness.rng);

    // BlockV2 as a versioned Block
    let block_v2_33 = TestBlockBuilder::new()
        .era(1)
        .height(33)
        .switch_block(true)
        .build_versioned(&mut harness.rng);
    let block_33: Block = block_v2_33.clone();

    // BlockV2
    let block_v2_99 = TestBlockBuilder::new()
        .era(2)
        .height(99)
        .switch_block(true)
        .build_versioned(&mut harness.rng);
    let block_99: Block = block_v2_99.clone();

    let mut storage = storage_fixture(&harness);

    assert!(get_block(&mut harness, &mut storage, *block_14.hash()).is_none());
    assert!(get_block(&mut harness, &mut storage, *block_v2_33.hash()).is_none());
    assert!(get_block(&mut harness, &mut storage, *block_v2_99.hash()).is_none());
    assert!(!is_block_stored(
        &mut harness,
        &mut storage,
        *block_14.hash(),
    ));
    assert!(!is_block_stored(
        &mut harness,
        &mut storage,
        *block_v2_33.hash(),
    ));
    assert!(!is_block_stored(
        &mut harness,
        &mut storage,
        *block_v2_99.hash(),
    ));

    let was_new = put_block(&mut harness, &mut storage, Arc::new(block_33.clone()));
    assert!(was_new);
    assert!(mark_block_complete(
        &mut harness,
        &mut storage,
        block_v2_33.height(),
    ));

    // block is of the current version so it should be returned
    let block =
        get_block(&mut harness, &mut storage, *block_v2_33.hash()).expect("should have block");
    assert!(matches!(block, Block::V2(_)));

    // block is stored since it was returned before
    assert!(is_block_stored(
        &mut harness,
        &mut storage,
        *block_v2_33.hash(),
    ));

    assert_eq!(
        get_highest_complete_block(&mut harness, &mut storage).as_ref(),
        Some(&block_33)
    );
    assert_eq!(
        get_highest_complete_block_header(&mut harness, &mut storage).as_ref(),
        Some(&block_v2_33.clone_header())
    );
    assert!(get_block_and_metadata_by_height(&mut harness, &mut storage, 0, false).is_none());
    assert!(get_block_header_by_height(&mut harness, &mut storage, 0, false).is_none());
    assert!(get_block_and_metadata_by_height(&mut harness, &mut storage, 14, false).is_none());
    assert!(get_block_header_by_height(&mut harness, &mut storage, 14, false).is_none());
    assert_eq!(
        get_block_and_metadata_by_height(&mut harness, &mut storage, 33, false)
            .unwrap()
            .block,
        block_33
    );
    assert_eq!(
        get_block_header_by_height(&mut harness, &mut storage, 33, true).as_ref(),
        Some(&block_v2_33.clone_header())
    );
    assert!(get_block_and_metadata_by_height(&mut harness, &mut storage, 99, false).is_none());
    assert!(get_block_header_by_height(&mut harness, &mut storage, 99, false).is_none());

    let was_new = put_block(
        &mut harness,
        &mut storage,
        Arc::new(Block::from(block_14.clone())),
    );
    assert!(was_new);

    // block is not of the current version so don't return it
    let block = get_block(&mut harness, &mut storage, *block_14.hash()).expect("should have block");
    assert!(matches!(block, Block::V1(_)));

    // block should be stored as versioned and should be returned
    assert!(get_block(&mut harness, &mut storage, *block_14.hash()).is_some());

    // block is stored since it was returned before
    assert!(is_block_stored(
        &mut harness,
        &mut storage,
        *block_14.hash(),
    ));

    assert_eq!(
        get_highest_complete_block(&mut harness, &mut storage).as_ref(),
        Some(&block_33)
    );
    assert_eq!(
        get_highest_complete_block_header(&mut harness, &mut storage).as_ref(),
        Some(&block_v2_33.clone_header())
    );
    assert!(get_block_and_metadata_by_height(&mut harness, &mut storage, 0, false).is_none());
    assert!(get_block_header_by_height(&mut harness, &mut storage, 0, false).is_none());
    assert_eq!(
        get_block_and_metadata_by_height(&mut harness, &mut storage, 14, false)
            .unwrap()
            .block,
        Block::from(block_14.clone())
    );
    assert_eq!(
        get_block_header_by_height(&mut harness, &mut storage, 14, true).as_ref(),
        None
    );
    assert_eq!(
        get_block_header_by_height(&mut harness, &mut storage, 14, false).as_ref(),
        Some(&block_14.header().clone().into())
    );
    assert_eq!(
        get_block_and_metadata_by_height(&mut harness, &mut storage, 33, false)
            .unwrap()
            .block,
        block_33
    );
    assert_eq!(
        get_block_header_by_height(&mut harness, &mut storage, 33, false).as_ref(),
        Some(&block_v2_33.clone_header())
    );
    assert!(get_block_and_metadata_by_height(&mut harness, &mut storage, 99, false).is_none());
    assert!(get_block_header_by_height(&mut harness, &mut storage, 99, false).is_none());

    // Inserting block with height 99, changes highest.
    let was_new = put_complete_block(&mut harness, &mut storage, block_v2_99.clone());
    // Mark block 99 as complete.
    storage.completed_blocks.insert(99);
    assert!(was_new);

    assert_eq!(
        get_highest_complete_block(&mut harness, &mut storage).as_ref(),
        Some(&(block_v2_99))
    );
    assert_eq!(
        get_highest_complete_block_header(&mut harness, &mut storage).as_ref(),
        Some(&block_v2_99.clone_header())
    );
    assert!(get_block_and_metadata_by_height(&mut harness, &mut storage, 0, false).is_none());
    assert!(get_block_header_by_height(&mut harness, &mut storage, 0, false).is_none());
    assert_eq!(
        get_block_and_metadata_by_height(&mut harness, &mut storage, 14, false)
            .unwrap()
            .block,
        Block::from(block_14.clone())
    );
    assert_eq!(
        get_block_header_by_height(&mut harness, &mut storage, 14, false).as_ref(),
        Some(&block_14.header().clone().into())
    );
    assert_eq!(
        get_block_and_metadata_by_height(&mut harness, &mut storage, 33, false)
            .unwrap()
            .block,
        block_33
    );
    assert_eq!(
        get_block_header_by_height(&mut harness, &mut storage, 33, false).as_ref(),
        Some(&block_v2_33.clone_header())
    );
    assert_eq!(
        get_block_and_metadata_by_height(&mut harness, &mut storage, 99, false)
            .unwrap()
            .block,
        block_99
    );
    assert_eq!(
        get_block_header_by_height(&mut harness, &mut storage, 99, false).as_ref(),
        Some(&block_v2_99.clone_header())
    );
}

static TEST_STORAGE_DIR_1_5_2: Lazy<PathBuf> = Lazy::new(|| {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../resources/test/storage/1.5.2/storage-1")
});
static STORAGE_INFO_FILE_NAME: &str = "storage_info.json";

#[derive(Serialize, Deserialize, Debug)]
struct Node1_5_2BlockInfo {
    height: u64,
    era: EraId,
    approvals_hashes: Option<Vec<ApprovalsHash>>,
    signatures: Option<BlockSignatures>,
    deploy_hashes: Vec<DeployHash>,
}

// Summary information about the context of a database
#[derive(Serialize, Deserialize, Debug)]
struct Node1_5_2StorageInfo {
    net_name: String,
    protocol_version: ProtocolVersion,
    block_range: (u64, u64),
    blocks: HashMap<BlockHash, Node1_5_2BlockInfo>,
    deploys: Vec<DeployHash>,
}

impl Node1_5_2StorageInfo {
    fn from_file(path: impl AsRef<Path>) -> Result<Self, io::Error> {
        Ok(serde_json::from_slice(fs::read(path)?.as_slice()).expect("Malformed JSON"))
    }
}

// Use the storage component APIs to determine if a block is or is not in storage.
fn assert_block_exists_in_storage(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    block_hash: &BlockHash,
    block_height: u64,
    only_from_available_block_range: bool,
    expect_exists_as_latest_version: bool,
    expect_exists_as_versioned: bool,
) {
    let expect_exists = expect_exists_as_latest_version || expect_exists_as_versioned;

    // Check if the block is stored at all
    assert_eq!(
        is_block_stored(harness, storage, *block_hash),
        expect_exists
    );

    // GetBlock should return only blocks from storage that are of the current version.
    assert_eq!(
        get_block(harness, storage, *block_hash).is_some_and(|block| matches!(block, Block::V2(_))),
        expect_exists_as_latest_version
    );

    // Check if we can get the block as a versioned Block.
    let block = get_block(harness, storage, *block_hash);
    assert_eq!(block.is_some_and(|_| true), expect_exists_as_versioned);

    // Check if the header can be fetched from storage.
    assert_eq!(
        get_block_header(
            harness,
            storage,
            *block_hash,
            only_from_available_block_range,
        )
        .is_some_and(|_| true),
        expect_exists
    );
    assert_eq!(
        get_block_header(harness, storage, *block_hash, false).is_some_and(|_| true),
        expect_exists
    );
    assert_eq!(
        storage
            .read_block_header_by_hash(block_hash)
            .unwrap()
            .is_some_and(|_| true),
        expect_exists
    );

    assert_eq!(
        get_block_header_by_height(
            harness,
            storage,
            block_height,
            only_from_available_block_range,
        )
        .is_some_and(|_| true),
        expect_exists
    );
    assert_eq!(
        storage
            .read_block_header_by_height(block_height, only_from_available_block_range)
            .unwrap()
            .is_some_and(|_| true),
        expect_exists
    );
    assert_eq!(
        storage
            .read_block_header_by_height(block_height, false)
            .unwrap()
            .is_some_and(|_| true),
        expect_exists
    );

    if expect_exists {
        assert_eq!(
            storage
                .read_block_with_signatures_by_height(block_height, false)
                .unwrap()
                .block()
                .hash(),
            block_hash
        );
        assert_eq!(
            storage
                .read_block_with_signatures_by_hash(*block_hash, only_from_available_block_range)
                .unwrap()
                .block()
                .height(),
            block_height
        );
        assert_eq!(
            storage
                .read_block_with_signatures_by_height(block_height, false)
                .unwrap()
                .block()
                .hash(),
            block_hash
        );
        assert_eq!(
            storage
                .read_block_with_signatures_by_height(block_height, only_from_available_block_range)
                .unwrap()
                .block()
                .hash(),
            block_hash
        );
    }
}

// Use the storage component APIs to determine if the highest stored block is the one expected.
fn assert_highest_block_in_storage(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    only_from_available_block_range: bool,
    expected_block_hash: &BlockHash,
    expected_block_height: u64,
) {
    assert_eq!(
        get_highest_complete_block_header(harness, storage)
            .unwrap()
            .height(),
        expected_block_height
    );
    let highest_block_header = storage.read_highest_block_header().unwrap();
    assert_eq!(highest_block_header.block_hash(), *expected_block_hash);
    assert_eq!(highest_block_header.height(), expected_block_height);
    assert_eq!(
        get_highest_complete_block(harness, storage).unwrap().hash(),
        expected_block_hash
    );
    assert_eq!(
        get_block_and_metadata_by_height(harness, storage, expected_block_height, false)
            .unwrap()
            .block
            .hash(),
        expected_block_hash
    );

    if only_from_available_block_range {
        assert_eq!(
            storage
                .read_highest_block_with_signatures(true)
                .unwrap()
                .block()
                .hash(),
            expected_block_hash
        );

        assert_eq!(
            get_highest_complete_block(harness, storage).unwrap().hash(),
            expected_block_hash
        );
    }
    assert_eq!(
        storage
            .read_highest_block_with_signatures(false)
            .unwrap()
            .block()
            .hash(),
        expected_block_hash
    );
}

#[test]
// Starting with node 2.0, the `Block` struct is versioned.
// Since this change impacts the storage APIs, create a test to prove that we can still access old
// unversioned blocks through the new APIs and also check that both versioned and unversioned blocks
// can co-exist in storage.
#[ignore = "stop ignoring once decision around Transfer type is made"]
fn check_block_operations_with_node_1_5_2_storage() {
    let rng: TestRng = TestRng::new();

    let temp_dir = tempdir().unwrap();
    copy_dir_recursive(TEST_STORAGE_DIR_1_5_2.as_path(), temp_dir.path()).unwrap();
    let storage_info =
        Node1_5_2StorageInfo::from_file(temp_dir.path().join(STORAGE_INFO_FILE_NAME)).unwrap();
    let mut harness = ComponentHarness::builder()
        .on_disk(temp_dir)
        .rng(rng)
        .build();
    let mut storage = storage_fixture_from_parts(
        &harness,
        None,
        Some(ProtocolVersion::from_parts(2, 0, 0)),
        Some(storage_info.net_name.as_str()),
        None,
        None,
    );
    let chain_name_hash = ChainNameDigest::random(&mut harness.rng);

    // Check that legacy blocks appear in the available range
    let available_range = get_available_block_range(&mut harness, &mut storage);
    assert_eq!(available_range.low(), storage_info.block_range.0);
    assert_eq!(available_range.high(), storage_info.block_range.1);

    // Check that all legacy blocks can be read as Versioned blocks with version set to V1
    for (hash, block_info) in storage_info.blocks.iter() {
        // Since all blocks in this db are V1, the blocks should exist as versioned blocks only.
        assert_block_exists_in_storage(
            &mut harness,
            &mut storage,
            hash,
            block_info.height,
            true,
            false,
            true,
        );

        // Check version
        let block = get_block(&mut harness, &mut storage, *hash).unwrap();
        assert!(matches!(block, Block::V1(_)));

        assert_eq!(block.height(), block_info.height);

        let approvals_hashes = get_approvals_hashes(&mut harness, &mut storage, *hash);
        if let Some(expected_approvals_hashes) = &block_info.approvals_hashes {
            let stored_approvals_hashes = approvals_hashes.unwrap().approvals_hashes().to_vec();
            assert_eq!(stored_approvals_hashes, expected_approvals_hashes.clone());
        }

        let transfers = get_block_transfers(&mut harness, &mut storage, *hash);
        if !block_info.deploy_hashes.is_empty() {
            let mut stored_transfers: Vec<DeployHash> = transfers
                .unwrap()
                .iter()
                .map(|transfer| match transfer {
                    Transfer::V1(transfer_v1) => transfer_v1.deploy_hash,
                    _ => panic!("expected transfer v1 variant"),
                })
                .collect();
            stored_transfers.sort();
            let mut expected_deploys = block_info.deploy_hashes.clone();
            expected_deploys.sort();
            assert_eq!(stored_transfers, expected_deploys);
        }

        if let Some(expected_signatures) = &block_info.signatures {
            for expected_signature in expected_signatures.finality_signatures() {
                let stored_signature = get_block_signature(
                    &mut harness,
                    &mut storage,
                    *hash,
                    Box::new(expected_signature.public_key().clone()),
                )
                .unwrap();
                assert_eq!(stored_signature, expected_signature);
            }
        }
    }

    let highest_expected_block_hash = storage_info
        .blocks
        .iter()
        .find_map(|(hash, info)| (info.height == storage_info.block_range.1).then_some(*hash))
        .unwrap();

    assert_highest_block_in_storage(
        &mut harness,
        &mut storage,
        true,
        &highest_expected_block_hash,
        storage_info.block_range.1,
    );

    assert!(storage.read_highest_block().is_some());
    assert!(storage.get_highest_complete_block().unwrap().is_some());
    assert!(get_highest_complete_block(&mut harness, &mut storage).is_some());
    assert!(storage.read_highest_block().is_some());
    assert!(get_highest_complete_block_header(&mut harness, &mut storage).is_some());
    assert!(storage.read_highest_block_header().is_some());
    assert_eq!(
        storage.read_highest_block().unwrap().height(),
        storage_info.block_range.1
    );

    let mut lowest_stored_block_height = storage_info.block_range.0;
    for height in 0..storage_info.block_range.0 {
        if get_block_header_by_height(&mut harness, &mut storage, height, false).is_some() {
            lowest_stored_block_height = height;
            break;
        }
    }

    // Now add some blocks and test if they can be retrieved correctly
    if let Some(new_lowest_height) = lowest_stored_block_height.checked_sub(1) {
        // Add a BlockV1 that precedes the lowest available block
        let new_lowest_block: Arc<Block> = Arc::new(
            TestBlockV1Builder::new()
                .era(1)
                .height(new_lowest_height)
                .switch_block(false)
                .build_versioned(&mut harness.rng),
        );

        // First check that the block doesn't exist.
        assert_block_exists_in_storage(
            &mut harness,
            &mut storage,
            new_lowest_block.hash(),
            new_lowest_height,
            false,
            false,
            false,
        );

        // Put the block to storage.
        let was_new = put_block(&mut harness, &mut storage, new_lowest_block.clone());
        assert!(was_new);

        let block_signatures = random_signatures(
            &mut harness.rng,
            *new_lowest_block.hash(),
            new_lowest_block.height(),
            new_lowest_block.era_id(),
            chain_name_hash,
        );
        assert!(put_block_signatures(
            &mut harness,
            &mut storage,
            block_signatures,
        ));

        // Check that the block was stored and can be fetched as a versioned Block.
        assert_block_exists_in_storage(
            &mut harness,
            &mut storage,
            new_lowest_block.hash(),
            new_lowest_height,
            false,
            false,
            true,
        );
    }

    {
        let new_highest_block_height = storage.read_highest_block().unwrap().height() + 1;

        // Add a BlockV2 as a versioned block
        let new_highest_block: Arc<Block> = Arc::new(
            TestBlockBuilder::new()
                .era(50)
                .height(new_highest_block_height)
                .switch_block(true)
                .build_versioned(&mut harness.rng),
        );

        // First check that the block doesn't exist.
        assert_block_exists_in_storage(
            &mut harness,
            &mut storage,
            new_highest_block.hash(),
            new_highest_block_height,
            false,
            false,
            false,
        );

        let was_new = put_block(&mut harness, &mut storage, new_highest_block.clone());
        assert!(was_new);

        let block_signatures = random_signatures(
            &mut harness.rng,
            *new_highest_block.hash(),
            new_highest_block.height(),
            new_highest_block.era_id(),
            chain_name_hash,
        );
        assert!(put_block_signatures(
            &mut harness,
            &mut storage,
            block_signatures,
        ));

        // Check that the block was stored and can be fetched as a versioned Block or
        // as a block at the latest version.
        assert_block_exists_in_storage(
            &mut harness,
            &mut storage,
            new_highest_block.hash(),
            new_highest_block_height,
            false,
            true,
            true,
        );

        assert_eq!(
            storage.read_highest_block().unwrap().height(),
            new_highest_block_height
        );
    }

    {
        let new_highest_block_height = storage.read_highest_block().unwrap().height() + 1;

        // Add a BlockV2 as a unversioned block
        let new_highest_block = TestBlockBuilder::new()
            .era(51)
            .height(new_highest_block_height)
            .switch_block(false)
            .build(&mut harness.rng);

        // First check that the block doesn't exist.
        assert_block_exists_in_storage(
            &mut harness,
            &mut storage,
            new_highest_block.hash(),
            new_highest_block_height,
            false,
            false,
            false,
        );

        // Insert the block and mark it complete.
        let was_new =
            put_complete_block(&mut harness, &mut storage, new_highest_block.clone().into());
        assert!(was_new);
        let block_signatures = random_signatures(
            &mut harness.rng,
            *new_highest_block.hash(),
            new_highest_block.height(),
            new_highest_block.era_id(),
            chain_name_hash,
        );
        assert!(put_block_signatures(
            &mut harness,
            &mut storage,
            block_signatures,
        ));

        // Check that the block was stored and can be fetched as a versioned Block or
        // as a block at the latest version.
        assert_block_exists_in_storage(
            &mut harness,
            &mut storage,
            new_highest_block.hash(),
            new_highest_block_height,
            true,
            true,
            true,
        );

        assert_eq!(
            storage.read_highest_block().unwrap().height(),
            new_highest_block_height
        );

        let available_range = get_available_block_range(&mut harness, &mut storage);
        assert_eq!(available_range.high(), new_highest_block_height);

        assert_highest_block_in_storage(
            &mut harness,
            &mut storage,
            true,
            new_highest_block.hash(),
            new_highest_block_height,
        );
    }
}

#[test]
fn storage_should_warm_up_utilization_tracking() {
    let mut harness = ComponentHarness::default();
    let pk = PublicKey::random_ed25519(&mut harness.rng);
    let transaction = TransactionV1Builder::new()
        .with_chain_name("a")
        .with_timestamp(Timestamp::now())
        .with_initiator_addr(pk)
        .build()
        .unwrap();
    let transaction_hash = *transaction.hash();

    let block_32 = TestBlockBuilder::new()
        .era(1)
        .height(32)
        .protocol_version(ProtocolVersion::from_parts(2, 0, 0))
        .switch_block(true)
        .build_versioned(&mut harness.rng);
    let block_33 = TestBlockBuilder::new()
        .era(2)
        .height(33)
        .protocol_version(ProtocolVersion::from_parts(2, 0, 0))
        .switch_block(false)
        .build_versioned(&mut harness.rng);
    let block_34 = TestBlockBuilder::new()
        .era(2)
        .height(34)
        .protocol_version(ProtocolVersion::from_parts(2, 0, 0))
        .transactions(vec![&Transaction::V1(transaction)])
        .switch_block(false)
        .build_versioned(&mut harness.rng);

    let mut storage = storage_fixture(&harness);
    put_complete_block(&mut harness, &mut storage, block_32.clone());
    put_complete_block(&mut harness, &mut storage, block_33.clone());
    put_complete_block(&mut harness, &mut storage, block_34.clone());
    let mut execution_results: HashMap<TransactionHash, ExecutionResult> = HashMap::new();
    execution_results.insert(
        TransactionHash::V1(transaction_hash),
        ExecutionResult::from(ExecutionResultV2::random(&mut harness.rng)),
    );
    put_execution_results(
        &mut harness,
        &mut storage,
        *block_34.hash(),
        block_34.height(),
        block_34.era_id(),
        execution_results,
    );
    drop(storage);
    // We want the warm up to happen again
    let storage = storage_fixture(&harness);
    // We don't care about old eras
    assert!(!storage.utilization_tracker.contains_key(&EraId::new(1)));
    let utilization_for_era_2 = storage
        .utilization_tracker
        .get(&EraId::new(2))
        .expect("expected entry for era: 2");
    assert_eq!(
        *utilization_for_era_2
            .get(&33)
            .expect("expected entry for h: 33"),
        0_u64
    );
    assert!(
        *utilization_for_era_2
            .get(&34)
            .expect("expected entry for h: 34")
            > 0
    ); //We don't really care about the value, but there were execution results so it shouldn't be
       // 0
}

#[test]
fn storage_warm_up_should_ignore_old_disjoint_sequence() {
    let mut harness = ComponentHarness::default();

    let block_31 = TestBlockBuilder::new()
        .era(2)
        .height(31)
        .protocol_version(ProtocolVersion::from_parts(2, 0, 0))
        .switch_block(true)
        .build_versioned(&mut harness.rng);
    let block_33 = TestBlockBuilder::new()
        .era(2)
        .height(33)
        .protocol_version(ProtocolVersion::from_parts(2, 0, 0))
        .switch_block(false)
        .build_versioned(&mut harness.rng);

    let mut storage = storage_fixture(&harness);
    put_complete_block(&mut harness, &mut storage, block_31.clone());
    put_complete_block(&mut harness, &mut storage, block_33.clone());
    drop(storage);
    // We want the warm up to happen again
    let storage = storage_fixture(&harness);
    let utilization_for_era_2 = storage
        .utilization_tracker
        .get(&EraId::new(2))
        .expect("expected entry for era: 2");
    assert!(utilization_for_era_2.get(&31_u64).is_none());
    assert_eq!(
        *utilization_for_era_2
            .get(&33_u64)
            .expect("expected value for h: 33"),
        0
    );
}

/// Returns a signed EVM transaction.
fn evm_transaction(rng: &mut TestRng) -> Transaction {
    use alloy_consensus::{SignableTransaction, TxEnvelope, TxLegacy};
    use alloy_eips::Encodable2718;
    use alloy_primitives::{Bytes as AlloyBytes, Signature, TxKind, U256};
    use k256::ecdsa::{signature::hazmat::PrehashSigner, SigningKey};

    let evm_config = EvmConfig::default();
    let transaction = TxLegacy {
        chain_id: Some(evm_config.chain_id),
        nonce: 0,
        gas_price: evm_config.base_fee_wei(),
        gas_limit: 21_000,
        to: TxKind::Call([1; 20].into()),
        value: U256::ZERO,
        input: AlloyBytes::from(rng.gen::<[u8; 8]>().to_vec()),
    };
    let signing_key = SigningKey::from_slice(&[0x11; 32]).unwrap();
    let (signature, recovery_id) = signing_key
        .sign_prehash(transaction.signature_hash().as_ref())
        .unwrap();
    let signed = transaction.into_signed(Signature::from((signature, recovery_id)));
    let rlp = TxEnvelope::from(signed).encoded_2718();
    Transaction::from(casper_types::EvmTransaction::from_signed_rlp(rlp).unwrap())
}

fn evm_hash_of(transaction: &Transaction) -> TransactionHash {
    let transaction_hash = transaction.hash();
    assert!(
        matches!(transaction_hash, TransactionHash::Evm(_)),
        "should be an EVM transaction"
    );
    transaction_hash
}

/// Returns the timestamp and TTL `storage` records for the transaction with a subjective
/// expiration.
fn recorded_subjective_expiration_data(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    transaction_hash: TransactionHash,
) -> Option<(Timestamp, TimeDiff)> {
    let response = harness.send_request(storage, move |responder| {
        StorageRequest::GetSubjectiveExpirationData {
            transaction_hash,
            responder,
        }
        .into()
    });
    assert!(harness.is_idle());
    response
}

fn dummy_checksum_registry_proof() -> TrieMerkleProof<Key, StoredValue> {
    TrieMerkleProof::new(
        Key::ChecksumRegistry,
        StoredValue::CLValue(CLValue::from_t(()).unwrap()),
        Default::default(),
    )
}

/// The approvals hashes of `block`, which executed `executed`.
fn approvals_hashes_of(block: &BlockV2, executed: &[Transaction]) -> ApprovalsHashes {
    ApprovalsHashes::new(
        *block.hash(),
        executed
            .iter()
            .map(|transaction| transaction.compute_id().approvals_hash())
            .collect(),
        dummy_checksum_registry_proof(),
    )
}

/// The extensions of `block`, which executed its EVM transactions with `canonical_expirations`, or `None`
/// if it has no EVM transactions.
fn block_extensions_of(
    block: &BlockV2,
    canonical_expirations: CanonicalExpirations,
) -> BlockExtensions {
    BlockExtensions::new(
        *block.hash(),
        canonical_expirations,
        dummy_checksum_registry_proof(),
    )
}

/// Stores `block` as having executed `executed`, its EVM transactions with `canonical_expirations`.
fn put_executed_block_with(
    harness: &mut ComponentHarness<UnitTestEvent>,
    storage: &mut Storage,
    block: &BlockV2,
    executed: &[Transaction],
    canonical_expirations: CanonicalExpirations,
) {
    let approvals_hashes = approvals_hashes_of(block, executed);
    let block_extensions = block_extensions_of(block, canonical_expirations);
    let execution_results = executed
        .iter()
        .map(|transaction| {
            (
                transaction.hash(),
                ExecutionResult::from(ExecutionResultV2::random(&mut harness.rng)),
            )
        })
        .collect();
    let block = Block::from(block.clone());
    assert!(storage
        .put_executed_block(
            &block,
            &approvals_hashes,
            &block_extensions,
            execution_results
        )
        .unwrap());
}

#[test]
fn should_record_when_evm_transaction_was_first_stored() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);
    let transaction = evm_transaction(&mut harness.rng);
    let evm_hash = evm_hash_of(&transaction);
    assert_eq!(
        recorded_subjective_expiration_data(&mut harness, &mut storage, evm_hash),
        None
    );

    let before = Timestamp::now();
    assert!(put_transaction(&mut harness, &mut storage, &transaction));
    let after = Timestamp::now();
    let (timestamp, ttl) =
        recorded_subjective_expiration_data(&mut harness, &mut storage, evm_hash)
            .expect("should record the subjective expiration");
    assert!(before <= timestamp && timestamp <= after);
    assert_eq!(ttl, storage.evm_config.transaction_ttl);

    // Receiving the transaction again doesn't change when it was first received.
    assert!(!put_transaction(&mut harness, &mut storage, &transaction));
    assert_eq!(
        recorded_subjective_expiration_data(&mut harness, &mut storage, evm_hash),
        Some((timestamp, ttl))
    );
}

#[test]
fn should_record_evm_transaction_with_proposed_timestamp_unless_known() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);
    let transaction = evm_transaction(&mut harness.rng);
    let evm_hash = evm_hash_of(&transaction);
    let ttl = storage.evm_config.transaction_ttl;

    // Fetching the transaction for a proposal records nothing.
    let to_store = Arc::new(transaction.clone());
    assert!(harness.send_request(&mut storage, move |responder| {
        StorageRequest::PutTransaction {
            transaction: to_store,
            record_receipt: false,
            responder,
        }
        .into()
    }));
    assert_eq!(
        recorded_subjective_expiration_data(&mut harness, &mut storage, evm_hash),
        None
    );

    // The first proposal's timestamp is recorded and kept, also when the transaction is received.
    let proposed = Timestamp::from(1_000);
    for timestamp in [proposed, Timestamp::from(2_000)] {
        let recorded = harness.send_request(&mut storage, move |responder| {
            StorageRequest::RecordSubjectiveExpirationIfUnknown {
                transaction_hash: evm_hash,
                timestamp,
                responder,
            }
            .into()
        });
        assert_eq!(recorded, Some((proposed, ttl)));
    }
    assert!(!put_transaction(&mut harness, &mut storage, &transaction));
    assert_eq!(
        recorded_subjective_expiration_data(&mut harness, &mut storage, evm_hash),
        Some((proposed, ttl))
    );
}

#[test]
fn should_record_receipt_of_stored_evm_transaction_without_record() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);
    let transaction = evm_transaction(&mut harness.rng);
    let evm_hash = evm_hash_of(&transaction);
    let to_store = Arc::new(transaction.clone());
    assert!(harness.send_request(&mut storage, move |responder| {
        StorageRequest::PutTransaction {
            transaction: to_store,
            record_receipt: false,
            responder,
        }
        .into()
    }));
    assert!(!put_transaction(&mut harness, &mut storage, &transaction));
    assert!(recorded_subjective_expiration_data(&mut harness, &mut storage, evm_hash).is_some());
}

#[test]
fn should_align_subjective_expiration_of_evm_transaction_with_executed_block() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);
    let transaction = evm_transaction(&mut harness.rng);
    let evm_hash = evm_hash_of(&transaction);
    let block = TestBlockBuilder::new()
        .transactions(iter::once(&transaction))
        .build(&mut harness.rng);
    let canonical = (Timestamp::from(1_000), TimeDiff::from_seconds(60));

    assert!(put_transaction(&mut harness, &mut storage, &transaction));
    assert_ne!(
        recorded_subjective_expiration_data(&mut harness, &mut storage, evm_hash),
        Some(canonical)
    );
    put_executed_block_with(
        &mut harness,
        &mut storage,
        &block,
        std::slice::from_ref(&transaction),
        CanonicalExpirations::from([(evm_hash, canonical)]),
    );
    assert_eq!(
        recorded_subjective_expiration_data(&mut harness, &mut storage, evm_hash),
        Some(canonical)
    );
}

#[test]
fn should_align_subjective_expiration_of_evm_transaction_when_block_extensions_are_stored() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);
    let transaction = evm_transaction(&mut harness.rng);
    let evm_hash = evm_hash_of(&transaction);
    let block = TestBlockBuilder::new()
        .transactions(iter::once(&transaction))
        .build(&mut harness.rng);
    let canonical = (Timestamp::from(1_000), TimeDiff::from_seconds(60));
    let block_extensions = Box::new(block_extensions_of(
        &block,
        CanonicalExpirations::from([(evm_hash, canonical)]),
    ));

    assert!(put_transaction(&mut harness, &mut storage, &transaction));

    let expected = (*block_extensions).clone();
    harness.send_request(&mut storage, move |responder| {
        StorageRequest::PutBlockExtensions {
            block_extensions,
            responder,
        }
        .into()
    });
    assert!(harness.is_idle());
    assert_eq!(
        recorded_subjective_expiration_data(&mut harness, &mut storage, evm_hash),
        Some(canonical)
    );
    let stored_block_extensions = harness.send_request(&mut storage, |responder| {
        StorageRequest::GetBlockExtensions {
            block_hash: *block.hash(),
            responder,
        }
        .into()
    });
    assert_eq!(stored_block_extensions, Some(expected));
}

/// As in a historical sync, the block's extensions can be stored before the transaction, whose
/// receipt then doesn't override the canonical subjective expiration.
#[test]
fn should_keep_canonical_subjective_expiration_of_evm_transaction_stored_after_its_block() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);
    let transaction = evm_transaction(&mut harness.rng);
    let evm_hash = evm_hash_of(&transaction);
    let block = TestBlockBuilder::new()
        .transactions(iter::once(&transaction))
        .build(&mut harness.rng);
    let canonical = (Timestamp::from(1_000), TimeDiff::from_seconds(60));
    let block_extensions = Box::new(block_extensions_of(
        &block,
        CanonicalExpirations::from([(evm_hash, canonical)]),
    ));

    harness.send_request(&mut storage, move |responder| {
        StorageRequest::PutBlockExtensions {
            block_extensions,
            responder,
        }
        .into()
    });
    assert!(harness.is_idle());
    assert!(put_transaction(&mut harness, &mut storage, &transaction));
    assert_eq!(
        recorded_subjective_expiration_data(&mut harness, &mut storage, evm_hash),
        Some(canonical)
    );
}

#[test]
fn should_store_empty_block_extensions_for_executed_block_without_evm_transactions() {
    let mut harness = ComponentHarness::default();
    let mut storage = storage_fixture(&harness);
    let transaction = Transaction::random(&mut harness.rng);
    let block = TestBlockBuilder::new()
        .transactions(iter::once(&transaction))
        .build(&mut harness.rng);
    assert!(put_transaction(&mut harness, &mut storage, &transaction));
    put_executed_block_with(
        &mut harness,
        &mut storage,
        &block,
        std::slice::from_ref(&transaction),
        CanonicalExpirations::new(),
    );
    let stored_block_extensions = harness.send_request(&mut storage, |responder| {
        StorageRequest::GetBlockExtensions {
            block_hash: *block.hash(),
            responder,
        }
        .into()
    });
    assert_eq!(
        stored_block_extensions,
        Some(block_extensions_of(&block, CanonicalExpirations::new()))
    );
}
