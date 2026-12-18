use async_trait::async_trait;
use casper_storage::{
    data_access_layer::{
        balance::BalanceHandling,
        tagged_values::{TaggedValuesRequest, TaggedValuesResult, TaggedValuesSelection},
        BalanceRequest, BalanceResult, ProofHandling, TotalSupplyRequest, TotalSupplyResult,
    },
    global_state::state::StateProvider,
};
use casper_types::{
    account::AccountHash, bytesrepr::Bytes, testing::TestRng, EraId, ExecutionInfo, FeeHandling,
    InitiatorAddr, Key, KeyTag, PricingHandling, PricingMode, PublicKey, RefundHandling, SecretKey,
    TimeDiff, Timestamp, Transaction, TransactionHash, TransactionRuntimeParams, MINT_LANE_ID,
    U512,
};
use either::Either;
use once_cell::sync::OnceCell;
use std::{
    collections::{BTreeMap, HashSet},
    net::SocketAddr,
    str::FromStr,
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::{
    components::consensus::Keypair,
    effect::announcements::TransactionAcceptorAnnouncement,
    reactor::main_reactor::{
        tests::{
            configs_override::ConfigsOverride,
            fixture::TestFixture,
            transactions::{
                BalanceAmount, ALICE_PUBLIC_KEY, ALICE_SECRET_KEY, BOB_PUBLIC_KEY, BOB_SECRET_KEY,
            },
            Nodes, ERA_ONE, ONE_MIN, TEN_SECS,
        },
        MainEvent,
    },
    testing::message_injector::MessageInjector,
    types::{transaction::transaction_v1_builder::TransactionV1Builder, BlockPayload, NodeId},
};

/// How far the impersonated leader looks ahead for a round it leads.
const ROUND_LOOKAHEAD: u32 = 500;
/// How long to wait for the honest node to reach a round we can step into.
const INJECTION_WINDOW_TIMEOUT: Duration = Duration::from_secs(150);
/// How long to wait for an injected transaction to settle (execute or be rejected) and for the
/// chain to advance.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(150);
/// How many blocks the chain must advance after an injection before the scenario settles.
pub(crate) const BLOCKS_TO_ADVANCE: u64 = 5;

/// What [`TestScenario::inject_spin_proposal`] injected.
pub(crate) struct InjectedSpinProposal {
    /// The era the spin proposal was proposed in.
    pub(crate) era_id: EraId,
    /// The round of the spin proposal's parent.
    pub(crate) parent_round_id: u32,
    /// Whether the parent was an accepted switch block, i.e. whether the spin proposal was
    /// legitimate.
    pub(crate) parent_is_switch_block: bool,
    /// The honest node's highest complete block height just before the injection.
    pub(crate) height_before_injection: u64,
}

pub(crate) struct TestStateSnapshot {
    pub(crate) exec_infos: BTreeMap<TransactionHash, ExecutionInfo>,
    pub(crate) balances: BTreeMap<AccountHash, BalanceAmount>,
    pub(crate) total_supply: U512,
}

/// This defines the condition
/// a network should achieve after setup and start
/// before we can proceed with transaction injection
#[derive(Clone, Debug)]
pub(crate) enum RunUntilCondition {
    /// Runs the network until all nodes reach the given completed block height.
    BlockHeight { block_height: u64, within: Duration },
    /// Runs the network until all nodes' consensus components reach the given era.
    ConsensusInEra { era_id: EraId, within: Duration },
}

impl RunUntilCondition {
    async fn run_until(&self, fixture: &mut TestFixture) -> Result<(), TestScenarioError> {
        match self {
            RunUntilCondition::BlockHeight {
                block_height,
                within,
            } => {
                fixture
                    .try_run_until_block_height(*block_height, *within)
                    .await
            }
            RunUntilCondition::ConsensusInEra { era_id, within } => {
                fixture.try_until_consensus_in_era(*era_id, *within).await
            }
        }
        .map_err(|_| TestScenarioError::NetworkDidNotStabilize)
    }
}

#[derive(Debug)]
pub(crate) enum TestScenarioError {
    UnexpectedState,
    NetworkDidNotStabilize,
    CannotSetBeforeState,
}

struct ScenarioDataInstance {
    fixture: TestFixture,
    block_height: u64,
}

impl ScenarioDataInstance {
    pub(crate) async fn inject_transaction(&mut self, txn: Transaction) {
        self.fixture.inject_transaction(txn).await
    }

    pub(crate) async fn run_until_executed_transaction(
        &mut self,
        txn_hash: &TransactionHash,
        within: Duration,
    ) {
        self.fixture
            .run_until_executed_transaction(txn_hash, within)
            .await
    }
}

#[async_trait]
pub(crate) trait Assertion: Send + Sync {
    async fn assert(&self, snapshots_at_heights: BTreeMap<u64, TestStateSnapshot>);
}

#[derive(Debug, Clone, Eq, PartialEq)]
enum TestScenarioState {
    PreSetup,
    PreRun,
    Running,
}

pub(crate) struct TestScenario {
    state: TestScenarioState,
    data: ScenarioDataInstance,
    initial_run_until: RunUntilCondition,
    exec_infos: BTreeMap<TransactionHash, ExecutionInfo>,
    state_before_test: OnceCell<TestStateSnapshot>,
    /// Present when the scenario was built with message injection enabled, letting it impersonate
    /// a validator and inject consensus proposals rather than submitting transactions as a client.
    injection: Option<InjectionComponent>,
}

/// The optional message-injection capability of a [`TestScenario`].
///
/// When enabled, node 0 (ALICE) holds a solo-quorum majority - so it can finalize or reject an
/// injected proposal by itself, keeping the scenario deterministic - and node 1 (BOB) is the
/// validator whose leader rounds we fill from outside via the [`MessageInjector`].
struct InjectionComponent {
    /// The honest node we inject into and observe (node 0).
    honest_id: NodeId,
    /// The honest node's connectable P2P address.
    honest_p2p_addr: SocketAddr,
    /// The secret key of the validator we impersonate (node 1).
    leader_secret: Arc<SecretKey>,
    /// The public key of the validator we impersonate.
    leader_public: PublicKey,
    /// Hashes of transactions the honest node's acceptor rejected, populated by a reactor filter.
    rejected_hashes: Arc<Mutex<HashSet<TransactionHash>>>,
}

impl TestScenario {
    pub(crate) async fn setup(&mut self) -> Result<(), TestScenarioError> {
        if self.state != TestScenarioState::PreSetup {
            return Err(TestScenarioError::UnexpectedState);
        }
        self.run_until(self.initial_run_until.clone()).await?;
        self.state_before_test
            .set(self.get_current_state().await)
            .map_err(|_| TestScenarioError::CannotSetBeforeState)?;

        if self.injection.is_some() {
            // Stop the impersonated validator (node 1) so it never proposes for real and can't
            // equivocate against the proposals/echoes we inject on its behalf, and start tracking
            // which transactions the honest node's acceptor rejects.
            let (honest_id, rejected_hashes) = {
                let injection = self.injection.as_ref().expect("injection is set");
                (injection.honest_id, Arc::clone(&injection.rejected_hashes))
            };
            self.data.fixture.remove_and_stop_node(1);
            self.data
                .fixture
                .network
                .nodes_mut()
                .get_mut(&honest_id)
                .expect("honest node should be present")
                .reactor_mut()
                .inner_mut()
                .set_filter(move |event| {
                    if let MainEvent::TransactionAcceptorAnnouncement(
                        TransactionAcceptorAnnouncement::InvalidTransaction { transaction, .. },
                    ) = &event
                    {
                        rejected_hashes.lock().unwrap().insert(transaction.hash());
                    }
                    Either::Right(event)
                });
        }

        self.state = TestScenarioState::PreRun;
        Ok(())
    }

    /// Injects, on behalf of the impersonated leader, a consensus proposal carrying a native
    /// transfer of `amount` to `recipient` signed for `txn_chain_name`, and serves that
    /// transaction when the honest node fetches it. Waits until the transaction has either been
    /// executed or rejected and the chain has advanced [`BLOCKS_TO_ADVANCE`] blocks.
    ///
    /// Requires the scenario to have been built with
    /// [`TestScenarioBuilder::with_message_injection`] and set up. An executed transaction's
    /// [`ExecutionInfo`] is recorded so the usual assertions
    /// (e.g. [`super::asertions::TransactionSuccessful`]) apply.
    pub(crate) async fn inject_transfer_proposal(
        &mut self,
        recipient: &PublicKey,
        amount: u64,
        txn_chain_name: &str,
    ) -> Result<TransactionHash, TestScenarioError> {
        if self.state == TestScenarioState::PreSetup {
            return Err(TestScenarioError::UnexpectedState);
        }
        let (honest_id, honest_p2p_addr, leader_secret, leader_public) = self.injection_target();
        let rejected_hashes = Arc::clone(
            &self
                .injection
                .as_ref()
                .expect("scenario must be built with message injection enabled")
                .rejected_hashes,
        );

        // A valid, correctly-signed transfer from the impersonated leader (a funded genesis
        // validator). Only `txn_chain_name` may differ from the running chain.
        let transaction = signed_transfer(
            txn_chain_name,
            leader_secret.as_ref(),
            recipient.clone(),
            amount,
        );
        let transaction_hash = transaction.hash();

        self.wait_for_injection_window(honest_id, leader_public.clone())
            .await?;

        let height_before_injection = self.data.fixture.highest_complete_block().height();

        // Build the signed proposal from the honest node's live Zug state: a block carrying the
        // transaction, proposed for the round node 0 is awaiting node 1 in, chained to the current
        // tip, with the leader's echo signed by node 1's key.
        let current_gas_price = self.data.fixture.get_current_era_price();
        let mut transactions_by_lane = BTreeMap::new();
        transactions_by_lane.insert(
            MINT_LANE_ID,
            vec![(transaction_hash, transaction.approvals())],
        );
        let block_payload = Arc::new(BlockPayload::new(
            transactions_by_lane,
            vec![],
            Default::default(),
            false,
            current_gas_price,
        ));
        let (era_id, proposal_message) = {
            let era_supervisor = self
                .data
                .fixture
                .network
                .nodes()
                .get(&honest_id)
                .expect("honest node should be present")
                .main_reactor()
                .consensus();
            let era_id = era_supervisor
                .current_era()
                .expect("there should be an open era");
            let zug = era_supervisor
                .zug_for_era(era_id)
                .expect("the open era should be running Zug");
            let leader_idx = zug
                .validator_index(&leader_public)
                .expect("impersonated validator should be in the validator set");
            let leader_keypair = Keypair::from(Arc::clone(&leader_secret));
            let (_round_id, proposal_message) = zug
                .signed_proposal_message(
                    leader_idx,
                    ROUND_LOOKAHEAD,
                    Timestamp::now(),
                    block_payload,
                    &leader_keypair,
                )
                .expect("impersonated validator should lead a round within lookahead");
            (era_id, proposal_message)
        };

        let chainspec = Arc::clone(&self.data.fixture.chainspec);
        tokio::spawn(async move {
            let mut injector =
                MessageInjector::connect_accepting_dial_back(honest_p2p_addr, &chainspec).await;
            injector
                .send_consensus_message(era_id, proposal_message)
                .await;
            injector
                .serve_proposed_transactions(vec![transaction])
                .await;
        });

        // Wait until the transaction has settled (executed or rejected) and the chain has advanced
        // at least `BLOCKS_TO_ADVANCE` blocks past injection. We match `>=` on height because node
        // 0, a solo-quorum producer, races past any exact target.
        let target_height = height_before_injection + BLOCKS_TO_ADVANCE;
        let rejected_check = Arc::clone(&rejected_hashes);
        self.data
            .fixture
            .try_run_until(
                move |nodes: &Nodes| {
                    let Some(runner) = nodes.get(&honest_id) else {
                        return false;
                    };
                    let storage = runner.main_reactor().storage();
                    let height = storage
                        .get_highest_complete_block()
                        .expect("should not error reading db")
                        .map(|block| block.height())
                        .unwrap_or(0);
                    let executed = storage.read_execution_result(&transaction_hash).is_some();
                    let was_rejected = rejected_check.lock().unwrap().contains(&transaction_hash);
                    height >= target_height && (executed || was_rejected)
                },
                SETTLE_TIMEOUT,
            )
            .await
            .map_err(|_| TestScenarioError::NetworkDidNotStabilize)?;

        // Record the execution info (if any) so the usual snapshot assertions can see it.
        let exec_info = self
            .data
            .fixture
            .network
            .nodes()
            .get(&honest_id)
            .expect("honest node should be present")
            .main_reactor()
            .storage()
            .read_execution_info(transaction_hash);
        match exec_info {
            Some(info) => {
                if info.block_height > self.data.block_height {
                    self.data.block_height = info.block_height;
                }
                self.exec_infos.insert(transaction_hash, info);
            }
            None => {
                let tip = self.data.fixture.highest_complete_block().height();
                if tip > self.data.block_height {
                    self.data.block_height = tip;
                }
            }
        }

        self.state = TestScenarioState::Running;
        Ok(transaction_hash)
    }

    /// Injects, on behalf of the impersonated leader, a _spin_ (block-less) proposal chained to
    /// the current tip, which is an ordinary, non-switch block. An honest leader only ever proposes
    /// a spin proposal on top of a switch block (or another spin proposal), so this models a
    /// Byzantine leader.
    ///
    /// Waits until the honest node either considers the era's switch block finalized, or the chain
    /// has advanced [`BLOCKS_TO_ADVANCE`] blocks past the injection, whichever comes first.
    ///
    /// Requires the scenario to have been built with
    /// [`TestScenarioBuilder::with_message_injection`] and set up.
    pub(crate) async fn inject_spin_proposal(
        &mut self,
    ) -> Result<InjectedSpinProposal, TestScenarioError> {
        if self.state == TestScenarioState::PreSetup {
            return Err(TestScenarioError::UnexpectedState);
        }
        let (honest_id, honest_p2p_addr, leader_secret, leader_public) = self.injection_target();

        self.wait_for_injection_window(honest_id, leader_public.clone())
            .await?;

        let height_before_injection = self.data.fixture.highest_complete_block().height();

        // Build the signed spin proposal from the honest node's live Zug state: proposed for the
        // round node 0 is awaiting node 1 in, chained to the current tip, with the leader's echo
        // signed by node 1's key.
        let (era_id, parent_round_id, parent_is_switch_block, proposal_message) = {
            let era_supervisor = self
                .data
                .fixture
                .network
                .nodes()
                .get(&honest_id)
                .expect("honest node should be present")
                .main_reactor()
                .consensus();
            let era_id = era_supervisor
                .current_era()
                .expect("there should be an open era");
            let zug = era_supervisor
                .zug_for_era(era_id)
                .expect("the open era should be running Zug");
            let leader_idx = zug
                .validator_index(&leader_public)
                .expect("impersonated validator should be in the validator set");
            let leader_keypair = Keypair::from(Arc::clone(&leader_secret));
            let (_round_id, parent_round_id, proposal_message) = zug
                .signed_spin_proposal_message(
                    leader_idx,
                    ROUND_LOOKAHEAD,
                    Timestamp::now(),
                    &leader_keypair,
                )
                .expect("impersonated validator should lead a round on top of an accepted parent");
            let parent_is_switch_block = zug.is_accepted_switch_block(parent_round_id);
            (
                era_id,
                parent_round_id,
                parent_is_switch_block,
                proposal_message,
            )
        };

        let chainspec = Arc::clone(&self.data.fixture.chainspec);
        tokio::spawn(async move {
            let mut injector =
                MessageInjector::connect_accepting_dial_back(honest_p2p_addr, &chainspec).await;
            injector
                .send_consensus_message(era_id, proposal_message)
                .await;
            // Nothing to serve for a spin proposal; this just keeps the connection alive and
            // answers pings, like a real peer would.
            injector.serve_proposed_transactions(vec![]).await;
        });

        let target_height = height_before_injection + BLOCKS_TO_ADVANCE;
        self.data
            .fixture
            .try_run_until(
                move |nodes: &Nodes| {
                    let Some(runner) = nodes.get(&honest_id) else {
                        return false;
                    };
                    let era_ended = runner
                        .main_reactor()
                        .consensus()
                        .zug_for_era(era_id)
                        .is_some_and(|zug| zug.has_finalized_switch_block());
                    let height = runner
                        .main_reactor()
                        .storage()
                        .get_highest_complete_block()
                        .expect("should not error reading db")
                        .map(|block| block.height())
                        .unwrap_or(0);
                    era_ended || height >= target_height
                },
                SETTLE_TIMEOUT,
            )
            .await
            .map_err(|_| TestScenarioError::NetworkDidNotStabilize)?;

        self.state = TestScenarioState::Running;
        Ok(InjectedSpinProposal {
            era_id,
            parent_round_id,
            parent_is_switch_block,
            height_before_injection,
        })
    }

    /// Whether the honest node's Zug instance for `era_id` considers the era's switch block
    /// finalized.
    pub(crate) fn consensus_considers_era_ended(&self, era_id: EraId) -> bool {
        let honest_id = self.injection_target().0;
        self.data
            .fixture
            .network
            .nodes()
            .get(&honest_id)
            .expect("honest node should be present")
            .main_reactor()
            .consensus()
            .zug_for_era(era_id)
            .is_some_and(|zug| zug.has_finalized_switch_block())
    }

    /// Runs the network until the honest node's highest complete block reaches `height`.
    pub(crate) async fn run_until_height(
        &mut self,
        height: u64,
        within: Duration,
    ) -> Result<(), TestScenarioError> {
        let honest_id = self.injection_target().0;
        self.data
            .fixture
            .try_run_until(
                move |nodes: &Nodes| {
                    nodes.get(&honest_id).is_some_and(|runner| {
                        runner
                            .main_reactor()
                            .storage()
                            .get_highest_complete_block()
                            .expect("should not error reading db")
                            .is_some_and(|block| block.height() >= height)
                    })
                },
                within,
            )
            .await
            .map_err(|_| TestScenarioError::NetworkDidNotStabilize)
    }

    /// Returns the honest node's id and address, and the impersonated leader's keys.
    fn injection_target(&self) -> (NodeId, SocketAddr, Arc<SecretKey>, PublicKey) {
        let injection = self
            .injection
            .as_ref()
            .expect("scenario must be built with message injection enabled");
        (
            injection.honest_id,
            injection.honest_p2p_addr,
            Arc::clone(&injection.leader_secret),
            injection.leader_public.clone(),
        )
    }

    /// Waits until the honest node is sitting in a round led by the impersonated validator with no
    /// proposal yet - the window in which we can step in with the tip still stable.
    async fn wait_for_injection_window(
        &mut self,
        honest_id: NodeId,
        leader_public: PublicKey,
    ) -> Result<(), TestScenarioError> {
        self.data
            .fixture
            .try_run_until(
                move |nodes: &Nodes| {
                    nodes
                        .get(&honest_id)
                        .and_then(|runner| {
                            let consensus = runner.main_reactor().consensus();
                            let era_id = consensus.current_era()?;
                            consensus
                                .zug_for_era(era_id)
                                .map(|zug| zug.is_awaiting_proposal_from(&leader_public))
                        })
                        .unwrap_or(false)
                },
                INJECTION_WINDOW_TIMEOUT,
            )
            .await
            .map_err(|_| TestScenarioError::NetworkDidNotStabilize)
    }

    /// Whether the honest node's transaction acceptor rejected the given transaction.
    pub(crate) fn transaction_was_rejected(&self, hash: &TransactionHash) -> bool {
        self.injection
            .as_ref()
            .map(|injection| injection.rejected_hashes.lock().unwrap().contains(hash))
            .unwrap_or(false)
    }

    /// Whether the given transaction was executed and recorded on-chain.
    pub(crate) fn transaction_was_executed(&self, hash: &TransactionHash) -> bool {
        let (_node_id, runner) = self.data.fixture.network.nodes().iter().next().unwrap();
        runner
            .main_reactor()
            .storage()
            .read_execution_result(hash)
            .is_some()
    }

    pub(crate) async fn run(
        &mut self,
        to_inject: Vec<Transaction>,
    ) -> Result<Vec<ExecutionInfo>, TestScenarioError> {
        if self.state == TestScenarioState::PreSetup {
            return Err(TestScenarioError::UnexpectedState);
        }
        let mut to_ret = vec![];
        for transaction in &to_inject {
            let hash = transaction.hash();
            self.data.inject_transaction(transaction.clone()).await;
            self.data
                .run_until_executed_transaction(&hash, TEN_SECS)
                .await;
            let (_node_id, runner) = self.data.fixture.network.nodes().iter().next().unwrap();
            let exec_info = runner
                .main_reactor()
                .storage()
                .read_execution_info(hash)
                .expect("Expected transaction to be included in a block.");
            let transaction_block_height = exec_info.block_height;
            if transaction_block_height > self.data.block_height {
                self.data.block_height = transaction_block_height;
            }
            to_ret.push(exec_info.clone());
            self.exec_infos.insert(hash, exec_info);
        }
        self.state = TestScenarioState::Running;
        Ok(to_ret)
    }

    pub(crate) async fn run_until(
        &mut self,
        run_until: RunUntilCondition,
    ) -> Result<(), TestScenarioError> {
        run_until.run_until(&mut self.data.fixture).await
    }

    pub(crate) fn chain_name(&self) -> String {
        self.data.fixture.chainspec.network_config.name.clone()
    }

    pub(crate) async fn assert<T: Assertion>(&mut self, assertion: T) {
        if self.state_before_test.get().is_none() {
            panic!("TestScenario not in state eligible to do assertions");
        }
        let max_block_height = self.data.fixture.highest_complete_block().height();
        let mut snapshots = BTreeMap::new();
        for i in 0..=max_block_height {
            snapshots.insert(i, self.get_state_at_height(i).await);
        }
        assertion.assert(snapshots).await
    }

    async fn get_state_at_height(&self, block_height: u64) -> TestStateSnapshot {
        let all_accounts = self.get_all_accounts(block_height).await;
        let mut balances = BTreeMap::new();
        for account_hash in all_accounts {
            let balance_amount = self.get_balance_amount(account_hash, block_height).await;
            balances.insert(account_hash, balance_amount);
        }

        let total_supply = self.get_total_supply(block_height).await;
        let exec_infos: BTreeMap<TransactionHash, ExecutionInfo> = self
            .exec_infos
            .iter()
            .filter_map(|(k, v)| {
                if v.block_height <= block_height {
                    Some((*k, v.clone()))
                } else {
                    None
                }
            })
            .collect();

        TestStateSnapshot {
            exec_infos,
            balances,
            total_supply,
        }
    }

    async fn get_current_state(&self) -> TestStateSnapshot {
        let block = self.data.fixture.highest_complete_block();
        let block_height = block.height();
        self.get_state_at_height(block_height).await
    }

    async fn get_all_accounts(&self, block_height: u64) -> Vec<AccountHash> {
        let fixture = &self.data.fixture;
        let (_node_id, runner) = fixture.network.nodes().iter().next().unwrap();
        let block_header = runner
            .main_reactor()
            .storage()
            .read_block_header_by_height(block_height, true)
            .expect("failure to read block header")
            .expect("should have block header");
        let state_hash = *block_header.state_root_hash();
        let request =
            TaggedValuesRequest::new(state_hash, TaggedValuesSelection::All(KeyTag::Account));
        match runner
            .main_reactor()
            .contract_runtime()
            .data_access_layer()
            .tagged_values(request)
        {
            TaggedValuesResult::Success { values, .. } => values
                .iter()
                .filter_map(|el| {
                    el.as_cl_value().map(|el| {
                        AccountHash::new(
                            el.to_t::<Key>()
                                .expect("must get key")
                                .into_entity_hash_addr()
                                .unwrap(),
                        )
                    })
                })
                .collect(),
            _ => panic!("Couldn't get all account hashes"),
        }
    }

    pub(crate) fn get_balance(
        &self,
        account_hash: AccountHash,
        block_height: Option<u64>,
        get_total: bool,
    ) -> BalanceResult {
        let fixture = &self.data.fixture;
        let (_node_id, runner) = fixture.network.nodes().iter().next().unwrap();
        let protocol_version = fixture.chainspec.protocol_version();
        let block_height = block_height.unwrap_or(
            runner
                .main_reactor()
                .storage()
                .highest_complete_block_height()
                .expect("missing highest completed block"),
        );
        let block_header = runner
            .main_reactor()
            .storage()
            .read_block_header_by_height(block_height, true)
            .expect("failure to read block header")
            .unwrap();
        let state_hash = *block_header.state_root_hash();
        let balance_handling = if get_total {
            BalanceHandling::Total
        } else {
            BalanceHandling::Available
        };
        runner
            .main_reactor()
            .contract_runtime()
            .data_access_layer()
            .balance(BalanceRequest::from_account_hash(
                state_hash,
                protocol_version,
                account_hash,
                balance_handling,
                ProofHandling::NoProofs,
            ))
    }

    async fn get_balance_amount(
        &self,
        account_hash: AccountHash,
        block_height: u64,
    ) -> BalanceAmount {
        let block_height = Some(block_height);

        let total = self
            .get_balance(account_hash, block_height, true)
            .total_balance()
            .copied()
            .unwrap_or(U512::zero());
        let available = self
            .get_balance(account_hash, block_height, false)
            .available_balance()
            .copied()
            .unwrap_or(U512::zero());
        BalanceAmount { available, total }
    }

    async fn get_total_supply(&self, block_height: u64) -> U512 {
        let fixture = &self.data.fixture;
        let (_node_id, runner) = fixture.network.nodes().iter().next().unwrap();
        let protocol_version = fixture.chainspec.protocol_version();
        let state_hash = *runner
            .main_reactor()
            .storage()
            .read_block_header_by_height(block_height, true)
            .expect("failure to read block header")
            .unwrap()
            .state_root_hash();

        let total_supply_req = TotalSupplyRequest::new(state_hash, protocol_version);
        let result = runner
            .main_reactor()
            .contract_runtime()
            .data_access_layer()
            .total_supply(total_supply_req);

        if let TotalSupplyResult::Success { total_supply } = result {
            total_supply
        } else {
            panic!("Can't get total supply")
        }
    }

    pub(crate) fn mint_const_transfer_cost(&self) -> u32 {
        self.data
            .fixture
            .chainspec
            .system_costs_config
            .mint_costs()
            .transfer
    }

    pub(crate) fn native_transfer_minimum_motes(&self) -> u64 {
        self.data
            .fixture
            .chainspec
            .transaction_config
            .native_transfer_minimum_motes
    }

    pub(crate) fn get_gas_limit_for_lane(&self, lane_id: u8) -> Option<u64> {
        self.data
            .fixture
            .chainspec
            .transaction_config
            .transaction_v1_config
            .get_lane_by_id(lane_id)
            .map(|el| el.max_transaction_gas_limit())
    }

    pub(crate) fn get_block_height(&self) -> u64 {
        self.data.block_height
    }
}

type StakesType = Option<(Vec<Arc<SecretKey>>, BTreeMap<PublicKey, (U512, U512)>)>;

#[derive(Default)]
pub(crate) struct TestScenarioBuilder {
    maybe_stakes_setup: StakesType,
    maybe_pricing_handling: Option<PricingHandling>,
    maybe_initial_run_until: Option<RunUntilCondition>,
    maybe_refund_handling: Option<RefundHandling>,
    maybe_fee_handling: Option<FeeHandling>,
    maybe_balance_hold_interval_override: Option<TimeDiff>,
    maybe_minimum_era_height: Option<u64>,
    minimum_delegation_rate: u8,
    enable_message_injection: bool,
}

impl TestScenarioBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn build(self, rng: &mut TestRng) -> TestScenario {
        let TestScenarioBuilder {
            maybe_stakes_setup,
            maybe_pricing_handling,
            maybe_initial_run_until,
            maybe_refund_handling,
            maybe_fee_handling,
            maybe_balance_hold_interval_override,
            maybe_minimum_era_height,
            minimum_delegation_rate,
            enable_message_injection,
        } = self;
        let (secret_keys, stakes) = maybe_stakes_setup.unwrap_or({
            /* Node 0 is effectively guaranteed to be the proposer. */
            let stakes: BTreeMap<PublicKey, (U512, U512)> = vec![
                (
                    ALICE_PUBLIC_KEY.clone(),
                    (U512::from(u64::MAX), U512::from(u128::MAX)),
                ),
                (
                    BOB_PUBLIC_KEY.clone(),
                    (U512::from(u64::MAX), U512::from(1)),
                ),
            ]
            .into_iter()
            .collect();
            let secret_keys = vec![ALICE_SECRET_KEY.clone(), BOB_SECRET_KEY.clone()];
            (secret_keys, stakes)
        });

        let pricing_handling = maybe_pricing_handling.unwrap_or(PricingHandling::Fixed);
        let initial_run_until =
            maybe_initial_run_until.unwrap_or(RunUntilCondition::ConsensusInEra {
                era_id: ERA_ONE,
                within: ONE_MIN,
            });
        let config = ConfigsOverride::default().with_pricing_handling(pricing_handling);
        let config = if let Some(refund_handling) = maybe_refund_handling {
            config.with_refund_handling(refund_handling)
        } else {
            config
        };
        let config = if let Some(fee_handling) = maybe_fee_handling {
            config.with_fee_handling(fee_handling)
        } else {
            config
        };
        let config =
            if let Some(balance_hold_interval_override) = maybe_balance_hold_interval_override {
                config.with_balance_hold_interval(balance_hold_interval_override)
            } else {
                config
            };
        let config = if let Some(minimum_era_height) = maybe_minimum_era_height {
            config.with_minimum_era_height(minimum_era_height)
        } else {
            config
        };
        let config = config.with_minimum_delegation_rate(minimum_delegation_rate);
        let child_rng = rng.create_child();
        let fixture =
            TestFixture::new_with_keys(child_rng, secret_keys, stakes, Some(config)).await;
        let injection = enable_message_injection.then(|| {
            // Node 0 is the honest node we inject into and observe; node 1 is the validator we
            // impersonate. Only the first node binds its P2P port to a known, connectable address,
            // so the honest target must be node 0.
            let honest_id = fixture.node_contexts[0].id;
            let honest_p2p_addr =
                SocketAddr::from_str(&fixture.node_contexts[0].config.network.bind_address)
                    .expect("should parse node 0 P2P bind address");
            let leader_secret = Arc::clone(&fixture.node_contexts[1].secret_key);
            let leader_public = PublicKey::from(leader_secret.as_ref());
            InjectionComponent {
                honest_id,
                honest_p2p_addr,
                leader_secret,
                leader_public,
                rejected_hashes: Arc::new(Mutex::new(HashSet::new())),
            }
        });

        let data = ScenarioDataInstance {
            fixture,
            block_height: 0_u64,
        };

        TestScenario {
            state: TestScenarioState::PreSetup,
            data,
            initial_run_until,
            exec_infos: BTreeMap::new(),
            state_before_test: OnceCell::new(),
            injection,
        }
    }

    /// Enables message injection: the scenario runs a two-validator network in which node 0 holds
    /// a solo-quorum majority (so it can finalize or reject an injected proposal by itself) and
    /// node 1 - the validator impersonated by the injector - has enough stake to lead rounds
    /// regularly. Node 1 is stopped during [`TestScenario::setup`].
    pub(crate) fn with_message_injection(mut self) -> Self {
        let stakes: BTreeMap<PublicKey, (U512, U512)> = vec![
            (
                ALICE_PUBLIC_KEY.clone(),
                (U512::from(u64::MAX), U512::from(100)),
            ),
            (
                BOB_PUBLIC_KEY.clone(),
                (U512::from(u64::MAX), U512::from(20)),
            ),
        ]
        .into_iter()
        .collect();
        let secret_keys = vec![ALICE_SECRET_KEY.clone(), BOB_SECRET_KEY.clone()];
        self.maybe_stakes_setup = Some((secret_keys, stakes));
        // A longer era keeps the impersonated leader's rounds available for longer.
        self.maybe_minimum_era_height.get_or_insert(30);
        self.enable_message_injection = true;
        self
    }

    /// Sets refund handling config option.
    pub fn with_refund_handling(mut self, refund_handling: RefundHandling) -> Self {
        self.maybe_refund_handling = Some(refund_handling);
        self
    }

    pub(crate) fn with_fee_handling(mut self, fee_handling: FeeHandling) -> Self {
        self.maybe_fee_handling = Some(fee_handling);
        self
    }

    pub(crate) fn with_balance_hold_interval(mut self, balance_hold_interval: TimeDiff) -> Self {
        self.maybe_balance_hold_interval_override = Some(balance_hold_interval);
        self
    }

    pub(crate) fn with_minimum_era_height(mut self, minimum_era_height: u64) -> Self {
        self.maybe_minimum_era_height = Some(minimum_era_height);
        self
    }

    pub(crate) fn with_minimum_delegation_rate(mut self, minimum_delegation_rate: u8) -> Self {
        self.minimum_delegation_rate = minimum_delegation_rate;
        self
    }
}

/// Returns a native transfer of `amount` to `to_public`, signed by `from_secret` for `chain_name`.
fn signed_transfer(
    chain_name: &str,
    from_secret: &SecretKey,
    to_public: PublicKey,
    amount: u64,
) -> Transaction {
    let from_public = PublicKey::from(from_secret);
    let mut txn = Transaction::from(
        TransactionV1Builder::new_transfer(U512::from(amount), None, to_public, None)
            .expect("should build transfer args")
            .with_chain_name(chain_name)
            .with_initiator_addr(InitiatorAddr::PublicKey(from_public))
            // Match the scenario's `PricingHandling::Fixed`; a mismatch would itself be rejected.
            .with_pricing_mode(PricingMode::Fixed {
                gas_price_tolerance: 1,
                additional_computation_factor: 0,
            })
            .with_ttl(TimeDiff::from_seconds(3600))
            .build()
            .expect("should build transaction"),
    );
    txn.sign(from_secret);
    txn
}

pub(super) fn build_wasm_transction(
    chain_name: String,
    from: &SecretKey,
    pricing: PricingMode,
) -> Transaction {
    //These bytes are intentionally so large - this way they fall into "WASM_LARGE" category in the
    // local chainspec Alternatively we could change the chainspec to have a different limits
    // for the wasm categories, but that would require aligning all tests that use local
    // chainspec
    let module_bytes = Bytes::from(vec![1; 172_033]);
    Transaction::from(
        TransactionV1Builder::new_session(
            false,
            module_bytes,
            TransactionRuntimeParams::VmCasperV1,
        )
        .with_chain_name(chain_name)
        .with_pricing_mode(pricing)
        .with_initiator_addr(PublicKey::from(from))
        .build()
        .unwrap(),
    )
}
