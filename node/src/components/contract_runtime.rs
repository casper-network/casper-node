//! Contract Runtime component.

mod config;
mod error;
mod event;
mod exec_queue;
mod metrics;
mod operations;
mod rewards;
#[cfg(test)]
mod tests;
mod types;
mod utils;

use std::{
    cmp::Ordering,
    convert::TryInto,
    fmt::{self, Debug, Formatter},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

use casper_executor_wasm::{ExecutorConfigBuilder, ExecutorKind, ExecutorV2};
use datasize::DataSize;
use lmdb::DatabaseFlags;
use prometheus::Registry;
use tracing::{debug, error, info, trace};

use casper_execution_engine::engine_state::{EngineConfigBuilder, ExecutionEngineV1};
use casper_storage::{
    block_store::lmdb::LmdbBlockStore,
    data_access_layer::{
        AddressableEntityRequest, AddressableEntityResult, DataAccessLayer,
        EntryPointExistsRequest, ExecutionResultsChecksumRequest, FlushRequest, FlushResult,
        GenesisRequest, GenesisResult, ProtocolUpgradeRequest, ProtocolUpgradeResult,
        PutTrieRequest, PutTrieResult, TrieRequest,
    },
    global_state::{
        state::{lmdb::LmdbGlobalState, CommitProvider, StateProvider},
        transaction_source::lmdb::LmdbEnvironment,
        trie_store::lmdb::LmdbTrieStore,
    },
    system::genesis::GenesisError,
    tracking_copy::TrackingCopyError,
};
use casper_types::{
    account::AccountHash, ActivationPoint, Chainspec, ChainspecRawBytes, ChainspecRegistry, Digest,
    EntityAddr, EraId, Key, ProtocolUpgradeConfig,
};

use crate::{
    components::{fetcher::FetchResponse, Component, ComponentState},
    contract_runtime::types::EraPrice,
    effect::{
        announcements::{
            ContractRuntimeAnnouncement, FatalAnnouncement, MetaBlockAnnouncement,
            NonExecutableBlockAnnouncement, UnexecutedBlockAnnouncement,
        },
        incoming::{TrieDemand, TrieRequest as TrieRequestMessage, TrieRequestIncoming},
        requests::{ContractRuntimeRequest, NetworkRequest, StorageRequest},
        EffectBuilder, EffectExt, Effects, Responder,
    },
    fatal,
    protocol::Message,
    types::{TrieOrChunk, TrieOrChunkId},
    utils::{stacked_serde::deserialize_bincode_with_stack, write_queue::WriteQueue},
    NodeRng,
};
pub(crate) use config::Config;
pub(crate) use error::{BlockExecutionError, ConfigError, ContractRuntimeError, StateResultError};
pub(crate) use event::Event;
use exec_queue::{ExecQueue, QueueItem};
use metrics::Metrics;
#[cfg(test)]
pub(crate) use operations::compute_execution_results_checksum;
pub use operations::execute_finalized_block;
use operations::speculatively_execute;
pub(crate) use types::{
    BlockAndExecutionArtifacts, ExecutionArtifact, ExecutionPreState, SpeculativeExecutionResult,
    StepOutcome,
};
use utils::{exec_and_check_next, run_intensive_task};

const COMPONENT_NAME: &str = "contract_runtime";

pub(crate) const APPROVALS_CHECKSUM_NAME: &str = "approvals_checksum";
pub(crate) const EXECUTION_RESULTS_CHECKSUM_NAME: &str = "execution_results_checksum";

/// A trie waiting to be stored.
struct PendingTrie {
    request: PutTrieRequest,
    responder: Responder<PutTrieResult>,
    received: Instant,
}

/// The contract runtime components.
#[derive(DataSize)]
pub(crate) struct ContractRuntime {
    state: ComponentState,
    execution_pre_state: Arc<Mutex<ExecutionPreState>>,
    #[data_size(skip)]
    execution_engine_v1: Arc<ExecutionEngineV1>,
    #[data_size(skip)]
    execution_engine_v2: ExecutorV2,
    metrics: Arc<Metrics>,
    /// Finalized blocks waiting for their pre-state hash to start executing.
    exec_queue: ExecQueue,
    /// The chainspec.
    chainspec: Arc<Chainspec>,
    #[data_size(skip)]
    data_access_layer: Arc<DataAccessLayer<LmdbGlobalState>>,
    #[data_size(skip)]
    trie_writes: Arc<WriteQueue<PendingTrie>>,
    current_gas_price: EraPrice,
    /// Selected protocol package directory, separate from the global-state database.
    protocol_dir: PathBuf,
}

impl Debug for ContractRuntime {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContractRuntime").finish()
    }
}

impl ContractRuntime {
    pub(crate) fn new(
        storage_dir: &Path,
        protocol_dir: &Path,
        block_store: LmdbBlockStore,
        contract_runtime_config: &Config,
        chainspec: Arc<Chainspec>,
        registry: &Registry,
    ) -> Result<Self, ConfigError> {
        let execution_pre_state = Arc::new(Mutex::new(ExecutionPreState::default()));

        let current_gas_price = match chainspec.protocol_config.activation_point {
            ActivationPoint::EraId(era_id) => {
                EraPrice::new(era_id, chainspec.vacancy_config.min_gas_price)
            }
            ActivationPoint::Genesis(_) => {
                EraPrice::new(EraId::new(0), chainspec.vacancy_config.min_gas_price)
            }
        };
        let enable_addressable_entity = chainspec.core_config.enable_addressable_entity;
        let engine_config = EngineConfigBuilder::new()
            .with_max_query_depth(contract_runtime_config.max_query_depth_or_default())
            .with_max_associated_keys(chainspec.core_config.max_associated_keys)
            .with_max_runtime_call_stack_height(chainspec.core_config.max_runtime_call_stack_height)
            .with_minimum_delegation_amount(chainspec.core_config.minimum_delegation_amount)
            .with_maximum_delegation_amount(chainspec.core_config.maximum_delegation_amount)
            .with_strict_argument_checking(chainspec.core_config.strict_argument_checking)
            .with_vesting_schedule_period_millis(
                chainspec.core_config.vesting_schedule_period.millis(),
            )
            .with_max_delegators_per_validator(chainspec.core_config.max_delegators_per_validator)
            .with_wasm_config(chainspec.wasm_config)
            .with_system_config(chainspec.system_costs_config)
            .with_administrative_accounts(chainspec.core_config.administrators.clone())
            .with_allow_auction_bids(chainspec.core_config.allow_auction_bids)
            .with_allow_unrestricted_transfers(chainspec.core_config.allow_unrestricted_transfers)
            .with_refund_handling(chainspec.core_config.refund_handling)
            .with_fee_handling(chainspec.core_config.fee_handling)
            .with_enable_entity(enable_addressable_entity)
            .with_trap_on_ambiguous_entity_version(
                chainspec.core_config.trap_on_ambiguous_entity_version,
            )
            .with_protocol_version(chainspec.protocol_version())
            .with_storage_costs(chainspec.storage_costs)
            .with_minimum_bid_amount(chainspec.core_config.minimum_bid_amount)
            .build();

        let data_access_layer = Arc::new(
            Self::new_data_access_layer(
                storage_dir,
                block_store,
                contract_runtime_config,
                enable_addressable_entity,
            )
            .map_err(ConfigError::GlobalState)?,
        );

        let execution_engine_v1 = Arc::new(ExecutionEngineV1::new(engine_config));

        let executor_v2 = {
            let executor_config = ExecutorConfigBuilder::default()
                .with_memory_limit(chainspec.wasm_config.v2().max_memory())
                .with_executor_kind(ExecutorKind::Compiled)
                .with_wasm_config(*chainspec.wasm_config.v2())
                .with_storage_costs(chainspec.storage_costs)
                .with_message_limits(chainspec.wasm_config.messages_limits())
                .build()
                .expect("Should build");
            ExecutorV2::new(executor_config, Arc::clone(&execution_engine_v1))
        };

        let metrics = Arc::new(Metrics::new(registry)?);

        Ok(ContractRuntime {
            protocol_dir: protocol_dir.to_path_buf(),
            state: ComponentState::Initialized,
            execution_pre_state,
            execution_engine_v1,
            execution_engine_v2: executor_v2,
            metrics,
            exec_queue: Default::default(),
            chainspec,
            data_access_layer,
            trie_writes: Default::default(),
            current_gas_price,
        })
    }

    pub(crate) fn set_execution_pre_state(&mut self, sequential_block_state: ExecutionPreState) {
        let next_block_height = sequential_block_state.next_block_height();
        let mut execution_pre_state = self.execution_pre_state.lock().unwrap();
        *execution_pre_state = sequential_block_state;

        let new_len = self
            .exec_queue
            .remove_older_then(execution_pre_state.next_block_height());
        self.metrics.exec_queue_size.set(new_len);
        debug!(next_block_height, "ContractRuntime: set initial state");
    }

    /// Returns the current execution prestate.
    pub(crate) fn execution_pre_state(&self) -> ExecutionPreState {
        let execution_pre_state = self.execution_pre_state.lock().unwrap();
        execution_pre_state.clone()
    }

    fn new_data_access_layer(
        storage_dir: &Path,
        block_store: LmdbBlockStore,
        contract_runtime_config: &Config,
        enable_addressable_entity: bool,
    ) -> Result<DataAccessLayer<LmdbGlobalState>, casper_storage::global_state::error::Error> {
        let data_access_layer = {
            let environment = Arc::new(LmdbEnvironment::new(
                storage_dir,
                contract_runtime_config.max_global_state_size_or_default(),
                contract_runtime_config.max_readers_or_default(),
                contract_runtime_config.manual_sync_enabled_or_default(),
            )?);

            let trie_store = Arc::new(LmdbTrieStore::new(
                &environment,
                None,
                DatabaseFlags::empty(),
            )?);

            let max_query_depth = contract_runtime_config.max_query_depth_or_default();
            let global_state = LmdbGlobalState::empty(
                environment,
                trie_store,
                max_query_depth,
                enable_addressable_entity,
            )?;

            DataAccessLayer {
                state: global_state,
                block_store,
                max_query_depth,
                enable_addressable_entity,
            }
        };
        Ok(data_access_layer)
    }

    /// How many blocks are backed up in the queue
    pub(crate) fn queue_depth(&self) -> usize {
        self.exec_queue.len()
    }

    /// Commits a genesis request.
    pub(crate) fn commit_genesis(
        &self,
        chainspec: &Chainspec,
        chainspec_raw_bytes: &ChainspecRawBytes,
    ) -> GenesisResult {
        debug!("commit_genesis");
        let start = Instant::now();
        let protocol_version = chainspec.protocol_config.version;
        let chainspec_hash = chainspec.hash();
        let bytecodes = match crate::utils::evm_preinstalls::load_preinstall_bytecodes(
            &self.protocol_dir,
            chainspec.evm_config.enabled,
            &chainspec.evm_config.preinstalls,
        ) {
            Ok(bytecodes) => bytecodes,
            Err(error) => {
                return GenesisResult::Failure(GenesisError::EvmPreinstall(error.to_string()))
            }
        };
        let genesis_config =
            casper_types::GenesisConfig::from(chainspec).with_evm_preinstall_bytecodes(bytecodes);
        let account_bytes = match chainspec_raw_bytes.maybe_genesis_accounts_bytes() {
            Some(bytes) => bytes,
            None => {
                error!("failed to provide genesis account bytes in commit genesis");
                return GenesisResult::Failure(GenesisError::MissingGenesisAccounts);
            }
        };

        let chainspec_registry = ChainspecRegistry::new_with_genesis(
            chainspec_raw_bytes.chainspec_bytes(),
            account_bytes,
        );

        let genesis_request = GenesisRequest::new(
            chainspec_hash,
            protocol_version,
            genesis_config,
            chainspec_registry,
        );

        let data_access_layer = Arc::clone(&self.data_access_layer);
        let result = data_access_layer.genesis(genesis_request);
        self.metrics
            .commit_genesis
            .observe(start.elapsed().as_secs_f64());
        debug!(?result, "upgrade result");
        if result.is_success() {
            let flush_req = FlushRequest::new();
            if let FlushResult::Failure(err) = data_access_layer.flush(flush_req) {
                return GenesisResult::Failure(GenesisError::TrackingCopy(
                    TrackingCopyError::Storage(err),
                ));
            }
        }
        result
    }

    /// Commits a protocol upgrade against global state and flushes it to disk.
    ///
    /// The commit itself runs on the blocking thread-pool (via `run_intensive_task`), since it
    /// can take a long time; this lets the caller bound the wait with a timeout instead of
    /// stalling its task indefinitely.
    pub(crate) async fn commit_protocol_upgrade(
        &self,
        upgrade_config: ProtocolUpgradeConfig,
    ) -> Result<Digest, String> {
        debug!(?upgrade_config, "upgrade");
        let start = Instant::now();
        let protocol_dir = self.protocol_dir.clone();

        let data_access_layer = Arc::clone(&self.data_access_layer);
        let metrics = Arc::clone(&self.metrics);
        run_intensive_task(move || {
            let bytecodes = crate::utils::evm_preinstalls::load_preinstall_bytecodes(
                &protocol_dir,
                upgrade_config.evm_config().enabled,
                &upgrade_config.evm_config().preinstalls,
            )
            .map_err(|error| error.to_string())?;
            let upgrade_request = ProtocolUpgradeRequest::new(
                upgrade_config.with_evm_preinstall_bytecodes(bytecodes),
            );
            let result = data_access_layer.protocol_upgrade(upgrade_request);
            if result.is_success() {
                info!("committed upgrade");
                metrics
                    .commit_upgrade
                    .observe(start.elapsed().as_secs_f64());
                let flush_req = FlushRequest::new();
                if let FlushResult::Failure(err) = data_access_layer.flush(flush_req) {
                    return Err(format!("{:?}", err));
                }
            }

            match result {
                ProtocolUpgradeResult::RootNotFound => {
                    Err("Root not found for protocol upgrade".to_string())
                }
                ProtocolUpgradeResult::Failure(err) => Err(format!("{:?}", err)),
                ProtocolUpgradeResult::Success {
                    post_state_hash, ..
                } => Ok(post_state_hash),
            }
        })
        .await
    }

    /// Handles a contract runtime request.
    fn handle_contract_runtime_request<REv>(
        &mut self,
        effect_builder: EffectBuilder<REv>,
        _rng: &mut NodeRng,
        request: ContractRuntimeRequest,
    ) -> Effects<Event>
    where
        REv: From<ContractRuntimeRequest>
            + From<ContractRuntimeAnnouncement>
            + From<StorageRequest>
            + From<MetaBlockAnnouncement>
            + From<UnexecutedBlockAnnouncement>
            + From<FatalAnnouncement>
            + From<NonExecutableBlockAnnouncement>
            + Send,
    {
        match request {
            ContractRuntimeRequest::Query {
                request: query_request,
                responder,
            } => {
                trace!(?query_request, "query");
                let metrics = Arc::clone(&self.metrics);
                let data_access_layer = Arc::clone(&self.data_access_layer);
                async move {
                    let start = Instant::now();
                    let result = data_access_layer.query(query_request);
                    metrics.run_query.observe(start.elapsed().as_secs_f64());
                    trace!(?result, "query result");
                    responder.respond(result).await
                }
                .ignore()
            }
            ContractRuntimeRequest::QueryByPrefix {
                request: query_request,
                responder,
            } => {
                trace!(?query_request, "query by prefix");
                let metrics = Arc::clone(&self.metrics);
                let data_access_layer = Arc::clone(&self.data_access_layer);
                async move {
                    let start = Instant::now();

                    let result = data_access_layer.prefixed_values(query_request);
                    metrics.run_query.observe(start.elapsed().as_secs_f64());
                    trace!(?result, "query by prefix result");
                    responder.respond(result).await
                }
                .ignore()
            }
            ContractRuntimeRequest::GetBalance {
                request: balance_request,
                responder,
            } => {
                trace!(?balance_request, "balance");
                let metrics = Arc::clone(&self.metrics);
                let data_access_layer = Arc::clone(&self.data_access_layer);
                async move {
                    let start = Instant::now();
                    let result = data_access_layer.balance(balance_request);
                    metrics.get_balance.observe(start.elapsed().as_secs_f64());
                    trace!(?result, "balance result");
                    responder.respond(result).await
                }
                .ignore()
            }
            ContractRuntimeRequest::GetEraValidators {
                request: era_validators_request,
                responder,
            } => {
                trace!(?era_validators_request, "get era validators request");
                let metrics = Arc::clone(&self.metrics);
                let data_access_layer = Arc::clone(&self.data_access_layer);
                async move {
                    let start = Instant::now();
                    let result = data_access_layer.era_validators(era_validators_request);
                    metrics
                        .get_era_validators
                        .observe(start.elapsed().as_secs_f64());
                    trace!(?result, "era validators result");
                    responder.respond(result).await
                }
                .ignore()
            }
            ContractRuntimeRequest::GetSeigniorageRecipients { request, responder } => {
                trace!(?request, "get seigniorage recipients request");
                let metrics = Arc::clone(&self.metrics);
                let data_access_layer = Arc::clone(&self.data_access_layer);
                async move {
                    let start = Instant::now();
                    let result = data_access_layer.seigniorage_recipients(request);
                    metrics
                        .get_seigniorage_recipients
                        .observe(start.elapsed().as_secs_f64());
                    trace!(?result, "seigniorage recipients result");
                    responder.respond(result).await
                }
                .ignore()
            }
            ContractRuntimeRequest::GetExecutionResultsChecksum {
                state_root_hash,
                responder,
            } => {
                trace!(?state_root_hash, "get execution results checksum request");
                let metrics = Arc::clone(&self.metrics);
                let data_access_layer = Arc::clone(&self.data_access_layer);
                async move {
                    let start = Instant::now();
                    let request = ExecutionResultsChecksumRequest::new(state_root_hash);
                    let result = data_access_layer.execution_result_checksum(request);
                    metrics
                        .execution_results_checksum
                        .observe(start.elapsed().as_secs_f64());
                    trace!(?result, "execution result checksum");
                    responder.respond(result).await
                }
                .ignore()
            }
            ContractRuntimeRequest::GetAddressableEntity {
                state_root_hash,
                entity_addr,
                responder,
            } => {
                trace!(?state_root_hash, "get addressable entity");
                let metrics = Arc::clone(&self.metrics);
                let data_access_layer = Arc::clone(&self.data_access_layer);
                async move {
                    let start = Instant::now();
                    let entity_key = match entity_addr {
                        EntityAddr::SmartContract(_) | EntityAddr::System(_) => Key::AddressableEntity(entity_addr),
                        EntityAddr::Account(account) => Key::Account(AccountHash::new(account)),
                    };
                    let request = AddressableEntityRequest::new(state_root_hash, entity_key);
                    let result = data_access_layer.addressable_entity(request);
                    let result = match &result {
                        AddressableEntityResult::ValueNotFound(msg) => {
                            if entity_addr.is_contract() {
                                trace!(%msg, "can not read addressable entity by Key::AddressableEntity or Key::Account, will try by Key::Hash");
                                let entity_key = Key::Hash(entity_addr.value());
                                let request = AddressableEntityRequest::new(state_root_hash, entity_key);
                                data_access_layer.addressable_entity(request)
                            }
                            else {
                                result
                            }
                        },
                        AddressableEntityResult::RootNotFound |
                        AddressableEntityResult::Success { .. } |
                        AddressableEntityResult::Failure(_) => result,
                    };

                    metrics
                        .addressable_entity
                        .observe(start.elapsed().as_secs_f64());
                    trace!(?result, "get addressable entity");
                    responder.respond(result).await
                }
                .ignore()
            }
            ContractRuntimeRequest::GetEntryPointExists {
                state_root_hash,
                contract_hash,
                entry_point_name,
                responder,
            } => {
                trace!(?state_root_hash, "get entry point");
                let metrics = Arc::clone(&self.metrics);
                let data_access_layer = Arc::clone(&self.data_access_layer);
                async move {
                    let start = Instant::now();
                    let request = EntryPointExistsRequest::new(
                        state_root_hash,
                        entry_point_name,
                        contract_hash,
                    );
                    let result = data_access_layer.entry_point_exists(request);
                    metrics.entry_points.observe(start.elapsed().as_secs_f64());
                    trace!(?result, "get addressable entity");
                    responder.respond(result).await
                }
                .ignore()
            }
            ContractRuntimeRequest::GetTaggedValues {
                request: tagged_values_request,
                responder,
            } => {
                trace!(?tagged_values_request, "tagged values request");
                let metrics = Arc::clone(&self.metrics);
                let data_access_layer = Arc::clone(&self.data_access_layer);
                async move {
                    let start = Instant::now();
                    let result = data_access_layer.tagged_values(tagged_values_request);
                    metrics
                        .get_all_values
                        .observe(start.elapsed().as_secs_f64());
                    trace!(?result, "get all values result");
                    responder.respond(result).await
                }
                .ignore()
            }
            // trie related events
            ContractRuntimeRequest::GetTrie {
                request: trie_request,
                responder,
            } => {
                trace!(?trie_request, "trie request");
                let metrics = Arc::clone(&self.metrics);
                let data_access_layer = Arc::clone(&self.data_access_layer);
                async move {
                    let start = Instant::now();
                    let result = data_access_layer.trie(trie_request);
                    metrics.get_trie.observe(start.elapsed().as_secs_f64());
                    trace!(?result, "trie response");
                    responder.respond(result).await
                }
                .ignore()
            }
            ContractRuntimeRequest::PutTrie {
                request: put_trie_request,
                responder,
            } => {
                trace!(?put_trie_request, "put trie request");
                if !self.trie_writes.enqueue(PendingTrie {
                    request: put_trie_request,
                    responder,
                    received: Instant::now(),
                }) {
                    // The active writer will pick it up.
                    return Effects::new();
                }
                let metrics = Arc::clone(&self.metrics);
                let data_access_layer = Arc::clone(&self.data_access_layer);
                let trie_writes = Arc::clone(&self.trie_writes);
                async move {
                    while let Some(batch) = trie_writes.next_batch() {
                        let mut requests = Vec::with_capacity(batch.len());
                        let mut waiting = Vec::with_capacity(batch.len());
                        for pending in batch {
                            requests.push(pending.request);
                            waiting.push((pending.responder, pending.received));
                        }
                        let data_access_layer = Arc::clone(&data_access_layer);
                        let write = move || {
                            let results = data_access_layer.state().put_tries(requests);
                            let flush_result = data_access_layer.flush(FlushRequest::new());
                            (results, flush_result)
                        };
                        let (results, flush_result) = match tokio::task::spawn_blocking(write).await
                        {
                            Ok(output) => output,
                            Err(error) => {
                                fatal!(effect_builder, "failed to store tries: {}", error).await;
                                return;
                            }
                        };
                        if let FlushResult::Failure(gse) = flush_result {
                            fatal!(effect_builder, "error flushing data environment {:?}", gse)
                                .await;
                        }
                        // Only report tries as stored once they are safely on disk.
                        for (result, (responder, received)) in results.into_iter().zip(waiting) {
                            metrics.put_trie.observe(received.elapsed().as_secs_f64());
                            trace!(?result, "put trie response");
                            responder.respond(result).await;
                        }
                    }
                }
                .ignore()
            }
            ContractRuntimeRequest::EnqueueBlockForExecution {
                executable_block,
                key_block_height_for_activation_point,
                meta_block_state,
            } => {
                let mut effects = Effects::new();
                let mut exec_queue = self.exec_queue.clone();
                let finalized_block_height = executable_block.height;
                let era_id = executable_block.era_id;
                let current_pre_state = self.execution_pre_state.lock().unwrap();
                let next_block_height = current_pre_state.next_block_height();
                match finalized_block_height.cmp(&next_block_height) {
                    // An old block: it won't be enqueued:
                    Ordering::Less => {
                        debug!(
                            %era_id,
                            "ContractRuntime: finalized block({}) precedes expected next block({})",
                            finalized_block_height,
                            next_block_height,
                        );
                        effects.extend(
                            effect_builder
                                .announce_not_enqueuing_old_executable_block(finalized_block_height)
                                .ignore(),
                        );
                    }
                    // This is a future block, we store it into exec_queue, to be executed later:
                    Ordering::Greater => {
                        debug!(
                            %era_id,
                            "ContractRuntime: enqueuing({}) waiting for({})",
                            finalized_block_height, next_block_height
                        );
                        info!(
                            "ContractRuntime: enqueuing finalized block({}) with {} transactions \
                            for execution",
                            finalized_block_height,
                            executable_block.transactions.len()
                        );
                        exec_queue.insert(
                            finalized_block_height,
                            QueueItem {
                                executable_block,
                                meta_block_state,
                            },
                        );
                    }
                    // This is the next block to be executed, we do it right away:
                    Ordering::Equal => {
                        info!(
                            "ContractRuntime: execute finalized block({}) with {} transactions",
                            finalized_block_height,
                            executable_block.transactions.len()
                        );
                        let data_access_layer = Arc::clone(&self.data_access_layer);
                        let execution_engine_v1 = Arc::clone(&self.execution_engine_v1);
                        let execution_engine_v2 = self.execution_engine_v2.clone();
                        let chainspec = Arc::clone(&self.chainspec);
                        let metrics = Arc::clone(&self.metrics);
                        let shared_pre_state = Arc::clone(&self.execution_pre_state);
                        // the way this works is inobvious. if the current executable block
                        // executes and its child is enqueued the underlying logic will
                        // update the pre-state to refer to the child, pop the child from the queue,
                        // and send a new event of this kind with the child. it will then get into
                        // this match arm and get executed without being re-enqueued.
                        effects.extend(
                            exec_and_check_next(
                                data_access_layer,
                                execution_engine_v1,
                                execution_engine_v2,
                                chainspec,
                                metrics,
                                exec_queue,
                                shared_pre_state,
                                current_pre_state.clone(),
                                effect_builder,
                                executable_block,
                                key_block_height_for_activation_point,
                                meta_block_state,
                            )
                            .ignore(),
                        )
                    }
                }
                self.metrics
                    .exec_queue_size
                    .set(self.exec_queue.len().try_into().unwrap_or(i64::MIN));
                effects
            }
            ContractRuntimeRequest::SpeculativelyExecute {
                block_header,
                transaction,
                responder,
            } => {
                let chainspec = Arc::clone(&self.chainspec);
                let data_access_layer = Arc::clone(&self.data_access_layer);
                let execution_engine_v1 = Arc::clone(&self.execution_engine_v1);
                async move {
                    let result = run_intensive_task(move || {
                        speculatively_execute(
                            data_access_layer.as_ref(),
                            chainspec.as_ref(),
                            execution_engine_v1.as_ref(),
                            *block_header,
                            *transaction,
                        )
                    })
                    .await;
                    responder.respond(result).await
                }
                .ignore()
            }
            ContractRuntimeRequest::GetEraGasPrice { era_id, responder } => responder
                .respond(self.current_gas_price.maybe_gas_price_for_era_id(era_id))
                .ignore(),
            ContractRuntimeRequest::UpdateRuntimePrice(era_id, new_gas_price) => {
                self.current_gas_price = EraPrice::new(era_id, new_gas_price);
                Effects::new()
            }
        }
    }

    /// Handles an incoming request to get a trie.
    fn handle_trie_request<REv>(
        &self,
        effect_builder: EffectBuilder<REv>,
        TrieRequestIncoming { sender, message }: TrieRequestIncoming,
    ) -> Effects<Event>
    where
        REv: From<NetworkRequest<Message>> + Send,
    {
        let TrieRequestMessage(ref serialized_id) = *message;
        let fetch_response = match self.fetch_trie_local(serialized_id) {
            Ok(fetch_response) => fetch_response,
            Err(error) => {
                debug!("failed to get trie: {}", error);
                return Effects::new();
            }
        };

        match Message::new_get_response(&fetch_response) {
            Ok(message) => effect_builder.send_message(sender, message).ignore(),
            Err(error) => {
                error!("failed to create get-response: {}", error);
                Effects::new()
            }
        }
    }

    /// Handles an incoming demand for a trie.
    fn handle_trie_demand(
        &self,
        TrieDemand {
            request_msg,
            auto_closing_responder,
            ..
        }: TrieDemand,
    ) -> Effects<Event> {
        let TrieRequestMessage(ref serialized_id) = *request_msg;
        let fetch_response = match self.fetch_trie_local(serialized_id) {
            Ok(fetch_response) => fetch_response,
            Err(error) => {
                // Something is wrong in our trie store, but be courteous and still send a reply.
                debug!("failed to get trie: {}", error);
                return auto_closing_responder.respond_none().ignore();
            }
        };

        match Message::new_get_response(&fetch_response) {
            Ok(message) => auto_closing_responder.respond(message).ignore(),
            Err(error) => {
                // This should never happen, but if it does, we let the peer know we cannot help.
                error!("failed to create get-response: {}", error);
                auto_closing_responder.respond_none().ignore()
            }
        }
    }

    /// Reads the trie (or chunk of a trie) under the given key and index.
    fn fetch_trie_local(
        &self,
        serialized_id: &[u8],
    ) -> Result<FetchResponse<TrieOrChunk, TrieOrChunkId>, ContractRuntimeError> {
        trace!(?serialized_id, "get_trie");
        let trie_or_chunk_id: TrieOrChunkId = deserialize_bincode_with_stack(serialized_id)?;
        let data_access_layer = Arc::clone(&self.data_access_layer);
        let maybe_trie = {
            let start = Instant::now();
            let TrieOrChunkId(chunk_index, trie_key) = trie_or_chunk_id;
            let req = TrieRequest::new(trie_key, Some(chunk_index));
            let maybe_raw = data_access_layer
                .trie(req)
                .into_raw()
                .map_err(ContractRuntimeError::FailedToRetrieveTrieById)?;
            let ret = match maybe_raw {
                Some(raw) => Some(TrieOrChunk::new(raw.into(), chunk_index)?),
                None => None,
            };
            self.metrics.get_trie.observe(start.elapsed().as_secs_f64());
            ret
        };
        Ok(FetchResponse::from_opt(trie_or_chunk_id, maybe_trie))
    }

    /// Returns data_access_layer, for testing only.
    #[cfg(test)]
    pub(crate) fn data_access_layer(&self) -> Arc<DataAccessLayer<LmdbGlobalState>> {
        Arc::clone(&self.data_access_layer)
    }

    #[cfg(test)]
    pub(crate) fn current_era_price(&self) -> EraPrice {
        self.current_gas_price
    }

    pub(crate) fn current_gas_price(&self) -> u8 {
        self.current_gas_price.gas_price()
    }
}

impl<REv> Component<REv> for ContractRuntime
where
    REv: From<ContractRuntimeRequest>
        + From<ContractRuntimeAnnouncement>
        + From<NetworkRequest<Message>>
        + From<StorageRequest>
        + From<MetaBlockAnnouncement>
        + From<UnexecutedBlockAnnouncement>
        + From<FatalAnnouncement>
        + From<NonExecutableBlockAnnouncement>
        + Send,
{
    type Event = Event;

    fn name(&self) -> &str {
        COMPONENT_NAME
    }

    fn handle_event(
        &mut self,
        effect_builder: EffectBuilder<REv>,
        rng: &mut NodeRng,
        event: Event,
    ) -> Effects<Self::Event> {
        match event {
            Event::ContractRuntimeRequest(request) => {
                self.handle_contract_runtime_request(effect_builder, rng, request)
            }
            Event::TrieRequestIncoming(request) => {
                self.handle_trie_request(effect_builder, request)
            }
            Event::TrieDemand(demand) => self.handle_trie_demand(demand),
        }
    }
}
